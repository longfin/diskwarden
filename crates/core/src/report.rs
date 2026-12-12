//! Proposal rendering: Markdown for terminals, and the interactive page shown
//! in the review window (`diskwarden ui`). The page talks to Rust only via
//! `window.ipc.postMessage({cmd, id})`; Rust answers with `__ms.done(...)`.
use crate::actions::{Match, Opener, Risk, display, find, opener};
use crate::agentfiles::{Group, Leftovers};
use crate::disk::Growth;
use crate::judge::{Judgment, Severity, Verdict, review_item};
use crate::util::{gb, size};
use crate::warden::{ActionDone, Proposal, Status, verdict_str};
use crate::worktrees::{ID_PREFIX, Lock, Worktree};

/// Disk state when the page is rendered (the proposal's own is from scan time).
pub struct Live {
    pub free: u64,
    pub trend: Option<Growth>,
    /// The agent-worktree section: None hides it, "" shows "찾는 중…" until
    /// `__ms.wts(worktree_section(..))` arrives, otherwise that html, already found.
    pub worktrees: Option<String>,
    /// The Trash is empty now, so a scan-time "would empty Trash" risk is moot.
    pub trash_empty: bool,
    /// macOS Full Disk Access for this app; Some(false) shows how to grant it.
    pub full_disk_access: Option<bool>,
}

/// A scan-time risk that no longer applies, judged against the disk now.
fn resolved(item: &str, live: Option<&Live>) -> bool {
    live.is_some_and(|l| l.trash_empty) && item.to_lowercase().starts_with("trash")
}

/// Held only for high risks that have since gone away (e.g. Trash already
/// emptied): no longer needs the "I checked the risks" box.
fn cleared(j: &Judgment, live: Option<&Live>) -> bool {
    let mut high = j
        .risks
        .iter()
        .filter(|r| r.severity == Severity::High)
        .peekable();
    j.verdict == Verdict::Hold && high.peek().is_some() && high.all(|r| resolved(&r.item, live))
}

/// Whether approving needs the "I checked the risks" box, judged on the Trash
/// as it is now: the page may have been rendered before something was trashed.
pub fn needs_ack(j: &Judgment, trash_empty: bool) -> bool {
    let live = Live {
        free: 0,
        trend: None,
        worktrees: None,
        trash_empty,
        full_disk_access: None,
    };
    j.verdict == Verdict::Hold && !cleared(j, Some(&live))
}

/// The 24h free-space trend in words.
fn trend_text(g: Option<&Growth>) -> String {
    let Some(g) = g else {
        return "추세: 측정 중 (기록 1시간 뒤부터)".into();
    };
    let per_day = g.consumed_per_day_gb;
    if per_day > 0.05 {
        match g.days_to_full {
            Some(d) => format!("하루 약 {per_day:.1}GB씩 줄어드는 중 · 약 {d:.0}일 후 가득 참"),
            None => format!("하루 약 {per_day:.1}GB씩 줄어드는 중"),
        }
    } else if per_day < -0.05 {
        format!(
            "최근 {:.0}시간 동안 늘어나는 중 (정리 효과 포함)",
            g.window_hours
        )
    } else {
        "최근 큰 변화 없음".into()
    }
}

fn sev(s: Severity) -> &'static str {
    match s {
        Severity::Low => "low",
        Severity::Medium => "medium",
        Severity::High => "high",
    }
}

fn risk(r: Risk) -> &'static str {
    match r {
        Risk::Safe => "safe",
        Risk::Caution => "caution",
    }
}

/// The Mole line that made an action relevant. Its size describes that line,
/// not what the action will free, so it is shown verbatim and never as a total.
pub fn evidence(m: &Match) -> String {
    let e: String = m.evidence.chars().take(80).collect();
    if e.len() < m.evidence.len() {
        format!("{e}…")
    } else {
        e
    }
}

/// One line on how much and according to whom: the probe's estimate with its
/// source, otherwise the Mole line the action was matched on.
pub fn basis(m: &Match) -> String {
    match m.estimate {
        Some(e) if e.upper_bound => {
            format!("{} · {} 기준, 실제는 더 적을 수 있음", e.label(), e.source)
        }
        Some(e) if !e.label().is_empty() => format!("{} · {} 기준", e.label(), e.source),
        _ => format!("근거(Mole): {}", evidence(m)),
    }
}

/// Who made the plan verdict, in words: `llm:haiku+guard` → "Haiku + 고정 규칙".
fn engine_label(engine: &str) -> String {
    let (base, guard) = match engine.strip_suffix("+guard") {
        Some(b) => (b, " + 고정 규칙"),
        None => (engine, ""),
    };
    let who = match base.strip_prefix("llm:") {
        Some(model) => {
            let mut c = model.chars();
            c.next()
                .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
        }
        None if base == "rules" => "고정 규칙 (LLM 미사용)".into(),
        None => base.to_string(),
    };
    format!("{who}{guard}")
}

