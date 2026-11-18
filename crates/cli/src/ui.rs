//! Review window: the proposal page in a system webview with working buttons.
//!
//! Runs as its own short-lived process (`diskwarden ui <id>`) so it never
//! competes with the tray for the main-thread event loop. The page can only
//! ask for: preview/run of a catalog action relevant to this proposal, opening
//! an interactive action in a terminal, approving or rejecting the proposal.
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use diskwarden_core::actions::{self, Match};
use diskwarden_core::util::{gb, run_with_timeout};
use diskwarden_core::{Status, TickOutcome, Warden, disk, report};

/// The proposal the window shows; "다시 스캔" switches it to the new one.
type Shown = Arc<Mutex<String>>;
use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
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
}

pub fn run(s: Warden, id: &str) -> Result<()> {
    let s = Arc::new(s);
    let pid: Shown = Arc::new(Mutex::new(s.get(id)?.id));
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
    let ipc = {
        let (s, pid) = (s.clone(), pid.clone());
        move |req: wry::http::Request<String>| handle(&s, &pid, req.body(), &proxy)
    };
    let builder = WebViewBuilder::new()
        .with_html(render(&s, &shown(&pid))?)
        .with_ipc_handler(ipc);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().context("gtk vbox")?)?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;
    // The page is up instantly with "확인 중…"; probes (seconds) fill it in.
    reprobe(&s, &shown(&pid), &probe_proxy);

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *flow = ControlFlow::Exit,
            Event::UserEvent(Ev::Done {
                req,
                ok,
                text,
                freed,
                reload,
            }) => {
                if reload {
                    if let Ok(html) = render(&s, &shown(&pid)) {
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
fn render(s: &Warden, pid: &str) -> Result<String> {
    let p = s.get(pid)?;
    let live = disk::usage(&disk::root())
        .ok()
        .map(|(free, _)| report::Live {
            free,
            trend: s.trend(),
        });
    Ok(report::page(&p, &s.offered(&p), live.as_ref()))
}

fn free_now() -> String {
    disk::usage(&disk::root())
        .map(|(f, _)| gb(f as f64))
        .unwrap_or_default()
}

/// Parse a page request and run it off the UI thread.
fn handle(s: &Arc<Warden>, shown_pid: &Shown, body: &str, proxy: &EventLoopProxy<Ev>) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let req = v["req"].as_u64().unwrap_or(0);
    let cmd = v["cmd"].as_str().unwrap_or("").to_string();
    let id = v["id"].as_str().unwrap_or("").to_string();
    let (s, pid, shown_pid, proxy) = (
        s.clone(),
        shown(shown_pid),
        shown_pid.clone(),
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
                "approve" => {
                    let mut p = s.get(&pid)?;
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
                "rescan" => {
                    let text = match s.tick(true)? {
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
