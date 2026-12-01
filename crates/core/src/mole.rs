//! Adapter around the Mole CLI (`mo`). The only module that runs Mole.
//!
//! Mole ships per-platform CLIs (macOS: main branch, Windows/Linux: separate
//! branches) with the same command surface. Only the macOS output format has
//! been verified against this parser; format drift is detected and refused.
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::util::{now, parse_size, run_streaming, run_with_timeout, strip_ansi, ts};

static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([○⊙◎✓])\s+(.*)$").unwrap());
static TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Potential space:\s*([\d.]+\s*[KMGT]?B)\s*·\s*(\d+)\s*items").unwrap()
});
static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Mole version\s+(\S+)").unwrap());

const MAX_ENTRIES: usize = 8; // keep the LLM digest small

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Digest {
    pub potential_bytes: f64,
    pub potential_items: u64,
    /// Ordered by size, largest first.
    pub sections: Vec<Section>,
    /// Large items Mole will NOT touch and recommends a human review (⊙).
    pub review_only: Vec<ReviewItem>,
    /// Skips and hints (◎).
    pub notes: Vec<String>,
    #[serde(default)]
    pub scanned_at: String,
    #[serde(default)]
    pub mole_version: String,
    #[serde(default)]
    pub duration_s: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Section {
    pub name: String,
    pub bytes: f64,
    pub entry_count: usize,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub what: String,
    pub bytes: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewItem {
    pub section: String,
    pub what: String,
    pub bytes: f64,
}

/// Parse `mo clean --dry-run` human output.
/// `○` will be cleaned, `⊙` review-only, `◎` note/skip, `✓` nothing to do.
pub fn parse_dry_run(text: &str) -> Result<Digest> {
    let text = strip_ansi(text);
    let mut d = Digest::default();
    let mut cur = "misc".to_string();
    for line in text.lines().map(str::trim_end) {
        if let Some(rest) = line.trim_start().strip_prefix('➤') {
            cur = rest.trim().to_string();
            continue;
        }
        if let Some(c) = TOTAL.captures(line) {
            d.potential_bytes = parse_size(&c[1]);
            d.potential_items = c[2].parse().unwrap_or(0);
            continue;
        }
        let Some(c) = ITEM.captures(line) else {
            continue;
        };
        let body = c[2].to_string();
        match &c[1] {
            "○" => {
                let bytes = parse_size(body.rsplit('·').next().unwrap_or(&body));
                let sec = match d.sections.iter_mut().position(|s| s.name == cur) {
                    Some(i) => &mut d.sections[i],
                    None => {
                        d.sections.push(Section {
                            name: cur.clone(),
                            bytes: 0.0,
                            entry_count: 0,
                            entries: vec![],
                        });
                        d.sections.last_mut().unwrap()
                    }
                };
                sec.bytes += bytes;
                sec.entries.push(Entry { what: body, bytes });
            }
            "⊙" => d.review_only.push(ReviewItem {
                section: cur.clone(),
                bytes: parse_size(&body),
                what: body,
            }),
            "◎" => d.notes.push(body),
            _ => {}
        }
    }
    for s in &mut d.sections {
        s.entries.sort_by(|a, b| b.bytes.total_cmp(&a.bytes));
        s.entry_count = s.entries.len();
        s.entries.truncate(MAX_ENTRIES);
    }
    d.sections.sort_by(|a, b| b.bytes.total_cmp(&a.bytes));
    if d.potential_bytes > 0.0 && d.sections.is_empty() {
        // Mole reported work but we understood none of it: the format drifted.
        bail!("could not parse `mo clean --dry-run` output (Mole format changed?)");
    }
    Ok(d)
}

/// The section a `➤ Name` header line opens.
fn section_name(line: &str) -> Option<String> {
    let name = strip_ansi(line)
        .trim_start()
        .strip_prefix('➤')?
        .trim()
        .to_string();
    (!name.is_empty()).then_some(name)
}

pub struct Mole {
    pub bin: PathBuf,
}

impl Mole {
    pub fn locate() -> Result<Self> {
        if let Ok(p) = which::which("mo") {
            return Ok(Self { bin: p });
        }
        let home = dirs::home_dir().unwrap_or_default();
        for p in ["/opt/homebrew/bin/mo", "/usr/local/bin/mo"]
            .map(PathBuf::from)
            .into_iter()
            .chain([home.join(".local/bin/mo")])
        {
            if p.is_file() {
                return Ok(Self { bin: p });
            }
        }
        bail!(
            "Mole (`mo`) not found. macOS: brew install tw93/tap/mole · see https://github.com/tw93/Mole"
        )
    }

    fn command(&self, args: &[&str]) -> Command {
        // The Windows CLI may resolve to a PowerShell script (unverified).
        let is_ps1 = self
            .bin
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ps1"));
        let mut c = if is_ps1 {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&self.bin);
            c
        } else {
            Command::new(&self.bin)
        };
        c.args(args);
        c
    }

    pub fn version(&self) -> String {
        run_with_timeout(self.command(&["--version"]), Duration::from_secs(30))
            .ok()
            .and_then(|o| {
                VERSION
                    .captures(&String::from_utf8_lossy(&o.stdout))
                    .map(|c| c[1].to_string())
            })
            .unwrap_or_else(|| "unknown".into())
    }

    /// Preview only. Never deletes.
    pub fn scan(&self) -> Result<Digest> {
        self.scan_with(&mut |_| {})
    }

    /// [`Mole::scan`], naming each section (`➤ Developer tools`) as Mole starts it.
    pub fn scan_with(&self, on_section: &mut dyn FnMut(&str)) -> Result<Digest> {
        let t0 = now();
        let o = run_streaming(
            self.command(&["clean", "--dry-run"]),
            Duration::from_secs(900),
            &mut |line| {
                if let Some(name) = section_name(line) {
                    on_section(&name);
                }
            },
        )?;
        if !o.status.success() {
            bail!(
                "mo clean --dry-run failed ({}): {}",
                o.status,
                tail(&o.stderr)
            );
        }
        let mut d = parse_dry_run(&combined(&o))?;
        d.scanned_at = ts(t0);
        d.mole_version = self.version();
        d.duration_s = ((now() - t0).num_milliseconds() as f64 / 100.0).round() / 10.0;
        Ok(d)
    }

    /// Real cleanup. stdin is not a TTY, so Mole cleans user-level items only, without prompts.
    pub fn clean(&self) -> Result<Output> {
        #[cfg(unix)]
        if unsafe { libc::geteuid() } == 0 {
            bail!("refusing to run as root");
        }
        run_with_timeout(self.command(&["clean"]), Duration::from_secs(1800))
    }
}

pub fn combined(o: &Output) -> String {
    strip_ansi(&format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    ))
}

