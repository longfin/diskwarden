//! Small shared helpers.
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, Local, SecondsFormat};
use regex::Regex;
use serde::Serialize;
use serde::de::DeserializeOwned;

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[a-zA-Z]").unwrap());
static SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([\d.]+)\s*(TB|GB|MB|KB|kB|B)\b").unwrap());

/// Where user tools (mo, brew, docker…) usually live. launchd jobs get exactly
/// these as PATH; a Finder-launched app gets them appended to its own.
pub fn tool_dirs() -> Vec<String> {
    let home = dirs::home_dir().unwrap_or_default();
    vec![
        format!("{}/.local/bin", home.display()),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
    ]
}

/// `PATH` with any [`tool_dirs`] it lacks appended.
pub fn path_with_tool_dirs(current: &str) -> String {
    let mut dirs: Vec<String> = std::env::split_paths(current)
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .collect();
    for d in tool_dirs() {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs.join(":")
}

pub fn strip_ansi(s: &str) -> String {
    ANSI.replace_all(s, "").into_owned()
}

/// First `<number><unit>` in `s`, in bytes (Mole uses decimal units).
pub fn parse_size(s: &str) -> f64 {
    let Some(c) = SIZE.captures(s) else {
        return 0.0;
    };
    let n: f64 = c[1].parse().unwrap_or(0.0);
    let unit = match &c[2] {
        "TB" => 1e12,
        "GB" => 1e9,
        "MB" => 1e6,
        "KB" | "kB" => 1e3, // Mole says KB, Docker says kB
        _ => 1.0,
    };
    n * unit
}

pub fn gb(bytes: f64) -> String {
    format!("{:.2}GB", bytes / 1e9)
}

/// Like [`gb`], but in MB below 1GB.
pub fn size(bytes: f64) -> String {
    if bytes >= 1e9 {
        gb(bytes)
    } else {
        format!("{:.1}MB", bytes / 1e6)
    }
}

pub fn now() -> DateTime<Local> {
    Local::now()
}

pub fn ts(t: DateTime<Local>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn parse_ts(s: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(s).ok()
}

pub fn hours_since(s: &str) -> Option<f64> {
    parse_ts(s).map(|t| (now().fixed_offset() - t).num_seconds() as f64 / 3600.0)
}

pub fn load_json<T: DeserializeOwned>(p: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// Write atomically (tmp + rename) so a crash never leaves half a file.
pub fn save_json<T: Serialize>(p: &Path, data: &T) -> Result<()> {
    write_atomic(p, &serde_json::to_string_pretty(data)?)
}

pub fn write_atomic(p: &Path, text: &str) -> Result<()> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, p).with_context(|| format!("writing {}", p.display()))
}

/// Run a command with stdin closed, capturing output, killing it after `timeout`.
pub fn run_with_timeout(cmd: Command, timeout: Duration) -> Result<Output> {
    run_streaming(cmd, timeout, &mut |_| {})
}

/// [`run_with_timeout`], also handing each stdout line to `on_line` as it is
/// written (on the calling thread, within the polling interval).
pub fn run_streaming(
    mut cmd: Command,
    timeout: Duration,
    on_line: &mut dyn FnMut(&str),
) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    let out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    // Drain pipes on threads so a chatty child can't deadlock on a full pipe.
    let (tx, rx) = mpsc::channel::<String>();
    let t_out = thread::spawn(move || {
        let mut out = BufReader::new(out);
        let (mut all, mut line) = (Vec::new(), Vec::new());
        while out.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            // Nobody listens after a timeout; keep draining regardless.
            let _ = tx.send(String::from_utf8_lossy(&line).trim_end().to_string());
            all.append(&mut line);
        }
        all
    });
    let t_err = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    // Poll fast first (most commands finish in milliseconds), back off to 200ms.
    let mut nap = Duration::from_millis(1);
    let status = loop {
        rx.try_iter().for_each(|l| on_line(&l));
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} timed out after {}s", timeout.as_secs());
        }
        thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(200));
    };
    let stdout = t_out.join().unwrap_or_default();
    rx.try_iter().for_each(|l| on_line(&l));
    Ok(Output {
        status,
        stdout,
        stderr: t_err.join().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("28 items, 5.68GB dry"), 5.68e9);
        assert_eq!(parse_size("64 items, 910.7MB dry"), 910.7e6);
        assert_eq!(parse_size("would clean"), 0.0);
    }

    #[test]
    fn ansi() {
        assert_eq!(strip_ansi("\x1b[1;32mok\x1b[0m"), "ok");
    }

    #[cfg(unix)]
    #[test]
    fn streams_lines_and_keeps_output() {
        let mut c = Command::new("sh");
        c.args(["-c", "printf 'a\\nb\\n'; printf 'tail'"]);
        let mut seen = vec![];
        let o =
            run_streaming(c, Duration::from_secs(5), &mut |l| seen.push(l.to_string())).unwrap();
        assert_eq!(seen, ["a", "b", "tail"]);
        assert_eq!(o.stdout, b"a\nb\ntail");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills() {
        let mut c = Command::new("sleep");
        c.arg("5");
        assert!(run_with_timeout(c, Duration::from_millis(300)).is_err());
        let mut c = Command::new("echo");
        c.arg("hi");
        assert_eq!(
            run_with_timeout(c, Duration::from_secs(5)).unwrap().stdout,
            b"hi\n"
        );
    }
}
