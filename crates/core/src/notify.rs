//! Best-effort desktop notifications. Never fails the caller.
#[cfg(unix)]
use std::process::{Command, Stdio};

use std::sync::OnceLock;

/// Posts a notification; `open` is the proposal a click should show.
pub type Handler = fn(title: &str, body: &str, open: Option<&str>);

static HANDLER: OnceLock<Handler> = OnceLock::new();

/// Let a GUI build post clickable notifications instead. Without one, macOS
/// falls back to `osascript`, whose notifications open Script Editor on click.
pub fn set_handler(h: Handler) {
    let _ = HANDLER.set(h);
}

pub fn notify(title: &str, body: &str) {
    notify_open(title, body, None);
}

/// Like [`notify`], but a click opens proposal `open` (when a handler is set).
pub fn notify_open(title: &str, body: &str, open: Option<&str>) {
    match HANDLER.get() {
        Some(h) => h(title, body, open),
        None => {
            let _ = imp(title, body);
        }
    }
}

/// The plain, unclickable notification (what handlers fall back to).
pub fn plain(title: &str, body: &str) {
    let _ = imp(title, body);
}

#[cfg(target_os = "macos")]
fn imp(title: &str, body: &str) -> std::io::Result<()> {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc(body),
        esc(title)
    );
    Command::new("osascript")
        .args(["-e", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn imp(title: &str, body: &str) -> std::io::Result<()> {
    Command::new("notify-send")
        .args(["--app-name=diskwarden", title, body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(())
}

#[cfg(windows)]
fn imp(_title: &str, _body: &str) -> std::io::Result<()> {
    // TODO: native toast (needs an AppUserModelID). The tray app surfaces proposals meanwhile.
    Ok(())
}
