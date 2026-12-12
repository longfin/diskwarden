//! Review window: the proposal page in a system webview with working buttons.
//!
//! Runs as its own short-lived process (`diskwarden ui <id>`) so it never
//! competes with the tray for the main-thread event loop. The page can only
//! ask for: preview/run of a catalog action relevant to this proposal, opening
//! an interactive action in a terminal, showing a review-only item's folder or
//! app, approving or rejecting the proposal.
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use diskwarden_core::actions::{self, Match};
use diskwarden_core::util::{gb, run_with_timeout, size};
use diskwarden_core::worktrees::Worktree;
use diskwarden_core::{ScanStage, Status, TickOutcome, Warden, disk, report};

/// The proposal the window shows; "다시 스캔" switches it to the new one.
type Shown = Arc<Mutex<String>>;
/// Agent worktrees as last found (None until the first search finishes).
/// Only paths in here can be removed from the page.
type Found = Arc<Mutex<Option<Vec<Worktree>>>>;
use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

enum Ev {
    Done {
        req: u64,
        ok: bool,
        text: String,
        freed: Option<String>,
        reload: bool,
    },
    /// After a run: the actions still worth offering, with fresh estimates.
    Keep(Vec<(String, String)>),
    /// Agent-worktree section html, once found.
    Worktrees(String),
    /// Worktrees removed by "모두 삭제": (path, freed).
    Removed(Vec<(String, String)>),
    /// What the running scan is doing, for the sticky toast.
    Progress(String),
    /// Another `diskwarden ui <id>` was started: show that proposal here.
    Raise(String),
}

pub fn run(s: Warden, id: &str) -> Result<()> {
    let s = Arc::new(s);
    let pid: Shown = Arc::new(Mutex::new(s.get(id)?.id));
    // One review window: a second launch (tray menu, notification click,
    // double-clicking the app) hands its proposal to the open one and exits.
    let raise = s.state.join("ui.raise");
    let Ok(window_lock) = s.try_lock("review-window", "검토 창") else {
        std::fs::write(&raise, shown(&pid))?;
        return Ok(());
    };
    let _ = std::fs::remove_file(&raise); // left by a window that closed first
    let found: Found = Arc::new(Mutex::new(None));
    let event_loop = EventLoopBuilder::<Ev>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("diskwarden — 디스크 정리")
        .with_inner_size(LogicalSize::new(900.0, 860.0))
        .with_min_inner_size(LogicalSize::new(420.0, 400.0))
        .with_position(tao::dpi::LogicalPosition::new(120.0, 80.0))
        .build(&event_loop)?;
    // Opened from a notification or the tray: come to the front.
    window.set_focus();

    let probe_proxy = proxy.clone();
    {
        let proxy = proxy.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(300));
                if let Ok(id) = std::fs::read_to_string(&raise) {
                    let _ = std::fs::remove_file(&raise);
                    let _ = proxy.send_event(Ev::Raise(id));
                }
            }
        });
    }
    let ipc = {
        let (s, pid, found) = (s.clone(), pid.clone(), found.clone());
        move |req: wry::http::Request<String>| handle(&s, &pid, &found, req.body(), &proxy)
    };
    let builder = WebViewBuilder::new()
        .with_html(render(&s, &shown(&pid), &found)?)
        .with_ipc_handler(ipc);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().context("gtk vbox")?)?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;
    // The page is up instantly with "확인 중…" and asks for the probes
    // (seconds) once loaded: see the `probe` command.
    if s.cfg.worktrees.enabled {
        let (s, found, proxy) = (s.clone(), found.clone(), probe_proxy.clone());
        thread::spawn(move || {
            let wts = s.worktrees();
            let html = report::worktree_section(&wts, s.cfg.worktrees.min_idle_days);
            if let Ok(mut g) = found.lock() {
                *g = Some(wts);
            }
            let _ = proxy.send_event(Ev::Worktrees(html));
        });
    }

    // "여유 공간 (지금)" follows the disk like the menu-bar figure does; a
    // fixed deadline, so a stream of window events can't keep postponing it.
    let mut next_free = Instant::now() + disk::LIVE_REFRESH;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(next_free);
        let _held = &window_lock; // until the window's process exits
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *flow = ControlFlow::Exit,
            Event::NewEvents(StartCause::ResumeTimeReached { .. })
            | Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                let free = free_now();
                if !free.is_empty() {
                    let _ = webview.evaluate_script(&format!("__ms.free({})", json!(free)));
                }
                next_free = Instant::now() + disk::LIVE_REFRESH;
                *flow = ControlFlow::WaitUntil(next_free);
            }
            Event::UserEvent(Ev::Done {
                req,
                ok,
                text,
                freed,
                reload,
            }) => {
                if reload {
                    if let Ok(html) = render(&s, &shown(&pid), &found) {
                        let _ = webview.load_html(&html);
                    }
                    return;
                }
                let js = format!(
                    "__ms.done({req},{ok},{},{});__ms.free({})",
                    json!(text),
                    json!(freed),
                    json!(free_now())
                );
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(Ev::Keep(keep)) => {
                let _ = webview.evaluate_script(&format!("__ms.keep({})", json!(keep)));
            }
            Event::UserEvent(Ev::Worktrees(html)) => {
                let _ = webview.evaluate_script(&format!("__ms.wts({})", json!(html)));
            }
            Event::UserEvent(Ev::Raise(id)) => {
                if id != shown(&pid) && s.get(&id).is_ok() {
                    if let Ok(mut g) = pid.lock() {
                        *g = id;
                    }
                    if let Ok(html) = render(&s, &shown(&pid), &found) {
                        let _ = webview.load_html(&html);
                    }
                }
                window.set_minimized(false);
                window.set_focus();
            }
            Event::UserEvent(Ev::Progress(text)) => {
                let _ = webview.evaluate_script(&format!("__ms.progress({})", json!(text)));
            }
            Event::UserEvent(Ev::Removed(list)) => {
                let _ = webview.evaluate_script(&format!("__ms.removed({})", json!(list)));
            }
            _ => {}
        }
    });
}

