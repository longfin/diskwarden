//! Register with the OS: periodic `tick`, plus the tray at login (GUI builds).
//! macOS: LaunchAgents · Linux: systemd user timer + XDG autostart · Windows: Task Scheduler.
//! Only the macOS path has been exercised so far.
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::config::Config;

/// Absolute path of the running binary, so jobs survive toolchain upgrades
/// as long as the binary itself stays put (cargo install / brew / installer).
fn exe() -> Result<PathBuf> {
    std::env::current_exe()?
        .canonicalize()
        .context("resolving current executable")
}

fn run(cmd: &mut Command) -> Result<()> {
    let st = cmd
        .status()
        .with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !st.success() {
        bail!("{:?} failed: {st}", cmd.get_program());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::config::LABEL;

    fn tray_label() -> String {
        format!("{LABEL}.tray")
    }

    fn plist(label: &str) -> PathBuf {
        dirs::home_dir()
            .unwrap_or_default()
            .join(format!("Library/LaunchAgents/{label}.plist"))
    }

    fn xml_esc(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    /// `kind` is "tick" (periodic, background) or "tray" (at login, restarted if it crashes).
    pub fn render(
        label: &str,
        exe: &str,
        kind: &str,
        interval: u64,
        state: &str,
        path_env: &str,
    ) -> String {
        let (exe, state, path_env) = (xml_esc(exe), xml_esc(state), xml_esc(path_env));
        let schedule = if kind == "tick" {
            format!(
                "<key>StartInterval</key><integer>{interval}</integer>\n  <key>RunAtLoad</key><true/>\n  \
                 <key>ProcessType</key><string>Background</string>\n  <key>LowPriorityIO</key><true/>\n  \
                 <key>Nice</key><integer>10</integer>"
            )
        } else {
            "<key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n  \
             <key>ProcessType</key><string>Interactive</string>\n  \
             <key>LimitLoadToSessionType</key><string>Aqua</string>"
                .to_string()
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key><array><string>{exe}</string><string>{kind}</string></array>
  {schedule}
  <key>EnvironmentVariables</key><dict>
    <key>PATH</key><string>{path_env}</string>
    <key>DISKWARDEN_STATE</key><string>{state}</string>
  </dict>
  <key>StandardOutPath</key><string>{state}/{kind}.out</string>
  <key>StandardErrorPath</key><string>{state}/{kind}.err</string>
</dict>
</plist>
"#
        )
    }

    fn domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn load(label: &str, body: &str) -> Result<String> {
        let p = plist(label);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, body)?;
        let target = format!("{}/{label}", domain());
        let _ = Command::new("launchctl")
            .args(["bootout", &target])
            .output();
        // bootout returns before a running job (the tray) has exited, and
        // bootstrapping meanwhile fails with "5: Input/output error".
        for _ in 0..50 {
            let loaded = Command::new("launchctl")
                .args(["print", &target])
                .output()
                .is_ok_and(|o| o.status.success());
            if !loaded {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let mut last = Ok(());
        for _ in 0..3 {
            last = run(Command::new("launchctl")
                .args(["bootstrap", &domain()])
                .arg(&p));
            if last.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        last?;
        Ok(p.display().to_string())
    }

    pub fn install(cfg: &Config, state: &Path, with_tray: bool) -> Result<Vec<String>> {
        std::fs::create_dir_all(state)?;
        let home = dirs::home_dir().unwrap_or_default();
        let path_env = format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            home.display()
        );
        let (exe, st) = (
            exe()?.to_string_lossy().into_owned(),
            state.to_string_lossy().into_owned(),
        );
        let mut done = vec![load(
            LABEL,
            &render(LABEL, &exe, "tick", cfg.interval_seconds, &st, &path_env),
        )?];
        if with_tray {
            let l = tray_label();
            done.push(load(&l, &render(&l, &exe, "tray", 0, &st, &path_env))?);
        }
        Ok(done)
    }

    pub fn uninstall() -> Result<()> {
        for label in [LABEL.to_string(), tray_label()] {
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("{}/{label}", domain())])
                .output();
            let p = plist(&label);
            if p.exists() {
                std::fs::remove_file(p)?;
            }
        }
        Ok(())
    }

    pub fn installed() -> bool {
        plist(LABEL).exists()
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::*;

    fn unit_dir() -> PathBuf {
        dirs::config_dir().unwrap_or_default().join("systemd/user")
    }

    fn autostart() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_default()
            .join("autostart/diskwarden.desktop")
    }

    pub fn install(cfg: &Config, state: &Path, with_tray: bool) -> Result<Vec<String>> {
        let dir = unit_dir();
        std::fs::create_dir_all(&dir)?;
        let exe = exe()?;
        std::fs::write(
            dir.join("diskwarden.service"),
            format!(
                "[Unit]\nDescription=diskwarden tick\n\n[Service]\nType=oneshot\nNice=10\nIOSchedulingClass=idle\n\
                 Environment=DISKWARDEN_STATE={}\nExecStart=\"{}\" tick\n",
                state.display(),
                exe.display()
            ),
        )?;
        std::fs::write(
            dir.join("diskwarden.timer"),
            format!(
                "[Unit]\nDescription=diskwarden periodic tick\n\n[Timer]\nOnBootSec=2min\nOnUnitActiveSec={}s\n\n\
                 [Install]\nWantedBy=timers.target\n",
                cfg.interval_seconds
            ),
        )?;
        run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run(Command::new("systemctl").args(["--user", "enable", "--now", "diskwarden.timer"]))?;
        let mut done = vec![dir.join("diskwarden.timer").display().to_string()];
        if with_tray {
            let p = autostart();
            std::fs::create_dir_all(p.parent().unwrap())?;
            std::fs::write(
                &p,
                format!(
                    "[Desktop Entry]\nType=Application\nName=diskwarden\nExec=env DISKWARDEN_STATE={} \"{}\" tray\n\
                     X-GNOME-Autostart-enabled=true\n",
                    state.display(),
                    exe.display()
                ),
            )?;
            done.push(p.display().to_string());
        }
        Ok(done)
    }

    pub fn uninstall() -> Result<()> {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", "diskwarden.timer"])
            .output();
        for f in ["diskwarden.service", "diskwarden.timer"] {
            let _ = std::fs::remove_file(unit_dir().join(f));
        }
        let _ = std::fs::remove_file(autostart());
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
        Ok(())
    }

    pub fn installed() -> bool {
        unit_dir().join("diskwarden.timer").exists()
    }
}

#[cfg(windows)]
mod imp {
    use super::*;

    const TASK: &str = "diskwarden";
    const TRAY_TASK: &str = "diskwarden-tray";

    pub fn install(cfg: &Config, _state: &Path, with_tray: bool) -> Result<Vec<String>> {
        let minutes = (cfg.interval_seconds / 60).max(1).to_string();
        let exe = exe()?;
        let tr = format!("\"{}\" tick", exe.display());
        run(Command::new("schtasks").args([
            "/Create", "/F", "/SC", "MINUTE", "/MO", &minutes, "/TN", TASK, "/TR", &tr,
        ]))?;
        let mut done = vec![format!("Task Scheduler: {TASK}")];
        if with_tray {
            let tr = format!("\"{}\" tray", exe.display());
            run(Command::new("schtasks").args([
                "/Create", "/F", "/SC", "ONLOGON", "/TN", TRAY_TASK, "/TR", &tr,
            ]))?;
            done.push(format!("Task Scheduler: {TRAY_TASK}"));
        }
        Ok(done)
    }

    pub fn uninstall() -> Result<()> {
        for t in [TASK, TRAY_TASK] {
            let _ = Command::new("schtasks")
                .args(["/Delete", "/F", "/TN", t])
                .output();
        }
        Ok(())
    }

    pub fn installed() -> bool {
        Command::new("schtasks")
            .args(["/Query", "/TN", TASK])
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

pub use imp::{install, installed, uninstall};

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn plists_have_expected_shape() {
        let x = super::imp::render("l", "/a&b/diskwarden", "tick", 900, "/s", "/bin");
        assert!(x.contains("<string>/a&amp;b/diskwarden</string><string>tick</string>"));
        assert!(x.contains("<integer>900</integer>") && x.contains("Background"));
        let t = super::imp::render("l.tray", "/x", "tray", 0, "/s", "/bin");
        assert!(
            t.contains("<string>tray</string>")
                && t.contains("SuccessfulExit")
                && !t.contains("StartInterval")
        );
    }
}
