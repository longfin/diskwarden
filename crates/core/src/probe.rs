//! Measure what a per-item action would actually free, so the review window
//! only offers actions that have something to do, and shows how much.
//!
//! Matching an action to Mole's output (see [`crate::actions::relevant`]) only
//! says "this tool has data here". A probe asks the tool itself, read-only:
//! `docker system df`, `brew cleanup -n`, `brew autoremove -n`, a directory size.
use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;

use crate::actions::{self, Match};
use crate::util::{gb, parse_size, run_with_timeout};

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Estimate {
    /// Bytes the action should free, when the tool can say.
    pub bytes: Option<f64>,
    /// Number of things it would remove, when that's what the tool reports.
    pub count: Option<u64>,
    /// `bytes` is an upper bound (e.g. "unused images" before the age filter).
    pub upper_bound: bool,
    /// Where the figure comes from, shown to the user ("Mole", "docker system df", …).
    pub source: &'static str,
}

impl Estimate {
    fn bytes(b: f64, source: &'static str) -> Self {
        Self {
            bytes: Some(b),
            count: None,
            upper_bound: false,
            source,
        }
    }

    /// Nothing to do: hide the action.
    pub fn is_empty(&self) -> bool {
        match (self.count, self.bytes) {
            (Some(c), _) => c == 0,
            (None, Some(b)) => b < 1e6, // under 1MB isn't worth a button
            (None, None) => false,
        }
    }

    pub fn label(&self) -> String {
        match (self.bytes, self.count) {
            (Some(b), Some(c)) if self.upper_bound => format!("최대 {} · {c}개", gb(b)),
            (Some(b), _) if self.upper_bound => format!("최대 {}", gb(b)),
            (Some(b), _) => format!("예상 {}", gb(b)),
            (None, Some(c)) => format!("{c}개"),
            (None, None) => String::new(),
        }
    }
}

/// How each catalog action is measured.
enum Probe {
    /// Trust the size on the Mole line that matched (specific enough for caches).
    MoleLine,
    /// `docker system df` reclaimable for one type; `bool` = upper bound only.
    DockerDf(&'static str, bool),
    DockerDangling,
    /// Exactly what `image prune -a --filter until=720h` targets: images older
    /// than 30 days that no container (running or stopped) uses.
    DockerOldImages,
    BrewCleanup,
    BrewAutoremove,
    /// Size of a directory (`~/` expanded); missing = nothing to do.
    Dir(&'static str),
    /// Can't be measured up front (interactive pickers, opening Finder).
    Unknown,
}

fn probe_for(id: &str) -> Probe {
    match id {
        "docker-build-cache" => Probe::DockerDf("Build Cache", false),
        "docker-stopped-containers" => Probe::DockerDf("Containers", false),
        // Not `docker system df` Images: that counts every unused image, while
        // this action only removes those older than 30 days.
        "docker-old-images" => Probe::DockerOldImages,
        "docker-dangling-images" => Probe::DockerDangling,
        "brew-cleanup" => Probe::BrewCleanup,
        "brew-autoremove" => Probe::BrewAutoremove,
        "lima-prune" => Probe::Dir(if cfg!(target_os = "macos") {
            "~/Library/Caches/lima"
        } else {
            "~/.cache/lima"
        }),
        "hf-cache" | "mole-purge" | "open-trash" | "xcode-unavailable-sims" => Probe::Unknown,
        _ => Probe::MoleLine,
    }
}

/// Runs probes for one render, sharing one `docker system df` call.
#[derive(Default)]
pub struct Prober {
    docker_df: OnceCell<Option<HashMap<String, f64>>>,
    used_images: OnceCell<Option<String>>,
}

impl Prober {
    /// `sha256:<id>` of every image a container (running or stopped) uses:
    /// `image prune` never removes those, so they never count as reclaimable.
    fn used_images(&self) -> Option<&str> {
        self.used_images
            .get_or_init(|| {
                let containers = output(&["docker", "ps", "-a", "-q"])?;
                let ids: Vec<&str> = containers.split_whitespace().collect();
                if ids.is_empty() {
                    return Some(String::new());
                }
                let mut argv = vec!["docker", "inspect", "--format", "{{.Image}}"];
                argv.extend(&ids);
                output(&argv)
            })
            .as_deref()
    }

    pub fn estimate(&self, m: &Match) -> Option<Estimate> {
        match probe_for(m.action.id) {
            Probe::MoleLine => (m.bytes > 0.0).then(|| Estimate::bytes(m.bytes, "Mole")),
            Probe::DockerDf(kind, upper) => {
                let df = self.docker_df.get_or_init(|| {
                    output(&["docker", "system", "df", "--format", "{{json .}}"])
                        .map(|t| parse_docker_df(&t))
                });
                df.as_ref()?.get(kind).map(|&b| Estimate {
                    bytes: Some(b),
                    count: None,
                    upper_bound: upper,
                    source: "docker system df",
                })
            }
            Probe::DockerDangling => {
                let list = output(&[
                    "docker",
                    "images",
                    "-f",
                    "dangling=true",
                    "--format",
                    "{{.ID}}\t{{.Size}}",
                ])?;
                let (bytes, count) = unused_images(&list, self.used_images()?);
                Some(Estimate {
                    bytes: Some(bytes),
                    count: Some(count),
                    upper_bound: false,
                    source: "docker images (태그 없음, 미사용)",
                })
            }
            Probe::DockerOldImages => {
                let list = output(&[
                    "docker",
                    "images",
                    "--filter",
                    "until=720h",
                    "--format",
                    "{{.ID}}\t{{.Size}}",
                ])?;
                let (bytes, count) = unused_images(&list, self.used_images()?);
                // Image sizes include shared layers, so the sum is an upper bound.
                Some(Estimate {
                    bytes: Some(bytes),
                    count: Some(count),
                    upper_bound: true,
                    source: "docker images (30일+, 미사용)",
                })
            }
            Probe::BrewCleanup => output(&["brew", "cleanup", "-n"])
                .map(|t| Estimate::bytes(parse_brew_cleanup(&t), "brew cleanup -n")),
            Probe::BrewAutoremove => output(&["brew", "autoremove", "-n"]).map(|t| Estimate {
                bytes: None,
                count: Some(parse_brew_autoremove(&t)),
                upper_bound: false,
                source: "brew autoremove -n",
            }),
            Probe::Dir(p) => Some(Estimate::bytes(
                dir_size(actions::expand(p)) as f64,
                "캐시 폴더 크기",
            )),
            Probe::Unknown => None,
        }
    }
}

/// stdout of a read-only probe command; `None` if it can't run (e.g. Docker not started).
fn output(argv: &[&str]) -> Option<String> {
    let o = run_with_timeout(actions::command(argv)?, Duration::from_secs(30)).ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// `docker system df --format '{{json .}}'` → Type → reclaimable bytes.
/// Whether this process has macOS Full Disk Access: Some(false) means Mole's
/// scans will raise "access data from other apps" prompts. Reading TCC.db
/// never prompts; it just fails without the grant. None off macOS / unknown.
pub fn full_disk_access() -> Option<bool> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let home = std::env::var_os("HOME")?;
    let db = Path::new(&home).join("Library/Application Support/com.apple.TCC/TCC.db");
    match std::fs::File::open(db) {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some(false),
        Err(_) => None,
    }
}

/// True when the user's Trash is verifiably empty right now (macOS; a
/// leftover `.DS_Store` doesn't count). Unreadable or elsewhere: false.
pub fn trash_empty() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    std::fs::read_dir(Path::new(&home).join(".Trash"))
        .is_ok_and(|mut d| d.all(|e| e.is_ok_and(|e| e.file_name() == ".DS_Store")))
}

pub fn parse_docker_df(text: &str) -> HashMap<String, f64> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| {
            Some((
                v["Type"].as_str()?.to_string(),
                parse_size(v["Reclaimable"].as_str()?),
            ))
        })
        .collect()
}