fn shown(pid: &Shown) -> String {
    pid.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Probe in the background and push the result to the page (`__ms.keep`).
fn reprobe(s: &Arc<Warden>, pid: &str, proxy: &EventLoopProxy<Ev>) {
    let (s, pid, proxy) = (s.clone(), pid.to_string(), proxy.clone());
    thread::spawn(move || {
        if let Ok(p) = s.get(&pid) {
            let keep = s
                .actions_for(&p)
                .into_iter()
                .map(|m| {
                    let label = m.estimate.map(|e| e.label()).unwrap_or_default();
                    (m.action.id.to_string(), label)
                })
                .collect();
            let _ = proxy.send_event(Ev::Keep(keep));
        }
    });
}

/// Unprobed, so the window opens immediately; see [`reprobe`].
fn render(s: &Warden, pid: &str, found: &Found) -> Result<String> {
    let p = s.get(pid)?;
    let worktrees = s.cfg.worktrees.enabled.then(|| {
        found
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|w| report::worktree_section(&w, s.cfg.worktrees.min_idle_days))
            .unwrap_or_default()
    });
    let live = disk::usage(&disk::root())
        .ok()
        .map(|(free, _)| report::Live {
            free,
            trend: s.trend(),
            worktrees,
            trash_empty: diskwarden_core::probe::trash_empty(),
            full_disk_access: diskwarden_core::probe::full_disk_access(),
        });
    Ok(report::page(&p, &s.offered(&p), live.as_ref()))
}

fn free_now() -> String {
    disk::usage(&disk::root())
        .map(|(f, _)| gb(f as f64))
        .unwrap_or_default()
}

