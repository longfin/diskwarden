//! Best-effort desktop notifications. Never fails the caller.
#[cfg(unix)]
use std::process::{Command, Stdio};

pub fn notify(title: &str, body: &str) {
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