/// One size per line (e.g. `docker images --format '{{.Size}}'`).
pub fn parse_sizes(text: &str) -> Estimate {
    let sizes: Vec<f64> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(parse_size)
        .collect();
    Estimate {
        bytes: Some(sizes.iter().sum()),
        count: Some(sizes.len() as u64),
        upper_bound: false,
        source: "docker images",
    }
}

/// `docker images --format '{{.ID}}\t{{.Size}}'` lines minus images used by
/// a container (`used`: `sha256:<full id>` per line), counting each image once
/// even when it has several tags. Returns (bytes, count).
pub fn unused_images(list: &str, used: &str) -> (f64, u64) {
    let used: Vec<&str> = used
        .lines()
        .map(|l| l.trim().trim_start_matches("sha256:"))
        .filter(|l| !l.is_empty())
        .collect();
    let mut seen = std::collections::HashSet::new();
    let (mut bytes, mut count) = (0.0, 0u64);
    for line in list.lines() {
        let mut it = line.split('\t');
        let (Some(id), Some(size)) = (it.next(), it.next()) else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || !seen.insert(id) || used.iter().any(|u| u.starts_with(id)) {
            continue;
        }
        bytes += parse_size(size);
        count += 1;
    }
    (bytes, count)
}

static BREW_FREE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"would free approximately ([\d.]+\s*[KMGT]?B)").unwrap());
static BREW_AUTOREMOVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Would autoremove (\d+)").unwrap());
static RECLAIMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:reclaimed space:|freed approximately)\s*([\d.]+\s*(?:TB|GB|MB|kB|KB|B))")
        .unwrap()
});

/// `brew cleanup -n`: nothing printed means nothing to clean.
pub fn parse_brew_cleanup(text: &str) -> f64 {
    BREW_FREE.captures(text).map_or(0.0, |c| parse_size(&c[1]))
}