/// Parse a page request and run it off the UI thread.
fn handle(
    s: &Arc<Warden>,
    shown_pid: &Shown,
    found: &Found,
    body: &str,
    proxy: &EventLoopProxy<Ev>,
) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let req = v["req"].as_u64().unwrap_or(0);
    let cmd = v["cmd"].as_str().unwrap_or("").to_string();
    let id = v["id"].as_str().unwrap_or("").to_string();
    let (s, pid, shown_pid, found, proxy) = (
        s.clone(),
        shown(shown_pid),
        shown_pid.clone(),
        found.clone(),
        proxy.clone(),
    );
    thread::spawn(move || {
        let reply = |ok: bool, text: String, freed: Option<String>| {
            let _ = proxy.send_event(Ev::Done {
                req,
                ok,
                text,
                freed,
                reload: false,
            });
        };
        let result: Result<()> = (|| {
            match cmd.as_str() {
                "preview" | "run" | "terminal" => {
                    let p = s.get(&pid)?;
                    // Permission = catalog + relevant to this proposal (no probe: fast).
                    let offered = s.offered(&p);
                    let a = allowed(&offered, &id)?.action;
                    match cmd.as_str() {
                        "preview" => {
                            let c = actions::command(a.preview).context("no preview")?;
                            let o = run_with_timeout(c, Duration::from_secs(60))?;
                            let text = tail(&format!(
                                "$ {}\n{}{}",
                                actions::display(a.preview),
                                String::from_utf8_lossy(&o.stdout),
                                String::from_utf8_lossy(&o.stderr)
                            ));
                            reply(o.status.success(), text, None);
                        }
                        "run" => {
                            let r = s.run_action(a, false, Some(&pid))?;
                            let text =
                                tail(&format!("$ {}\n{}", actions::display(a.run), r.output));
                            reply(
                                r.exit == Some(0),
                                text,
                                Some(gb(r.freed_bytes.max(0) as f64)),
                            );
                            // Re-probe: one prune can empty its siblings
                            // (e.g. image prune also clears dangling images).
                            reprobe(&s, &pid, &proxy);
                        }
                        _ => {
                            open_terminal(a.id)?;
                            reply(true, "터미널에서 열었어요".into(), None);
                        }
                    }
                }
                "rmwt" => {
                    let wt = take_found(&found, |w| w.path.to_string_lossy() == id)
                        .into_iter()
                        .next()
                        .context("not in the list this window found")?;
                    match s.remove_worktree(&wt, Some(&pid)) {
                        Ok(b) => reply(true, format!("삭제: {}", wt.name()), Some(gb(b as f64))),
                        Err(e) => {
                            put_back(&found, vec![wt]);
                            reply(false, format!("삭제 안 함 — {e:#}"), None);
                        }
                    }
                }
                "rmwt-anyway" => {
                    let wt = take_found(&found, |w| w.path.to_string_lossy() == id)
                        .into_iter()
                        .next()
                        .context("not in the list this window found")?;
                    match s.remove_worktree_anyway(&wt, Some(&pid)) {
                        Ok((b, kept)) => {
                            let kept = if kept.is_empty() {
                                String::new()
                            } else {
                                format!(" · 보관: {}", kept.join(", "))
                            };
                            reply(
                                true,
                                format!("삭제: {}{kept}", wt.name()),
                                Some(gb(b as f64)),
                            )
                        }
                        Err(e) => {
                            put_back(&found, vec![wt]);
                            reply(false, format!("삭제 안 함 — {e:#}"), None);
                        }
                    }
                }
                "rmwt-all" => {
                    let min = s.cfg.worktrees.min_idle_days;
                    let todo = take_found(&found, |w| w.blockers(min).is_empty());
                    let (mut done, mut kept, mut total) = (vec![], vec![], 0u64);
                    for wt in todo {
                        match s.remove_worktree(&wt, Some(&pid)) {
                            Ok(b) => {
                                total += b;
                                done.push((wt.path.to_string_lossy().into_owned(), gb(b as f64)));
                            }
                            Err(_) => kept.push(wt),
                        }
                    }
                    let text = if kept.is_empty() {
                        format!("{}개 삭제 · {} 확보", done.len(), gb(total as f64))
                    } else {
                        format!(
                            "{}개 삭제 · {} 확보 · {}개는 그새 바뀌어서 남겨 둠",
                            done.len(),
                            gb(total as f64),
                            kept.len()
                        )
                    };
                    put_back(&found, kept);
                    let _ = proxy.send_event(Ev::Removed(done));
                    reply(true, text, None);
                }
                "approve" => {
                    let mut p = s.get(&pid)?;
                    // The page hid the box if the Trash was empty when it was
                    // drawn; check again now, before anything is deleted.
                    if id != "ack"
                        && report::needs_ack(&p.judgment, diskwarden_core::probe::trash_empty())
                    {
                        reply(
                            false,
                            "휴지통에 다시 항목이 생겼어요 — 위험 항목을 확인하고 다시 실행하세요"
                                .into(),
                            None,
                        );
                        thread::sleep(Duration::from_millis(1500));
                        let _ = proxy.send_event(Ev::Done {
                            req: 0,
                            ok: false,
                            text: String::new(),
                            freed: None,
                            reload: true,
                        });
                        return Ok(());
                    }
                    let ok = s.execute(&mut p, "ui")?;
                    let text = match p.status {
                        Status::Done => format!(
                            "완료 · {} 확보",
                            gb(p.freed_bytes.unwrap_or(0).max(0) as f64)
                        ),
                        Status::Aborted => "계획이 커져서 중단했어요 — 다시 스캔하세요".into(),
                        other => format!("{} (exit {:?})", other.as_str(), p.mole_exit),
                    };
                    reply(ok, text, None);
                    thread::sleep(Duration::from_millis(1500)); // let the toast show, then re-render
                    let _ = proxy.send_event(Ev::Done {
                        req: 0,
                        ok,
                        text: String::new(),
                        freed: None,
                        reload: true,
                    });
                }
                "reject" => {
                    let mut p = s.get(&pid)?;
                    s.reject(&mut p)?;
                    reply(true, "거절했어요".into(), None);
                    thread::sleep(Duration::from_millis(1200));
                    let _ = proxy.send_event(Ev::Done {
                        req: 0,
                        ok: true,
                        text: String::new(),
                        freed: None,
                        reload: true,
                    });
                }
                "probe" => reprobe(&s, &pid, &proxy),
                // Show a review-only item's folder / owning app. What opens is
                // worked out here from Mole's line; the page only names the item.
                "open-item" => {
                    let p = s.get(&pid)?;
                    let item = id
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| p.digest.review_only.get(i))
                        .context("no such review item")?;
                    let o = actions::opener(&item.what).context("nothing to open for it")?;
                    let ok = o.command().status()?.success();
                    let text = if ok {
                        "열었어요"
                    } else {
                        "열지 못했어요"
                    };
                    reply(ok, text.into(), None);
                }
                // Agent leftovers: the page names a group; the core checks it
                // is one this proposal lists and re-scans before moving anything.
                "af-open" => {
                    let path = s.agent_files_path(&pid, &id)?;
                    // Reveal, never open: a group can be an agent-built .app
                    // or other package, and opening that would run it.
                    let mut c = if cfg!(target_os = "macos") {
                        let mut c = std::process::Command::new("open");
                        c.arg("-R").arg(&path);
                        c
                    } else {
                        let dir = if path.is_dir() {
                            path
                        } else {
                            path.parent().context("no folder")?.to_path_buf()
                        };
                        actions::Opener::Dir(dir).command()
                    };
                    let ok = c.status()?.success();
                    let text = if ok {
                        "열었어요"
                    } else {
                        "열지 못했어요"
                    };
                    reply(ok, text.into(), None);
                }
                "af-trash" => match s.trash_agent_files(&pid, &id) {
                    Ok(t) => {
                        let moved = format!("{} · 파일 {}개", size(t.bytes as f64), t.files);
                        match t.failed {
                            None => reply(
                                true,
                                format!(
                                    "휴지통으로 옮김 · {moved} (휴지통을 비우면 공간이 확보돼요)"
                                ),
                                None,
                            ),
                            Some(e) => reply(
                                false,
                                format!("일부만 휴지통으로 옮김 · {moved} — 나머지는 그대로: {e}"),
                                None,
                            ),
                        }
                    }
                    Err(e) => reply(false, format!("옮기지 않음 — {e:#}"), None),
                },
                "open-fda" => {
                    std::process::Command::new("open")
                        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
                        .status()?;
                    reply(
                        true,
                        "목록에 없으면 + 로 ~/Applications/diskwarden.app 을 추가하세요".into(),
                        None,
                    );
                }
                "rescan" => {
                    let mut progress = |stage: ScanStage| {
                        let text = match stage {
                            ScanStage::Mole(section) => format!("스캔 중 · {section}"),
                            ScanStage::Judge => "스캔 끝 · AI 검토 중…".to_string(),
                        };
                        let _ = proxy.send_event(Ev::Progress(text));
                    };
                    let text = match s.tick_with(true, &mut progress)? {
                        TickOutcome::Proposed(p) | TickOutcome::AutoExecuted(p) => {
                            // We're already showing it: the tray shouldn't notify again.
                            s.mark_announced(&p.id);
                            let text =
                                format!("새 제안 · {} 정리 가능", gb(p.digest.potential_bytes));
                            if let Ok(mut g) = shown_pid.lock() {
                                *g = p.id;
                            }
                            text
                        }
                        TickOutcome::Quiet => "변화 없음".into(),
                    };
                    reply(true, text, None);
                    thread::sleep(Duration::from_millis(1200));
                    let _ = proxy.send_event(Ev::Done {
                        req: 0,
                        ok: true,
                        text: String::new(),
                        freed: None,
                        reload: true,
                    });
                }
                other => anyhow::bail!("unknown command {other}"),
            }
            Ok(())
        })();
        if let Err(e) = result {
            reply(false, format!("오류: {e:#}"), None);
        }
    });
}

