//! Menu-bar / system-tray front end.
//!
//! - Never schedules scans itself (the OS scheduler runs `tick`), so quitting
//!   the tray never stops protection.
//! - Owns notifications while running: when a new pending proposal appears it
//!   posts a clickable notification; clicking opens the review window
//!   (`diskwarden ui <id>`, a separate process).
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use diskwarden_core::util::gb;
use diskwarden_core::{TickOutcome, Warden, disk};
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

enum UserEvent {
    Menu(MenuEvent),
    ScanFinished(String),
}

struct Items {
    open: MenuItem,
    scan: MenuItem,
    quit: MenuItem,
}

/// Also how often the menu-bar figure follows free space; the review window
/// uses the same interval so the two agree.
const REFRESH: Duration = disk::LIVE_REFRESH;

pub fn run(s: Warden) -> Result<()> {
    s.register_tray()?;
    let s = Arc::new(s);
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory); // menu bar only, no Dock icon
    }
    let proxy = event_loop.create_proxy();
    {
        let proxy = proxy.clone();
        MenuEvent::set_event_handler(Some(move |e| {
            let _ = proxy.send_event(UserEvent::Menu(e));
        }));
    }

    let items = Items {
        open: MenuItem::new("검토 창 열기", true, None),
        scan: MenuItem::new("지금 스캔 (삭제 안 함)", true, None),
        quit: MenuItem::new("종료", true, None),
    };
    let menu = Menu::new();
    menu.append_items(&[
        &items.open,
        &items.scan,
        &PredefinedMenuItem::separator(),
        &items.quit,
    ])?;

    let busy = Arc::new(AtomicBool::new(false));
    let mut menu = Some(menu);
    let mut tray: Option<TrayIcon> = None;
    // Persisted, so a restart doesn't re-notify, but a proposal created while
    // the tray was down still gets announced.
    let mut announced: Option<String> = s.announced();

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + REFRESH);
        match event {
            Event::NewEvents(StartCause::Init) => {
                // macOS requires the tray to be created once the loop is running.
                let builder = TrayIconBuilder::new()
                    .with_menu(Box::new(menu.take().expect("menu")))
                    .with_tooltip("diskwarden");
                // macOS tints a black template icon to match the menu bar;
                // elsewhere draw it in a fixed color that reads on light and dark taskbars.
                #[cfg(target_os = "macos")]
                let builder = builder.with_icon_templated(icon([0, 0, 0]));
                #[cfg(not(target_os = "macos"))]
                let builder = builder.with_icon(icon([20, 184, 166]));
                tray = builder.build().map_err(|e| eprintln!("tray: {e}")).ok();
                refresh(
                    &s,
                    &items,
                    tray.as_ref(),
                    busy.load(Ordering::SeqCst),
                    &mut announced,
                );
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => refresh(
                &s,
                &items,
                tray.as_ref(),
                busy.load(Ordering::SeqCst),
                &mut announced,
            ),
            Event::UserEvent(UserEvent::Menu(e)) => {
                if e.id == *items.quit.id() {
                    *flow = ControlFlow::Exit;
                    return;
                } else if e.id == *items.open.id() {
                    open_latest(&s);
                } else if e.id == *items.scan.id() && !busy.swap(true, Ordering::SeqCst) {
                    scan(&proxy);
                }
                refresh(
                    &s,
                    &items,
                    tray.as_ref(),
                    busy.load(Ordering::SeqCst),
                    &mut announced,
                );
            }
            // Double-clicking the app (or `open -a`) while this one runs: macOS
            // reopens this process instead of starting a second one.
            Event::Reopen { .. } => open_latest(&s),
            Event::UserEvent(UserEvent::ScanFinished(id)) => {
                busy.store(false, Ordering::SeqCst);
                if !id.is_empty() {
                    // The user asked for this scan: show the result right away.
                    s.mark_announced(&id);
                    announced = Some(id.clone());
                    open_window(&id);
                }
                refresh(&s, &items, tray.as_ref(), false, &mut announced);
            }
            _ => {}
        }
    })
}

fn scan(proxy: &EventLoopProxy<UserEvent>) {
    let proxy = proxy.clone();
    thread::spawn(move || {
        let id = match Warden::from_env().and_then(|s| s.tick(true)) {
            Ok(TickOutcome::Proposed(p)) | Ok(TickOutcome::AutoExecuted(p)) => p.id,
            Ok(TickOutcome::Quiet) => String::new(),
            Err(e) => {
                eprintln!("scan failed: {e:#}");
                diskwarden_core::notify::notify("diskwarden", &format!("스캔 실패: {e}"));
                String::new()
            }
        };
        let _ = proxy.send_event(UserEvent::ScanFinished(id));
    });
}

/// Post a clickable notification; true once clicked. Gives up after a day so
/// an ignored one doesn't keep a `diskwarden notify` process around forever.
#[cfg(target_os = "macos")]
pub(crate) fn wait_for_click(title: &str, body: &str) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let (title, body) = (title.to_string(), body.to_string());
    thread::spawn(move || {
        let _ = tx.send(clickable_notification(&title, &body));
    });
    rx.recv_timeout(std::time::Duration::from_secs(24 * 3600))
        .unwrap_or(false)
}

