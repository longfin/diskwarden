//! Proposal rendering: Markdown for terminals, and the interactive page shown
//! in the review window (`diskwarden ui`). The page talks to Rust only via
//! `window.ipc.postMessage({cmd, id})`; Rust answers with `__ms.done(...)`.
use crate::actions::{Match, Risk, display};
use crate::judge::{Severity, Verdict};
use crate::util::gb;
use crate::warden::{Proposal, Status, verdict_str};

fn trend(p: &Proposal) -> String {
    match &p.disk.growth {
        None => "n/a".into(),
        Some(g) => match g.days_to_full {
            Some(d) => format!("{}GB/day, ~{d}일 후 가득 참", g.consumed_per_day_gb),
            None => format!("{}GB/day", g.consumed_per_day_gb),
        },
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
            "- 여유 공간: {} · 추세: {}",
            gb(p.disk.free as f64),
            trend(p)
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
    if !actions.is_empty() {
        l.extend([String::new(), "## 바로 실행 (건별)".into()]);
        l.extend(actions.iter().map(|m| {
            let a = m.action;
            let tag = if a.interactive { ", 터미널" } else { "" };
            format!(
                "- [{}{tag}] {} — `diskwarden run {}`  ({}) · 근거: {}",
                risk(a.risk),
                a.title,
                a.id,
                display(a.run),
                evidence(m)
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
            format!("- **{}**{est}: {} — {}", s.title, s.how, s.why)
        }));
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
.act{display:grid;grid-template-columns:1fr auto;gap:4px 12px;padding:12px 14px;border-bottom:1px solid var(--line)}
.act:last-child{border-bottom:0}
.act .t{font-weight:600} .act .btns{grid-row:1/3;grid-column:2;display:flex;gap:6px;align-items:start}
.act pre{grid-column:1/3;margin:6px 0 0;max-height:220px;overflow:auto;background:var(--code);padding:8px;border-radius:6px;font-size:12px;white-space:pre-wrap;display:none}
.act pre.show{display:block}
.badge{font-size:11px;padding:1px 6px;border-radius:9px;border:1px solid currentColor;margin-left:6px;font-weight:500}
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
.risk.high b{color:var(--bad)} .risk.medium b{color:var(--warn)} .risk.low b{color:var(--dim)}
code{background:var(--code);padding:1px 5px;border-radius:4px;font-size:12px}
.plan-actions{display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin-top:12px}
.toast{position:fixed;left:50%;bottom:16px;transform:translateX(-50%);background:var(--fg);color:var(--bg);padding:8px 14px;border-radius:8px;font-size:13px;opacity:0;transition:opacity .2s;pointer-events:none}
.toast.show{opacity:.95}
@media (max-width:560px){summary{grid-template-columns:1fr auto}.bar,summary .dim{display:none}.act{grid-template-columns:1fr}.act .btns{grid-row:auto;grid-column:1}}
"#;

const SCRIPT: &str = r#"
const $=(s,r=document)=>r.querySelector(s), $$=(s,r=document)=>[...r.querySelectorAll(s)];
let busy=false, seq=0; const pending={};
function send(cmd,id,cb){ if(busy) return; busy=true; setBusy(true); const req=++seq; pending[req]=cb; window.ipc.postMessage(JSON.stringify({req,cmd,id})); }
function setBusy(b){ $$('button[data-cmd]').forEach(x=>{ if(!x.dataset.locked) x.disabled=b; }); }
function toast(t){ const el=$('.toast'); el.textContent=t; el.classList.add('show'); setTimeout(()=>el.classList.remove('show'),2600); }
window.__ms={ done(req,ok,text,freed){ busy=false; setBusy(false); const cb=pending[req]; delete pending[req]; if(cb) cb(ok,text,freed); },
  free(t){ const el=$('#free'); if(el) el.textContent=t; } };
function arm(btn,label,go){ if(btn.classList.contains('armed')){ btn.classList.remove('armed'); btn.textContent=label; go(); return; }
  btn.classList.add('armed'); btn.textContent='확인: 실행'; setTimeout(()=>{ if(btn.classList.contains('armed')){ btn.classList.remove('armed'); btn.textContent=label; } },3500); }
$$('.act').forEach(card=>{
  const id=card.dataset.id, out=$('pre',card);
  const show=(ok,text,freed)=>{ out.textContent=(text||'(출력 없음)')+(freed!=null?`\n\n→ ${ok?'완료':'실패'} · 확보 ${freed}`:''); out.classList.add('show'); };
  $$('button[data-cmd]',card).forEach(b=>{ const label=b.textContent; b.onclick=()=>{
    const cmd=b.dataset.cmd;
    if(cmd==='preview') { b.textContent='확인 중…'; send('preview',id,(ok,t)=>{ b.textContent=label; show(ok,t); }); }
    else if(cmd==='terminal') send('terminal',id,(ok,t)=>toast(t));
    else if(cmd==='copy') send('copy',id,(ok,t)=>toast(t));
    else arm(b,label,()=>{ b.textContent='실행 중…'; send('run',id,(ok,t,freed)=>{ b.textContent=label; show(ok,t,freed); toast(ok?`완료 · ${freed} 확보`:'실패 — 출력 확인'); }); });
  }; });
});
const ack=$('#ack'), approve=$('#approve');
if(ack&&approve){ approve.dataset.locked='1'; approve.disabled=true; ack.onchange=()=>{ approve.disabled=!ack.checked; approve.dataset.locked=ack.checked?'':'1'; }; }
if(approve){ const label=approve.textContent; approve.onclick=()=>arm(approve,label,()=>{ approve.textContent='재검증 후 실행 중…'; send('approve','',(ok,t)=>{ approve.textContent=label; toast(t); }); }); }
const reject=$('#reject'); if(reject) reject.onclick=()=>send('reject','',(ok,t)=>toast(t));
// After approve/reject the window reloads this page from Rust with the new status.
"#;

/// The review window's page.
pub fn page(p: &Proposal, actions: &[Match]) -> String {
    let (j, d) = (&p.judgment, &p.digest);
    let max = d.sections.iter().map(|s| s.bytes).fold(1.0, f64::max);
    let acts: String = actions
        .iter()
        .map(|m| {
            let a = m.action;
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
                r#"<div class="act" data-id="{id}"><div><span class="t">{title}</span><span class="badge {rk}">{rk}</span></div>
<div class="btns">{preview}{run}</div>
<div class="dim">{note}{note_sep}근거(Mole): {ev}<br><code>{cmd}</code></div><pre></pre></div>"#,
                id = a.id,
                title = esc(a.title),
                rk = risk(a.risk),
                note = esc(a.note),
                note_sep = if a.note.is_empty() { "" } else { " · " },
                ev = esc(&evidence(m)),
                cmd = esc(&display(a.run)),
            )
        })
        .collect();
    let acts_block = if acts.is_empty() {
        r#"<div class="card dim">이번 스캔에서 건별로 실행할 수 있는 항목이 없습니다.</div>"#
            .to_string()
    } else {
        format!(r#"<div class="card" style="padding:0">{acts}</div>"#)
    };
    let sections: String = d
        .sections
        .iter()
        .map(|s| {
            let entries: String = s.entries.iter().map(|e| format!("<li>{}</li>", esc(&e.what))).collect();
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
    let plan_actions = if p.status == Status::Pending {
        let hold = j.verdict == Verdict::Hold;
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
            format!(
                "<li class=\"risk {0}\"><b>{0}</b> {1}<div class=dim>{2}</div></li>",
                sev(r.severity),
                esc(&r.item),
                esc(&r.why)
            )
        })
        .collect();
    let sugg: String = j
        .manual_suggestions
        .iter()
        .map(|s| {
            let est = s.est_gb.map(|g| format!(" · {g}GB")).unwrap_or_default();
            format!(
                "<li><b>{}</b><span class=dim>{est}</span><div>{}</div><div class=dim>{}</div></li>",
                esc(&s.title),
                inline(&s.how),
                esc(&s.why)
            )
        })
        .collect();
    let verdict = verdict_str(j.verdict);
    format!(
        r#"<!doctype html><html lang="ko"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>diskwarden</title><style>{STYLE}</style></head><body><main>
<h1>디스크 정리</h1><div class=dim>{id} · {created} · 트리거: {reason} · Mole {mv}</div>
<div class=kpis><div><span class=dim>Mole 전체 계획</span><b>{pot}</b><span class=dim>{items} items</span></div>
<div><span class=dim>여유 공간</span><b id=free>{free}</b><span class=dim>{trend}</span></div>
<div><span class=dim>판단</span><b class="v-{verdict}">{verdict}</b><span class=dim>{engine}</span></div></div>
<div class=card>{summary}</div>
<h2>바로 실행 (건별)</h2>{acts_block}
<h2>Mole 전체 정리 (mo clean)</h2><div class=card>{sections}{plan_actions}</div>
{risk_block}{sugg_block}
</main><div class=toast></div><script>{SCRIPT}</script></body></html>"#,
        id = esc(&p.id),
        created = esc(&p.created_at),
        reason = esc(&p.reason),
        mv = esc(&d.mole_version),
        pot = gb(d.potential_bytes),
        items = d.potential_items,
        free = gb(p.disk.free as f64),
        trend = esc(&trend(p)),
        engine = esc(&j.engine),
        summary = esc(&j.summary_ko),
        risk_block = if risks.is_empty() {
            String::new()
        } else {
            format!("<h2>위험</h2><div class=card><ul>{risks}</ul></div>")
        },
        sugg_block = if sugg.is_empty() {
            String::new()
        } else {
            format!(
                "<h2>참고 <span class=dim>(LLM 제안, 자동 실행 안 함)</span></h2><div class=card><ul>{sugg}</ul></div>"
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_code_spans() {
        assert_eq!(inline("run `a<b>` now"), "run <code>a&lt;b&gt;</code> now");
    }
}