fn est_span(m: &Match) -> String {
    // Unprobed pages show a placeholder that `__ms.keep` fills or hides.
    let label = m
        .estimate
        .map_or_else(|| "확인 중…".to_string(), |e| esc(&e.label()));
    format!(r#"<span class="est">{label}</span>"#)
}

const LEFTOVERS_TITLE: &str = "에이전트 산출물 후보";
const LEFTOVERS_NOTE: &str = "세션 기록 기반, 자동 삭제 안 함";

fn leftovers_scope(l: &Leftovers) -> String {
    format!(
        "{}일 넘게 손대지 않은 것만 · 합계 {} · 파일 {}개",
        l.min_idle_days,
        size(l.bytes as f64),
        l.files
    )
}

fn group_detail(g: &Group) -> String {
    format!(
        "파일 {}개 · 기록 확인 {} / 세션 중 수정 추정 {} · {}일 전 수정",
        g.files, g.written, g.during_session, g.idle_days
    )
}

fn leftovers_more(l: &Leftovers) -> Option<String> {
    (l.more > 0).then(|| format!("외 {}개 그룹: `diskwarden agent-files`", l.more))
}

fn leftovers_md(l: &Leftovers) -> Vec<String> {
    let mut v = vec![
        String::new(),
        format!("## {LEFTOVERS_TITLE} ({LEFTOVERS_NOTE})"),
        format!("- {}", leftovers_scope(l)),
    ];
    v.extend(l.groups.iter().map(|g| {
        format!(
            "- **{}** `{}` — {}",
            size(g.bytes as f64),
            g.label(),
            group_detail(g)
        )
    }));
    v.extend(leftovers_more(l).map(|m| format!("- {m}")));
    v.extend(l.notes.iter().map(|n| format!("- 참고: {n}")));
    v
}

fn leftovers_html(l: &Leftovers) -> String {
    let items: String = l
        .groups
        .iter()
        .map(|g| {
            format!(
                r#"<div class="act af" data-id="{path}"><div><span class="t">{size}</span> <code>{label}</code></div>
<div class="btns"><button data-cmd="af-open">{open}</button><button data-cmd="af-trash">휴지통으로</button></div>
<div class="dim">{detail}</div></div>"#,
                path = esc(&g.path),
                size = size(g.bytes as f64),
                label = esc(&g.label()),
                open = esc(&Opener::Dir(Default::default()).label()),
                detail = esc(&group_detail(g)),
            )
        })
        .collect();
    let extra: String = leftovers_more(l)
        .map(|m| format!("<li class=dim>{}</li>", inline(&m)))
        .into_iter()
        .chain(
            l.notes
                .iter()
                .map(|n| format!("<li class=dim>참고: {}</li>", esc(n))),
        )
        .collect();
    let extra = if extra.is_empty() {
        String::new()
    } else {
        format!("<ul>{extra}</ul>")
    };
    format!(
        r#"<h2>{LEFTOVERS_TITLE} <span class=dim>({LEFTOVERS_NOTE})</span></h2>
<div class=card id=afs><div class=dim>{scope}</div>{items}<div class=dim id=afs-empty hidden>남은 후보가 없어요.</div>{extra}
<div class=dim style="margin-top:8px"><b>휴지통으로</b>는 누르는 순간 다시 스캔해서, 지금도 후보인 파일만 옮겨요. 휴지통에서 되돌릴 수 있고, 휴지통을 비워야 공간이 확보됩니다.</div></div>"#,
        scope = esc(&leftovers_scope(l)),
    )
}

pub fn markdown(p: &Proposal, actions: &[Match]) -> String {
    let (j, d) = (&p.judgment, &p.digest);
    let mut l = vec![
        format!("# diskwarden proposal {}", p.id),
        format!(
            "- 생성: {} · 트리거: {} · Mole {} · 상태: {}",
            p.created_at,
            p.reason,
            d.mole_version,
            p.status.as_str()
        ),
        format!(
            "- 여유 공간(스캔 시): {} · {}",
            gb(p.disk.free as f64),
            trend_text(p.disk.growth.as_ref())
        ),
        format!(
            "- 예상 확보: **{}** ({} items)",
            gb(d.potential_bytes),
            d.potential_items
        ),
        format!("- 판단: **{}** ({})", verdict_str(j.verdict), j.engine),
        String::new(),
        "## 요약".into(),
        j.summary_ko.clone(),
    ];
    let open: Vec<&Match> = actions.iter().filter(|m| !finished(p, m)).collect();
    if !open.is_empty() {
        l.extend([String::new(), "## 바로 실행 (건별)".into()]);
        l.extend(open.iter().map(|m| {
            let a = m.action;
            let tag = if a.interactive { ", 터미널" } else { "" };
            format!(
                "- [{}{tag}] {} — `diskwarden run {}`  ({}) · {}",
                risk(a.risk),
                a.title,
                a.id,
                display(a.run),
                basis(m)
            )
        }));
    }
    let done = done_list(p);
    if !done.is_empty() {
        l.extend([String::new(), "## 완료한 건별 정리".into()]);
        l.extend(done.iter().map(|(title, d)| {
            format!(
                "- ✓ {title} · 확보 {} · {}",
                gb(d.freed_bytes.max(0) as f64),
                d.at
            )
        }));
    }
    l.extend([String::new(), "## Mole 전체 정리 (mo clean)".into()]);
    l.extend(
        d.sections
            .iter()
            .map(|s| format!("- {}: {} ({}건)", s.name, gb(s.bytes), s.entry_count)),
    );
    if !j.risks.is_empty() {
        l.extend([String::new(), "## 위험".into()]);
        l.extend(
            j.risks
                .iter()
                .map(|r| format!("- [{}] {} — {}", sev(r.severity), r.item, r.why)),
        );
    }
    if !j.manual_suggestions.is_empty() {
        l.extend([String::new(), "## 참고 (LLM 제안, 자동 실행 안 함)".into()]);
        l.extend(j.manual_suggestions.iter().map(|s| {
            let est = s.est_gb.map(|g| format!(" ({g}GB)")).unwrap_or_default();
            let runs: String = related(p, &open, &s.title)
                .1
                .iter()
                .map(|m| format!(" · `diskwarden run {}`", m.action.id))
                .collect();
            format!("- **{}**{est}: {} — {}{runs}", s.title, s.how, s.why)
        }));
    }
    if let Some(a) = &p.agent_files {
        l.extend(leftovers_md(a));
    }
    l.extend([
        String::new(),
        format!("전체 승인: `diskwarden approve {0}` · 거절: `diskwarden reject {0}` · 창으로 보기: `diskwarden ui {0}`", p.id),
    ]);
    l.join("\n") + "\n"
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Turn `code` spans into <code> after escaping.
fn inline(s: &str) -> String {
    esc(s)
        .split('`')
        .enumerate()
        .map(|(i, part)| {
            if i % 2 == 1 {
                format!("<code>{part}</code>")
            } else {
                part.to_string()
            }
        })
        .collect()
}

const STYLE: &str = r#"
:root{--bg:#f6f5f3;--fg:#1c1917;--dim:#78716c;--card:#fff;--line:#e7e5e4;--accent:#0f766e;--accent-fg:#fff;--warn:#b45309;--bad:#b91c1c;--code:#f1efec}
@media (prefers-color-scheme:dark){:root{--bg:#1c1917;--fg:#f5f5f4;--dim:#a8a29e;--card:#26221f;--line:#3f3a36;--accent:#2dd4bf;--accent-fg:#06201d;--warn:#fbbf24;--bad:#f87171;--code:#322d29}}
*{box-sizing:border-box}
body{background:var(--bg);color:var(--fg);font:14px/1.5 -apple-system,system-ui,"Apple SD Gothic Neo","Malgun Gothic","Noto Sans CJK KR",sans-serif;margin:0;padding:20px 16px 40px;-webkit-user-select:text}
main{max-width:820px;margin:auto}
h1{font-size:19px;margin:0 0 2px} h2{font-size:12px;margin:26px 0 8px;color:var(--dim);text-transform:uppercase;letter-spacing:.06em}
.dim{color:var(--dim);font-size:12.5px}
.card{background:var(--card);border:1px solid var(--line);border-radius:10px;padding:14px}
.kpis{display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:10px;margin:14px 0}
.kpis>div{background:var(--card);border:1px solid var(--line);border-radius:10px;padding:10px 12px}
.kpis b{display:block;font-size:21px;font-variant-numeric:tabular-nums}
.v-approve{color:var(--accent)} .v-hold{color:var(--warn)}
.plan-head{display:flex;justify-content:space-between;align-items:baseline;gap:12px;flex-wrap:wrap;padding-bottom:10px;margin-bottom:6px;border-bottom:1px solid var(--line)}
.plan-size{font-size:19px;font-variant-numeric:tabular-nums}
.plan-risks{margin-top:12px}
.act{display:grid;grid-template-columns:1fr auto;gap:4px 12px;padding:12px 14px;border-bottom:1px solid var(--line)}
.act:last-child{border-bottom:0}
.act .t{font-weight:600} .act .btns{grid-row:1/3;grid-column:2;display:flex;gap:6px;align-items:start}
.act .out{grid-column:1/3;margin-top:6px;display:none}
.act .out.show{display:block}
button[data-cmd=preview].on{border-color:var(--dim);background:var(--code)}
.act pre{margin:0;max-height:220px;overflow:auto;background:var(--code);padding:8px;border-radius:6px;font-size:12px;white-space:pre-wrap}
.badge{font-size:11px;padding:1px 6px;border-radius:9px;border:1px solid currentColor;margin-left:6px;font-weight:500}
.sugg{list-style:none;margin:0;padding:0}
.sg{display:grid;grid-template-columns:6.2em 1fr;gap:14px;padding:12px 0;border-top:1px solid var(--line)} .sg:first-child{border-top:0;padding-top:2px}
.sg-size{font-size:20px;font-weight:700;line-height:1.25;color:var(--accent);text-align:right;font-variant-numeric:tabular-nums;white-space:nowrap}
.sg-size.none{font-size:13px;font-weight:500;color:var(--dim);padding-top:4px}
@media (max-width:480px){.sg{grid-template-columns:1fr;gap:2px}.sg-size{text-align:left}}
.sg-btns{display:flex;gap:6px;flex-wrap:wrap;margin-top:8px}
.est{font-size:12.5px;font-weight:600;margin-left:8px;color:var(--accent);font-variant-numeric:tabular-nums}
.badge.safe{color:var(--accent)} .badge.caution{color:var(--warn)}
button{font:inherit;font-size:13px;padding:5px 11px;border-radius:7px;border:1px solid var(--line);background:var(--card);color:var(--fg);cursor:pointer;white-space:nowrap}
button:hover:not(:disabled){border-color:var(--dim)}
button.primary{background:var(--accent);color:var(--accent-fg);border-color:var(--accent)}
button.armed{background:var(--bad);color:#fff;border-color:var(--bad)}
button:disabled{opacity:.45;cursor:default}
details{border-bottom:1px solid var(--line);padding:6px 0}
summary{display:grid;grid-template-columns:1fr 2fr auto auto;gap:10px;align-items:center;cursor:pointer}
.bar{height:7px;background:var(--line);border-radius:4px;overflow:hidden} .bar i{display:block;height:100%;background:var(--accent)}
.num{font-variant-numeric:tabular-nums}
ul{padding-left:18px;margin:6px 0} li{margin:5px 0}
.fda{border-color:var(--warn)} .fda button{margin-left:6px}
.risk.resolved{opacity:.6} .risk.resolved b{color:var(--accent)} .risk.high b{color:var(--bad)} .risk.medium b{color:var(--warn)} .risk.low b{color:var(--dim)}
code{background:var(--code);padding:1px 5px;border-radius:4px;font-size:12px}
.head{display:flex;justify-content:space-between;align-items:start;gap:12px}
.act{transition:opacity .5s,transform .5s,background .4s} .act.gone{opacity:0;transform:translateX(24px)}
.act.flash{background:color-mix(in srgb,var(--accent) 14%,transparent)}
#acts:not(:has(.act)){display:none}
[hidden]{display:none!important}
#wts .act,#afs .act{padding:10px 0} .wt-held summary{display:block;padding:8px 0;color:var(--dim)} .wt-held .act:last-child{border-bottom:0}
.plan-actions{display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin-top:12px}
.toast{position:fixed;left:50%;bottom:16px;transform:translateX(-50%);background:var(--fg);color:var(--bg);padding:8px 14px;border-radius:8px;font-size:13px;opacity:0;transition:opacity .2s;pointer-events:none}
.toast.show{opacity:.95}
.toast.busy::before{content:"";display:inline-block;width:11px;height:11px;margin-right:8px;vertical-align:-1px;border:2px solid currentColor;border-right-color:transparent;border-radius:50%;animation:spin .8s linear infinite}
@keyframes spin{to{transform:rotate(360deg)}}
@media (max-width:560px){summary{grid-template-columns:1fr auto}.bar,summary .dim{display:none}.act{grid-template-columns:1fr}.act .btns{grid-row:auto;grid-column:1}}
"#;

const SCRIPT: &str = r#"
const $=(s,r=document)=>r.querySelector(s), $$=(s,r=document)=>[...r.querySelectorAll(s)];
let busy=false, seq=0; const pending={};
function send(cmd,id,cb){ if(busy) return; busy=true; setBusy(true); const req=++seq; pending[req]=cb; window.ipc.postMessage(JSON.stringify({req,cmd,id})); }
function setBusy(b){ $$('button[data-cmd]').forEach(x=>{ if(!x.dataset.locked) x.disabled=b; }); }
// `sticky` keeps the toast (with a spinner) until the next toast replaces it.
let toastTimer=0;
function toast(t,sticky){ const el=$('.toast'); clearTimeout(toastTimer); el.textContent=t; el.classList.toggle('busy',!!sticky); el.classList.add('show');
  if(!sticky) toastTimer=setTimeout(()=>el.classList.remove('show'),2600); }
window.__ms={ progress(t){ if(busy) toast(t,true); }, done(req,ok,text,freed){ busy=false; setBusy(false); const cb=pending[req]; delete pending[req]; if(cb) cb(ok,text,freed); },
  free(t){ const el=$('#free'); if(el) el.textContent=t; },
  // Re-probed after a run: drop cards with nothing left, refresh estimates.
  keep(list){ const m=new Map(list);
    $$('#acts .act').forEach(c=>{ if(c.classList.contains('gone')) return;
      if(!m.has(c.dataset.id)){ c.classList.add('gone'); setTimeout(()=>{ c.remove(); if(!$('#acts .act')) $('#acts-empty').hidden=false; },600); return; }
      const e=$('.est',c), l=m.get(c.dataset.id); if(e){ e.textContent=l||''; e.hidden=!l; } }); sgSync(); } };
// 참고 rows point at the per-item cards above; a button goes when its card does.
const live=id=>$(`#acts .act[data-id="${id}"]:not(.gone)`);
function sgSync(){ $$('.sg-btns button').forEach(b=>{
  if(b.dataset.goto){ const cs=b.dataset.goto.split(' ').map(live).filter(Boolean); b.hidden=!cs.length;
    b.textContent=cs.length===1?`↑ ${cs[0].dataset.title}`:`↑ 건별 실행 ${cs.length}개 보기`; }
  else if(b.dataset.cmd==='terminal') b.hidden=!live(b.dataset.id); });
  $$('.sg-btns').forEach(r=>r.hidden=!$$('button',r).some(b=>!b.hidden)); }
$$('.sg-btns button').forEach(b=>{ b.onclick=()=>{
  if(!b.dataset.goto){ send(b.dataset.cmd,b.dataset.id,(ok,t)=>toast(t)); return; }
  const cs=b.dataset.goto.split(' ').map(live).filter(Boolean); if(!cs.length) return;
  cs[0].scrollIntoView({behavior:'smooth',block:'center'});
  cs.forEach(c=>{ c.classList.add('flash'); setTimeout(()=>c.classList.remove('flash'),1800); }); }; });
sgSync();
function arm(btn,label,go){ if(btn.classList.contains('armed')){ btn.classList.remove('armed'); btn.textContent=label; go(); return; }
  btn.classList.add('armed'); btn.textContent='확인: 실행'; setTimeout(()=>{ if(btn.classList.contains('armed')){ btn.classList.remove('armed'); btn.textContent=label; } },3500); }
$$('#acts .act').forEach(card=>{
  const id=card.dataset.id, out=$('.out',card), pre=$('pre',card);
  const show=(ok,text,freed)=>{ pre.textContent=(text||'(출력 없음)')+(freed!=null?`\n\n→ ${ok?'완료':'실패'} · 확보 ${freed}`:''); out.classList.add('show'); sync(); };
  const pv=$('button[data-cmd=preview]',card);
  const sync=()=>{ if(!pv) return; const open=out.classList.contains('show');
    pv.classList.toggle('on',open); pv.textContent=open?'접기':'미리보기'; };
  $$('button[data-cmd]',card).forEach(b=>{ const label=b.textContent; b.onclick=()=>{
    const cmd=b.dataset.cmd;
    // 미리보기 toggles: open output folds on a second press instead of re-running.
    if(cmd==='preview') { if(out.classList.contains('show')){ out.classList.remove('show'); sync(); return; }
      b.textContent='확인 중…'; send('preview',id,(ok,t)=>{ b.textContent=label; show(ok,t); sync(); }); }
    else if(cmd==='terminal') send('terminal',id,(ok,t)=>toast(t));
    else if(cmd==='copy') send('copy',id,(ok,t)=>toast(t));
    else arm(b,label,()=>{ b.textContent='실행 중…'; send('run',id,(ok,t,freed)=>{ b.textContent=label;
      if(!ok){ show(ok,t,freed); toast('실패 — 출력 확인'); return; }
      toast(`완료 · ${freed} 확보`); finish(card,freed); }); });
  }; });
});
// A finished item leaves the list and joins "완료".
function finish(card,freed){
  card.classList.add('gone'); sgSync();
  setTimeout(()=>{
    card.remove();
    const li=document.createElement('li'); li.textContent='✓ '+card.dataset.title+' ';
    const s=document.createElement('span'); s.className='dim'; s.textContent=`· 확보 ${freed} · 방금`; li.appendChild(s);
    $('#done').appendChild(li); $('#done-block').hidden=false;
    if(!$('#acts .act')) $('#acts-empty').hidden=false;
    wtRecount();
  },600);
}
// Agent worktrees arrive after the page (sizing takes a while).
const fmtGB=b=>(b/1e9).toFixed(2)+'GB';
function wtRecount(){ heldRecount(); const rows=$$('#wt-safe .act'), t=$('#wt-total'), c=$('#wt-count');
  if(!t) return; if(!rows.length){ t.closest('.plan-head').innerHTML='<div class=dim>지울 수 있는 worktree를 모두 정리했어요.</div>'; return; }
  t.textContent=fmtGB(rows.reduce((s,r)=>s+(+r.dataset.bytes),0)); c.textContent=rows.length; }
function heldRecount(){ const box=$('.wt-held'); if(!box) return; const rows=$$('.wt-held .act');
  if(!rows.length){ box.remove(); const h=$('#wts .plan-head'); if(h&&!$('#wt-total')) h.innerHTML='<div class=dim>정리할 worktree가 더 없어요.</div>'; return; }
  $('#held-count').textContent=rows.length; $('#held-total').textContent=fmtGB(rows.reduce((s,r)=>s+(+r.dataset.bytes),0)); }
__ms.wts=html=>{ const box=$('#wts'); if(!box) return; box.innerHTML=html;
  $$('#wt-safe .act').forEach(row=>{ const b=$('button[data-cmd=rmwt]',row), label=b.textContent;
    b.onclick=()=>arm(b,label,()=>{ b.textContent='삭제 중…'; send('rmwt',row.dataset.id,(ok,t,freed)=>{ b.textContent=label;
      if(!ok){ toast(t); return; } toast(`삭제 · ${freed} 확보`); finish(row,freed); }); }); });
  $$('.wt-held .act').forEach(row=>{ const b=$('button[data-cmd=rmwt-anyway]',row); if(!b) return; const label=b.textContent;
    b.onclick=()=>arm(b,label,()=>{ b.textContent='삭제 중…'; send('rmwt-anyway',row.dataset.id,(ok,t,freed)=>{ b.textContent=label;
      toast(t); if(ok) finish(row,freed); }); }); });
  const all=$('#rmwt-all'); if(all){ const label=all.textContent; all.onclick=()=>arm(all,label,()=>{ all.textContent='삭제 중…';
    send('rmwt-all','',(ok,t)=>{ all.textContent=label; toast(t); }); }); } };
{ const w=$('#wts'); if(w&&w.dataset.ready) __ms.wts(w.innerHTML); } // already found: bind its buttons
// rmwt-all reports each removal as [path, freed].
__ms.removed=list=>list.forEach(([p,freed])=>{ const row=$$('#wt-safe .act').find(r=>r.dataset.id===p); if(row) finish(row,freed); });
$$('[data-cmd=open-fda]').forEach(b=>b.onclick=()=>send('open-fda','',(ok,t)=>toast(t)));
// Agent leftovers: show the folder, or move the group to the Trash (two presses).
$$('#afs .act').forEach(row=>{ const id=row.dataset.id;
  const o=$('button[data-cmd=af-open]',row); if(o) o.onclick=()=>send('af-open',id,(ok,t)=>toast(t));
  const b=$('button[data-cmd=af-trash]',row); if(!b) return; const label=b.textContent;
  b.onclick=()=>arm(b,label,()=>{ b.textContent='옮기는 중…'; send('af-trash',id,(ok,t)=>{ b.textContent=label; toast(t);
    if(ok){ row.remove(); if(!$('#afs .act')) $('#afs-empty').hidden=false; } }); }); });
const rescan=$('#rescan'); if(rescan) rescan.onclick=()=>{ rescan.textContent='스캔 중… (1분쯤 걸려요)'; toast('스캔 중…',true); send('rescan','',(ok,t)=>{ rescan.textContent='다시 스캔'; toast(t); }); };
const ack=$('#ack'), approve=$('#approve');
if(ack&&approve){ approve.dataset.locked='1'; approve.disabled=true; ack.onchange=()=>{ approve.disabled=!ack.checked; approve.dataset.locked=ack.checked?'':'1'; }; }
if(approve){ const label=approve.textContent; approve.onclick=()=>arm(approve,label,()=>{ approve.textContent='재검증 후 실행 중…'; send('approve',ack&&ack.checked?'ack':'',(ok,t)=>{ approve.textContent=label; toast(t); }); }); }
const reject=$('#reject'); if(reject) reject.onclick=()=>send('reject','',(ok,t)=>toast(t));
// After approve/reject the window reloads this page from Rust with the new status.
// Every load (first open, or a reload after rescan/approve/reject) asks for the
// estimates itself, once `__ms` exists: a push from Rust can beat the page.
if($('#acts .act')) window.ipc.postMessage(JSON.stringify({req:0,cmd:'probe',id:''}));
"#;

/// What can be done about a suggestion from here: the review-only item it is
/// about (index into the digest) and the offered actions that handle that item.
fn related<'a>(p: &Proposal, open: &[&'a Match], title: &str) -> (Option<usize>, Vec<&'a Match>) {
    let item = review_item(title, &p.digest);
    let acts = item.map_or(vec![], |i| {
        let what = &p.digest.review_only[i].what;
        open.iter()
            .copied()
            .filter(|m| m.action.handles(what))
            .collect()
    });
    (item, acts)
}

/// An action already run successfully against this proposal: no longer offered.
fn finished(p: &Proposal, m: &Match) -> bool {
    p.last_run(m.action.id).is_some_and(ActionDone::ok)
}

/// Successful runs (latest per action, in run order) with their catalog titles.
fn done_list(p: &Proposal) -> Vec<(String, &ActionDone)> {
    let mut seen = std::collections::HashSet::new();
    let mut v: Vec<_> = p
        .actions_done
        .iter()
        .rev()
        .filter(|d| d.ok() && seen.insert(d.id.as_str()))
        .map(|d| (done_title(&d.id), d))
        .collect();
    v.reverse();
    v
}

fn done_title(id: &str) -> String {
    if let Some(path) = id.strip_prefix(ID_PREFIX) {
        let p = std::path::Path::new(path);
        // <repo>/.claude/worktrees/<name>
        let repo = p.ancestors().nth(3).and_then(|r| r.file_name());
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        return match repo {
            Some(r) => format!("worktree 삭제 · {}/{name}", r.to_string_lossy()),
            None => format!("worktree 삭제 · {name}"),
        };
    }
    find(id).map_or("(알 수 없는 액션)".into(), |a| a.title.into())
}

/// The agent-worktree section body, pushed into the page once found.
pub fn worktree_section(wts: &[Worktree], min_idle_days: f64) -> String {
    if wts.is_empty() {
        return "<div class=dim>Claude Code·Codex·Cursor가 남긴 worktree가 없어요.</div>".into();
    }
    let (safe, held): (Vec<_>, Vec<_>) = wts
        .iter()
        .partition(|w| w.blockers(min_idle_days).is_empty());
    let total = |v: &[&Worktree]| gb(v.iter().map(|w| w.bytes as f64).fold(0.0, |a, b| a + b));
    let row = |w: &Worktree, button: bool| {
        let mut why = w.blockers(min_idle_days).join(" · ");
        if why.is_empty() && w.locked == Some(Lock::Stale) {
            why = "끝난 세션이 남긴 잠금 (풀고 지워요)".into();
        }
        format!(
            r#"<div class="act wt" data-id="{path}" data-title="worktree 삭제 · {name}" data-bytes="{bytes}"><div><span class="t">{name}</span><span class="est">{size}</span><span class="badge {cls}">{agent}</span></div>
<div class="btns">{btn}</div>
<div class="dim">{why}{sep}{branch} · {idle:.0}일 전 · <code>{path}</code></div></div>"#,
            path = esc(&w.path.to_string_lossy()),
            name = esc(&w.name()),
            bytes = w.bytes,
            size = gb(w.bytes as f64),
            cls = if button { "safe" } else { "caution" },
            agent = esc(&w.agent),
            btn = if button {
                r#"<button data-cmd="rmwt">삭제</button>"#
            } else if w.in_use() {
                ""
            } else {
                r#"<button data-cmd="rmwt-anyway">그래도 삭제</button>"#
            },
            why = esc(&why),
            sep = if why.is_empty() { "" } else { " · " },
            branch = esc(w.branch.as_deref().unwrap_or("detached")),
            idle = w.idle_days,
        )
    };
    let safe_rows: String = safe.iter().map(|w| row(w, true)).collect();
    let head = if safe.is_empty() {
        r#"<div class="plan-head"><div class=dim>지금 지워도 되는 건 없어요. 아래는 작업이 남아 있을 수 있어 건드리지 않습니다.</div></div>"#.to_string()
    } else {
        format!(
            r#"<div class="plan-head"><div><b class=plan-size id=wt-total>{}</b> <span class=dim><span id=wt-count>{}</span>개 · 커밋 안 한 변경 없음 · 모든 커밋이 원격에 있음 · {min_idle_days:.0}일 넘게 안 씀</span></div><button id=rmwt-all data-cmd=rmwt-all class=primary>모두 삭제</button></div>"#,
            total(&safe),
            safe.len()
        )
    };
    let held_block = if held.is_empty() {
        String::new()
    } else {
        format!(
            r#"<details class=wt-held><summary>보류 <span id=held-count>{}</span>개 · <span id=held-total>{}</span> <span class=dim>— 작업이 남아 있을 수 있어 자동으로는 건드리지 않아요</span></summary>{}</details>"#,
            held.len(),
            total(&held),
            held.iter().map(|w| row(w, false)).collect::<String>()
        )
    };
    format!(
        r#"{head}<div id=wt-safe>{safe_rows}</div>{held_block}<div class=dim style="margin-top:8px">삭제는 누르는 순간 다시 확인한 뒤 <code>git worktree remove</code>로 해요. 브랜치는 지우지 않습니다. 보류 항목의 <b>그래도 삭제</b>는 커밋 안 한 변경을 저장소의 <code>git stash</code>에, 어느 브랜치에도 없는 커밋은 <code>diskwarden/…</code> 브랜치에 남긴 뒤 지워요. 두 경우 모두 git이 무시하는 파일(빌드 결과, <code>node_modules</code>, <code>.env</code> 등)은 남기지 않고 <b>영구히 지워요</b>. 실행 중인 세션이 쓰는 건 지울 수 없어요.</div>"#
    )
}

/// "HH:MM" from an RFC 3339 timestamp, for compact display.
fn hhmm(ts: &str) -> &str {
    ts.get(11..16).unwrap_or(ts)
}

/// The review window's page. `live` is the disk right now; without it the
/// proposal's scan-time figures are shown (they go stale as you clean).
pub fn page(p: &Proposal, actions: &[Match], live: Option<&Live>) -> String {
    let (j, d) = (&p.judgment, &p.digest);
    let open: Vec<&Match> = actions.iter().filter(|m| !finished(p, m)).collect();
    let max = d.sections.iter().map(|s| s.bytes).fold(1.0, f64::max);
    let acts: String = actions
        .iter()
        .filter(|m| !finished(p, m))
        .map(|m| {
            let a = m.action;
            let failed = match p.last_run(a.id) {
                Some(r) => format!(
                    r#"<span class="badge caution">지난 실행 실패 (exit {}) · {}</span>"#,
                    r.exit.map_or("?".into(), |c| c.to_string()),
                    hhmm(&r.at)
                ),
                None => String::new(),
            };
            let preview = if a.preview.is_empty() {
                String::new()
            } else {
                r#"<button data-cmd="preview">미리보기</button>"#.into()
            };
            let run = if a.interactive {
                r#"<button data-cmd="terminal">터미널에서 실행</button>"#
            } else {
                r#"<button data-cmd="run" class="primary">실행</button>"#
            };
            format!(
                r#"<div class="act" data-id="{id}" data-title="{title}"><div><span class="t">{title}</span>{est}<span class="badge {rk}">{rk}</span>{failed}</div>
<div class="btns">{preview}{run}</div>
<div class="dim">{note}{note_sep}{basis}<br><code>{cmd}</code></div>
<div class="out"><pre></pre></div></div>"#,
                id = a.id,
                title = esc(a.title),
                est = est_span(m),
                rk = risk(a.risk),
                note = esc(a.note),
                note_sep = if a.note.is_empty() { "" } else { " · " },
                basis = esc(&basis(m)),
                cmd = esc(&display(a.run)),
            )
        })
        .collect();
    // Always rendered so the script can move finished cards / show the empty state.
    let acts_block = format!(
        r#"<div class="card" id="acts" style="padding:0">{acts}</div>
<div class="card dim" id="acts-empty"{hide}>남은 건별 항목이 없습니다.</div>"#,
        hide = if acts.is_empty() { "" } else { " hidden" },
    );
    let done = done_list(p);
    let done_items: String = done
        .iter()
        .map(|(title, d)| {
            format!(
                "<li>✓ {} <span class=dim>· 확보 {} · {}</span></li>",
                esc(title),
                gb(d.freed_bytes.max(0) as f64),
                hhmm(&d.at)
            )
        })
        .collect();
    let done_block = format!(
        r#"<div id="done-block"{hide}><h2>완료</h2><div class="card"><ul id="done">{done_items}</ul></div></div>"#,
        hide = if done.is_empty() { " hidden" } else { "" },
    );
    let stale = if p.actions_done.iter().any(ActionDone::ok) {
        r#"<div class="dim" style="margin-bottom:8px">건별 정리를 실행해서 아래 수치는 실제와 다를 수 있어요. 최신 상태는 위의 <b>다시 스캔</b>으로.</div>"#
    } else {
        ""
    };
    let sections: String = d
        .sections
        .iter()
        .map(|s| {
            let entries: String = s
                .entries
                .iter()
                .map(|e| {
                    let now = if resolved(&e.what, live) { " <span class=dim>· 지금은 비어 있음</span>" } else { "" };
                    format!("<li>{}{now}</li>", esc(&e.what))
                })
                .collect();
            let more = if s.entry_count > s.entries.len() {
                format!("<li class=dim>외 {}건</li>", s.entry_count - s.entries.len())
            } else {
                String::new()
            };
            format!(
                "<details><summary><span>{}</span><span class=bar><i style=\"width:{:.1}%\"></i></span>\
                 <span class=num>{}</span><span class=dim>{}건</span></summary><ul>{entries}{more}</ul></details>",
                esc(&s.name),
                s.bytes / max * 100.0,
                gb(s.bytes),
                s.entry_count
            )
        })
        .collect();
    let cleared = cleared(j, live);
    let plan_actions = if p.status == Status::Pending {
        let hold = j.verdict == Verdict::Hold && !cleared;
        format!(
            r#"<div class="plan-actions">{ack}<button id="approve" data-cmd="approve" class="primary">mo clean 전체 실행 ({pot})</button><button id="reject" data-cmd="reject">이 제안 거절</button></div>"#,
            ack = if hold {
                r#"<label class="dim"><input type="checkbox" id="ack"> 위험 항목을 확인했고 그래도 실행</label>"#
            } else {
                ""
            },
            pot = gb(d.potential_bytes),
        )
    } else {
        format!(
            r#"<div class="plan-actions dim">이 제안은 <b>{}</b> 상태입니다.</div>"#,
            p.status.as_str()
        )
    };
    let risks: String = j
        .risks
        .iter()
        .map(|r| {
            if resolved(&r.item, live) {
                return format!(
                    "<li class=\"risk resolved\"><b>해소</b> <s>{}</s><div class=dim>휴지통이 지금 비어 있어서 해당 없음</div></li>",
                    esc(&r.item)
                );
            }
            format!(
                "<li class=\"risk {0}\"><b>{0}</b> {1}<div class=dim>{2}</div></li>",
                sev(r.severity),
                esc(&r.item),
                esc(&r.why)
            )
        })
        .collect();
    // Biggest first, size up front: the number is what decides whether it's
    // worth the manual work.
    let mut by_size: Vec<_> = j.manual_suggestions.iter().collect();
    by_size.sort_by(|a, b| b.est_gb.unwrap_or(0.0).total_cmp(&a.est_gb.unwrap_or(0.0)));
    let sugg: String = by_size
        .iter()
        .map(|s| {
            let size = match s.est_gb {
                Some(g) if g >= 0.01 => format!("<span class=sg-size>{}</span>", gb(g * 1e9)),
                Some(_) => "<span class=\"sg-size none\">소량</span>".into(),
                None => "<span class=\"sg-size none\">—</span>".into(),
            };
            // Buttons come from the fixed catalog and Mole's own line for the
            // item, never from the suggestion's text.
            let (item, acts) = related(p, &open, &s.title);
            let (pick, direct): (Vec<&Match>, Vec<&Match>) =
                acts.into_iter().partition(|m| m.action.interactive);
            let mut btns: String = pick
                .iter()
                .map(|m| {
                    format!(
                        r#"<button data-cmd="terminal" data-id="{}">{} · 터미널</button>"#,
                        m.action.id,
                        esc(m.action.title)
                    )
                })
                .collect();
            if !direct.is_empty() {
                let ids: Vec<_> = direct.iter().map(|m| m.action.id).collect();
                btns += &format!(r#"<button data-goto="{}"></button>"#, ids.join(" "));
            }
            if let Some(i) = item
                && let Some(o) = opener(&d.review_only[i].what)
            {
                btns += &format!(
                    r#"<button data-cmd="open-item" data-id="{i}">{}</button>"#,
                    esc(&o.label())
                );
            }
            let btns = if btns.is_empty() {
                btns
            } else {
                format!("<div class=sg-btns>{btns}</div>")
            };
            format!(
                "<li class=sg>{size}<div><b>{}</b><div>{}</div><div class=dim>{}</div>{btns}</div></li>",
                esc(&s.title),
                inline(&s.how),
                esc(&s.why)
            )
        })
        .collect();
    // The AI verdict is about the whole Mole plan only, so it lives in that
    // section's header, next to its size, risks and run button.
    let (verdict_class, verdict_text) = match j.verdict {
        Verdict::Approve => ("v-approve", "실행해도 안전"),
        Verdict::Hold if cleared => ("v-approve", "확인 필요였던 항목 해소됨"),
        Verdict::Hold => ("v-hold", "확인 필요"),
    };
    format!(
        r#"<!doctype html><html lang="ko"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>diskwarden</title><style>{STYLE}</style></head><body><main>
<div class=head><div><h1>디스크 정리</h1><div class=dim>{id} · {created} · 트리거: {reason} · Mole {mv}</div></div>
<button id=rescan data-cmd=rescan title="mo clean --dry-run 을 다시 돌립니다 (삭제 안 함)">다시 스캔</button></div>
<div class=kpis><div><span class=dim>여유 공간 (지금)</span><b id=free>{free}</b><span class=dim>스캔 시 {free_scan} · {trend}</span></div></div>
{fda}<div class=card>{summary}</div>
<h2>바로 실행 (건별)</h2>{acts_block}
{done_block}
{wt_block}
<h2>Mole 전체 정리 (mo clean)</h2>
<div class=card>
<div class=plan-head><div><b class=plan-size>{pot}</b> <span class=dim>{items}개 항목 · 캐시·로그 일괄 삭제(영구)</span></div>
<div class=plan-verdict><span class=dim>AI 검토</span> <b class="{verdict_class}">{verdict_text}</b> <span class=dim>{engine}</span></div></div>
{stale}{sections}{risk_block}{plan_actions}</div>
{sugg_block}{leftovers_block}
</main><div class=toast></div><script>{SCRIPT}</script></body></html>"#,
        id = esc(&p.id),
        created = esc(&p.created_at),
        reason = esc(&p.reason),
        mv = esc(&d.mole_version),
        pot = gb(d.potential_bytes),
        items = d.potential_items,
        free = gb(live.map_or(p.disk.free, |l| l.free) as f64),
        free_scan = gb(p.disk.free as f64),
        trend = esc(&trend_text(
            live.map_or(p.disk.growth.as_ref(), |l| l.trend.as_ref())
        )),
        engine = esc(&engine_label(&j.engine)),
        wt_block = match live.and_then(|l| l.worktrees.as_deref()) {
            None => String::new(),
            Some(html) => format!(
                r#"<h2>에이전트 worktree <span class=dim>(Claude Code · Codex · Cursor)</span></h2><div class=card id=wts{ready}>{body}</div>"#,
                ready = if html.is_empty() { "" } else { " data-ready=1" },
                body = if html.is_empty() {
                    "<span class=dim>찾는 중… (크기 계산에 잠시 걸려요)</span>"
                } else {
                    html
                },
            ),
        },
        summary = esc(&j.summary_ko),
        fda = if live.and_then(|l| l.full_disk_access) == Some(false) {
            r#"<div class="card fda"><b>전체 디스크 접근 권한이 없어요.</b> 그래서 스캔할 때마다 macOS가 “다른 앱의 데이터에 접근” 허용 창을 띄울 수 있어요. 시스템 설정 › 개인정보 보호 및 보안 › <b>전체 디스크 접근 권한</b>에서 diskwarden을 켜 주세요. <button data-cmd=open-fda>설정 열기</button></div>"#
        } else {
            ""
        },
        leftovers_block = p
            .agent_files
            .as_ref()
            .map(leftovers_html)
            .unwrap_or_default(),
        risk_block = if risks.is_empty() {
            String::new()
        } else {
            format!("<div class=plan-risks><div class=dim>주의할 점</div><ul>{risks}</ul></div>")
        },
        sugg_block = if sugg.is_empty() {
            String::new()
        } else {
            format!(
                "<h2>참고 <span class=dim>(설명은 LLM 제안 · 버튼은 고정 목록 · 자동 실행 안 함)</span></h2><div class=card><ul class=sugg>{sugg}</ul></div>"
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_agent_leftovers() {
        let l = Leftovers {
            bytes: 820_000_000,
            files: 108,
            groups: vec![Group {
                project: Some("/w/<zine>".into()),
                path: "/w/<zine>/outs".into(),
                files: 108,
                bytes: 819_700_000,
                written: 3,
                during_session: 105,
                idle_days: 22.7,
                candidates: vec![],
            }],
            more: 2,
            min_idle_days: 14.0,
            notes: vec!["could not list /w/<x>".into()],
        };
        let md = leftovers_md(&l).join("\n");
        assert!(md.contains("- **819.7MB** `/w/<zine> → outs` — 파일 108개 · 기록 확인 3"));
        assert!(md.contains("14일 넘게") && md.contains("외 2개 그룹"));
        let html = leftovers_html(&l);
        assert!(html.contains("<code>/w/&lt;zine&gt; → outs</code>"));
        assert!(html.contains(r#"data-id="/w/&lt;zine&gt;/outs""#));
        assert_eq!(html.matches(r#"data-cmd="af-trash""#).count(), 1);
        assert!(html.contains("<code>diskwarden agent-files</code>"));
        assert!(md.contains("- 참고: could not list /w/<x>"));
        assert!(html.contains("참고: could not list /w/&lt;x&gt;"));
    }

    #[test]
    fn escapes_and_code_spans() {
        assert_eq!(inline("run `a<b>` now"), "run <code>a&lt;b&gt;</code> now");
    }

    #[test]
    fn trend_in_words() {
        let g = |per_day, days| Growth {
            window_hours: 6.0,
            consumed_per_day_gb: per_day,
            days_to_full: days,
        };
        assert!(trend_text(None).contains("측정 중"));
        assert_eq!(
            trend_text(Some(&g(2.34, Some(12.0)))),
            "하루 약 2.3GB씩 줄어드는 중 · 약 12일 후 가득 참"
        );
        assert!(trend_text(Some(&g(-30.0, None))).contains("늘어나는 중"));
        assert_eq!(trend_text(Some(&g(0.0, None))), "최근 큰 변화 없음");
    }

    #[test]
    fn emptied_trash_clears_its_risk() {
        let p = crate::warden::tests::proposal("p", crate::util::ts(crate::util::now()));
        assert!(
            p.judgment
                .risks
                .iter()
                .any(|r| r.item.to_lowercase().starts_with("trash"))
        );
        let live = |trash_empty| Live {
            free: 1,
            trend: None,
            worktrees: None,
            trash_empty,
            full_disk_access: Some(false),
        };
        let full = page(&p, &[], Some(&live(false)));
        assert!(full.contains(r#"id="ack""#) && full.contains("확인 필요"));
        let empty = page(&p, &[], Some(&live(true)));
        assert!(empty.contains("risk resolved") && empty.contains("지금은 비어 있음"));
        assert!(
            !empty.contains(r#"id="ack""#),
            "no ack box once the only high risk is gone"
        );
        // Approving re-checks the Trash as it is then, not as it was drawn.
        assert!(!needs_ack(&p.judgment, true));
        assert!(needs_ack(&p.judgment, false));
        assert!(
            empty.contains("data-cmd=open-fda"),
            "no FDA → says how to grant it"
        );
    }

    #[test]
    fn verdict_lives_with_the_plan() {
        assert_eq!(engine_label("llm:haiku"), "Haiku");
        assert_eq!(engine_label("llm:haiku+guard"), "Haiku + 고정 규칙");
        assert_eq!(engine_label("rules"), "고정 규칙 (LLM 미사용)");
        let p = crate::warden::tests::proposal("p", crate::util::ts(crate::util::now()));
        let html = page(&p, &[], None);
        let plan = html.find("Mole 전체 정리 (mo clean)").unwrap();
        let verdict = html.find("AI 검토").unwrap();
        assert!(
            verdict > plan,
            "verdict is inside the plan section, not at the top"
        );
        assert!(html.contains("확인 필요"), "fixture has Trash → hold");
    }

    #[test]
    fn worktree_section_splits_safe_from_held() {
        let w = |name: &str, dirty, locked| Worktree {
            path: format!("/u/r/.claude/worktrees/{name}").into(),
            repo: "/u/r".into(),
            agent: "Claude Code".into(),
            branch: None,
            bytes: 2_000_000_000,
            idle_days: 9.0,
            dirty,
            unpushed: Some(0),
            locked,
        };
        let html = worktree_section(
            &[
                w("a", 0, None),
                w("b", 0, Some(Lock::Stale)),
                w("c", 3, None),
            ],
            3.0,
        );
        assert!(html.contains("모두 삭제") && html.contains(r#"id=wt-total>4.00GB"#));
        assert!(html.contains("끝난 세션이 남긴 잠금"));
        assert!(
            html.contains("보류 <span id=held-count>1</span>개")
                && html.contains("영구히 지워요")
                && html.contains("커밋 안 한 변경 3개")
        );
        assert_eq!(
            html.matches(r#"data-cmd="rmwt""#).count(),
            2,
            "no button on held"
        );
        assert_eq!(
            done_title("worktree:/u/r/.claude/worktrees/a"),
            "worktree 삭제 · r/a"
        );
        assert!(worktree_section(&[], 3.0).contains("없어요"));
    }

    #[test]
    fn suggestions_carry_their_actions() {
        use crate::actions::relevant;
        let mut p = crate::warden::tests::proposal("p", crate::util::ts(crate::util::now()));
        let ms = relevant(&p.digest, |_| true);
        let sugg = |html: &str| html[html.find("<ul class=sugg>").unwrap()..].to_string();
        let html = sugg(&page(&p, &ms, None));
        assert!(
            html.contains(r#"data-cmd="terminal" data-id="hf-cache""#),
            "picker opens straight from the row"
        );
        assert!(
            html.contains(r#"data-goto="docker-build-cache docker-dangling-images"#),
            "one-shot actions point at their cards"
        );
        assert!(markdown(&p, &ms).contains("`diskwarden run hf-cache`"));
        // Nothing offered (tool missing) → no dead buttons.
        assert!(!sugg(&page(&p, &[], None)).contains("data-cmd=\"terminal\""));
        // A finished action is no longer pointed at.
        p.actions_done.push(ActionDone {
            id: "docker-build-cache".into(),
            at: crate::util::ts(crate::util::now()),
            exit: Some(0),
            freed_bytes: 1,
        });
        assert!(!sugg(&page(&p, &ms, None)).contains("docker-build-cache"));
    }

    #[test]
    fn finished_actions_leave_the_list() {
        use crate::actions::relevant;
        use crate::util::{now, ts};
        let mut p = crate::warden::tests::proposal("p", ts(now()));
        let ms = relevant(&p.digest, |_| true);
        let card = |html: &str, id: &str| html.contains(&format!(r#"data-id="{id}""#));
        assert!(card(&page(&p, &ms, None), "npm-cache"));

        let run = |id: &str, exit| ActionDone {
            id: id.into(),
            at: ts(now()),
            exit,
            freed_bytes: 4_460_000_000,
        };
        p.actions_done.push(run("npm-cache", Some(0)));
        p.actions_done.push(run("docker-build-cache", Some(1)));
        let html = page(&p, &ms, None);
        assert!(!card(&html, "npm-cache"), "succeeded → removed");
        assert!(
            html.contains("✓ npm 캐시 비우기") && html.contains("4.46GB"),
            "listed as done"
        );
        assert!(
            card(&html, "docker-build-cache") && html.contains("지난 실행 실패"),
            "failed → stays, flagged"
        );
        assert!(html.contains("실제와 다를 수 있어요"), "plan marked stale");

        let md = markdown(&p, &ms);
        assert!(md.contains("## 완료한 건별 정리") && !md.contains("run npm-cache"));
    }
}