/// Take matching worktrees out of the found list (they're being removed).
fn take_found(found: &Found, f: impl Fn(&Worktree) -> bool) -> Vec<Worktree> {
    let Ok(mut g) = found.lock() else {
        return vec![];
    };
    let Some(list) = g.as_mut() else {
        return vec![];
    };
    let (take, keep): (Vec<_>, Vec<_>) = list.drain(..).partition(|w| f(w));
    *list = keep;
    take
}

/// A removal that git refused stays listed.
fn put_back(found: &Found, wts: Vec<Worktree>) {
    if let Ok(mut g) = found.lock()
        && let Some(list) = g.as_mut()
    {
        list.extend(wts);
    }
}

/// Only actions the page was rendered with may run.
fn allowed<'a>(ms: &'a [Match], id: &str) -> Result<&'a Match> {
    ms.iter()
        .find(|m| m.action.id == id)
        .with_context(|| format!("action {id} is not offered for this proposal"))
}

fn tail(s: &str) -> String {
    const MAX: usize = 8000;
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= MAX {
        return s.to_string();
    }
    format!("…{}", chars[chars.len() - MAX..].iter().collect::<String>())
}

/// Interactive actions (TUI pickers) need a real terminal.
fn open_terminal(action_id: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "macos")]
    {
        let mut cmd = format!(
            "'{}' run {action_id}",
            exe.display().to_string().replace('\'', r"'\''")
        );
        if let Some(state) = std::env::var_os("DISKWARDEN_STATE") {
            cmd = format!(
                "DISKWARDEN_STATE='{}' {cmd}",
                state.to_string_lossy().replace('\'', r"'\''")
            );
        }
        let script = format!(
            "tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell",
            cmd.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let st = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status()?;
        anyhow::ensure!(st.success(), "osascript failed");
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        anyhow::bail!(
            "터미널에서 직접 실행하세요: {} run {action_id}",
            exe.display()
        )
    }
}