fn tail(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let chars: Vec<char> = s.chars().collect();
    chars[chars.len().saturating_sub(300)..].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const FIXTURE: &str = include_str!("../tests/fixtures/dry_run_macos.txt");

    #[test]
    fn parses_macos_dry_run() {
        let d = parse_dry_run(FIXTURE).unwrap();
        assert_eq!(d.potential_items, 99);
        assert!((d.potential_bytes - 11.29e9).abs() < 1.0);
        assert_eq!(d.sections[0].name, "User essentials", "largest first");
        let dev = d
            .sections
            .iter()
            .find(|s| s.name == "Developer tools")
            .unwrap();
        assert_eq!(dev.entry_count, 3);
        assert_eq!(
            dev.entries[0].what,
            "npm cache directory · 3 items, 4.46GB dry"
        );
        assert_eq!(d.review_only.len(), 3);
        assert_eq!(d.notes.len(), 1);
    }

    #[test]
    fn reads_section_headers() {
        assert_eq!(
            section_name("\x1b[1;35m➤ Developer tools\x1b[0m").as_deref(),
            Some("Developer tools")
        );
        assert_eq!(section_name("  ○ npm cache directory · 3 items"), None);
        assert_eq!(section_name("➤ "), None);
    }

    #[test]
    fn detects_format_drift() {
        assert!(parse_dry_run("totally new layout\nPotential space: 3.00GB · 10 items\n").is_err());
    }

    #[test]
    fn nothing_to_clean_is_fine() {
        let d = parse_dry_run("➤ Browsers\n  ✓ Nothing to clean\n").unwrap();
        assert!(d.sections.is_empty());
    }
}