pub fn parse_brew_autoremove(text: &str) -> u64 {
    BREW_AUTOREMOVE
        .captures(text)
        .and_then(|c| c[1].parse().ok())
        .unwrap_or(0)
}

/// What the tool itself says it freed. Docker frees space inside its VM disk,
/// which the host's free-space delta doesn't see, so prefer this when present.
pub fn parse_reclaimed(output: &str) -> Option<f64> {
    RECLAIMED.captures(output).map(|c| parse_size(&c[1]))
}

pub(crate) fn dir_size(p: impl AsRef<Path>) -> u64 {
    fn walk(p: &Path) -> u64 {
        let Ok(md) = std::fs::symlink_metadata(p) else {
            return 0;
        };
        if !md.is_dir() {
            return md.len();
        }
        std::fs::read_dir(p).map_or(0, |rd| {
            rd.filter_map(Result::ok).map(|e| walk(&e.path())).sum()
        })
    }
    walk(p.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_df() {
        let t = r#"{"Active":"28","Reclaimable":"5.377GB (23%)","Size":"23.24GB","TotalCount":"46","Type":"Images"}
{"Active":"0","Reclaimable":"4.652GB","Size":"4.652GB","TotalCount":"508","Type":"Build Cache"}
{"Active":"0","Reclaimable":"0B","Size":"0B","TotalCount":"0","Type":"Containers"}"#;
        let df = parse_docker_df(t);
        assert_eq!(df["Images"], 5.377e9);
        assert_eq!(df["Build Cache"], 4.652e9);
        assert!(Estimate::bytes(df["Containers"], "t").is_empty());
    }

    #[test]
    fn dangling_and_brew() {
        let e = parse_sizes("504MB\n12.5kB\n");
        assert_eq!(e.count, Some(2));
        assert!((e.bytes.unwrap() - 504.0125e6).abs() < 1.0);
        assert!(parse_sizes("").is_empty());
        assert_eq!(
            parse_brew_cleanup(
                "Would remove: x\n==> This operation would free approximately 201.3MB of disk space."
            ),
            201.3e6
        );
        assert_eq!(parse_brew_cleanup(""), 0.0);
        assert_eq!(
            parse_brew_autoremove("==> Would autoremove 1 unneeded formula:\npython-setuptools"),
            1
        );
        assert_eq!(parse_brew_autoremove(""), 0);
    }

    #[test]
    fn reclaimed_from_tool_output() {
        assert_eq!(
            parse_reclaimed("Deleted build cache objects:\nabc\n\nTotal reclaimed space: 4.652GB"),
            Some(4.652e9)
        );
        assert_eq!(
            parse_reclaimed("==> This operation has freed approximately 201.3MB of disk space."),
            Some(201.3e6)
        );
        assert_eq!(parse_reclaimed("Total reclaimed space: 0B"), Some(0.0));
        assert_eq!(parse_reclaimed("npm warn using --force"), None);
    }

    #[test]
    fn labels_and_emptiness() {
        assert_eq!(
            Estimate {
                bytes: Some(5.377e9),
                count: None,
                upper_bound: true,
                source: "t"
            }
            .label(),
            "최대 5.38GB"
        );
        assert!(
            Estimate {
                bytes: None,
                count: Some(0),
                upper_bound: false,
                source: "t"
            }
            .is_empty()
        );
        assert!(
            !Estimate {
                bytes: None,
                count: None,
                upper_bound: false,
                source: "t"
            }
            .is_empty(),
            "unknown stays offered"
        );
        assert!(
            !Estimate {
                bytes: None,
                count: Some(1),
                upper_bound: false,
                source: "t"
            }
            .is_empty()
        );
    }

    #[test]
    fn every_action_has_a_probe_policy() {
        for a in crate::actions::CATALOG {
            let _ = probe_for(a.id); // compile-time exhaustive via `_`; this documents intent
        }
        assert!(matches!(probe_for("lima-prune"), Probe::Dir(_)));
        assert!(matches!(
            probe_for("docker-dangling-images"),
            Probe::DockerDangling
        ));
    }

    #[test]
    fn missing_dir_is_empty() {
        assert_eq!(dir_size("/definitely/not/here"), 0);
    }

    #[test]
    fn old_images_exclude_used_and_duplicate_tags() {
        let old =
            "9f64a845786d\t1.3GB\ne6d99645dcd8\t818MB\n9f64a845786d\t1.3GB\nb9d08b0ef530\t484MB\n";
        let used = "sha256:e6d99645dcd8aaaabbbbcccc\nsha256:e6d99645dcd8aaaabbbbcccc\n";
        let (bytes, count) = unused_images(old, used);
        assert_eq!(count, 2, "e6d9… is used; 9f64… listed twice");
        assert!((bytes - 1.784e9).abs() < 1.0);
        let e = Estimate {
            bytes: Some(bytes),
            count: Some(count),
            upper_bound: true,
            source: "t",
        };
        assert_eq!(e.label(), "최대 1.78GB · 2개");
        assert_eq!(unused_images("", ""), (0.0, 0));
    }
}