/// The review window for the pending proposal, else the latest one.
fn open_latest(s: &Warden) {
    if let Some(p) = s.pending().or_else(|| s.all().into_iter().next()) {
        open_window(&p.id);
    }
}

/// Open the review window in its own process.
fn open_window(id: &str) {
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = Command::new(exe).args(["ui", id]).spawn() {
                eprintln!("open window: {e}");
            }
        }
        Err(e) => eprintln!("open window: {e}"),
    }
}

fn refresh(
    s: &Warden,
    items: &Items,
    tray: Option<&TrayIcon>,
    busy: bool,
    announced: &mut Option<String>,
) {
    let free = disk::usage(&disk::root()).map(|(f, _)| f).unwrap_or(0);

    let pending = s.pending();
    let latest = pending.clone().or_else(|| s.all().into_iter().next());
    items.open.set_enabled(latest.is_some());
    match &pending {
        Some(p) => {
            let v = diskwarden_core::warden::verdict_str(p.judgment.verdict);
            // The menu bar already shows free space and a dot; the menu only
            // needs to say what opening the window gets you.
            items.open.set_text(format!(
                "검토 창 열기 — {} 정리 가능",
                gb(p.digest.potential_bytes)
            ));
            // The review window may have announced it (its own "다시 스캔").
            if let Some(a) = s.announced() {
                *announced = Some(a);
            }
            if announced.as_deref() != Some(p.id.as_str()) {
                *announced = Some(p.id.clone());
                s.mark_announced(&p.id);
                announce(
                    p.id.clone(),
                    gb(p.digest.potential_bytes),
                    v.to_string(),
                    s.cfg.notify,
                );
            }
        }
        None => items.open.set_text("검토 창 열기"),
    }
    if let Some(t) = tray {
        // A dot marks an open proposal next to the free-space figure.
        let mark = if pending.is_some() { "● " } else { "" };
        t.set_title(Some(format!("{mark}{:.0}G", free as f64 / 1e9)));
        let _ = t.set_tooltip(Some(format!("diskwarden · 여유 {}", gb(free as f64))));
    }
    items.scan.set_text(if busy {
        "스캔 중…"
    } else {
        "지금 스캔 (삭제 안 함)"
    });
    items.scan.set_enabled(!busy);
}

/// Post a notification for a new proposal; clicking it opens the review window.
fn announce(id: String, size: String, verdict: String, enabled: bool) {
    if !enabled {
        return;
    }
    thread::spawn(move || {
        let title = format!("{size} 정리할 수 있어요");
        let body = format!("판단: {verdict} · 눌러서 검토하고 바로 실행");
        if clickable_notification(&title, &body) {
            open_window(&id);
        }
    });
}

/// CFBundleIdentifier in packaging/macos/Info.plist.
#[cfg(target_os = "macos")]
const BUNDLE_ID: &str = "dev.diskwarden";

/// Returns true if the user clicked the notification (or its button).
#[cfg(target_os = "macos")]
fn clickable_notification(title: &str, body: &str) -> bool {
    use mac_notification_sys::{
        MainButton, Notification, NotificationResponse, get_bundle_identifier_or_default,
        set_application,
    };
    use std::sync::Once;
    static INIT: Once = Once::new();
    // Inside diskwarden.app we post as ourselves; a bare binary has no bundle
    // identity, so borrow Terminal's or macOS drops the notification.
    INIT.call_once(|| {
        if !(crate::in_app_bundle() && set_application(BUNDLE_ID).is_ok()) {
            let _ = set_application(&get_bundle_identifier_or_default("Terminal"));
        }
    });
    let mut n = Notification::new();
    n.main_button(MainButton::SingleAction("열기"))
        .wait_for_click(true);
    match mac_notification_sys::send_notification(title, Some("diskwarden"), body, Some(&n)) {
        Ok(NotificationResponse::Click) | Ok(NotificationResponse::ActionButton(_)) => true,
        Ok(_) => false,
        Err(e) => {
            eprintln!("notification: {e}");
            diskwarden_core::notify::plain(title, body);
            false
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn clickable_notification(title: &str, body: &str) -> bool {
    // TODO: click actions via notify-rust (Linux) / WinRT toast activation (Windows).
    diskwarden_core::notify::plain(title, body);
    false
}

/// 22×22 icon: a ring with a dot. On macOS only the alpha matters (template).
fn icon([r, g, b]: [u8; 3]) -> Icon {
    const N: u32 = 22;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    let c = (N as f32 - 1.0) / 2.0;
    for y in 0..N {
        for x in 0..N {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let on = (7.0..=9.5).contains(&d) || d <= 3.0;
            rgba.extend_from_slice(&[r, g, b, if on { 255 } else { 0 }]);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("valid icon")
}
