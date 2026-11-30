//! Per-item cleanup actions: a fixed, reviewed catalog of tool-native commands.
//!
//! The LLM never writes commands. An action is offered only when the latest
//! Mole digest mentions something it handles AND its tool is installed. Every
//! action runs as an argv (no shell), shows a preview first, and is logged.
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;

use crate::mole::Digest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// Regenerable caches; worst case is a slower next build/download.
    Safe,
    /// Removes things you might still want (unused images, packages, models).
    Caution,
}

#[derive(Debug, Serialize)]
pub struct Action {
    pub id: &'static str,
    pub title: &'static str,
    /// Lowercase keywords matched against Mole's section/entry/review text.
    pub detect: &'static [&'static str],
    /// Binary that must be on PATH.
    pub tool: &'static str,
    pub preview: &'static [&'static str],
    pub run: &'static [&'static str],
    pub risk: Risk,
    /// Needs a terminal (TUI / picker); CLI only, never from the tray.
    pub interactive: bool,
    pub note: &'static str,
    /// Restrict to one OS (`std::env::consts::OS`), or any.
    pub os: Option<&'static str>,
}

#[allow(clippy::too_many_arguments)] // a table-row constructor; fields are positional on purpose
const fn a(
    id: &'static str,
    title: &'static str,
    detect: &'static [&'static str],
    tool: &'static str,
    preview: &'static [&'static str],
    run: &'static [&'static str],
    risk: Risk,
    note: &'static str,
) -> Action {
    Action {
        id,
        title,
        detect,
        tool,
        preview,
        run,
        risk,
        interactive: false,
        note,
        os: None,
    }
}

pub static CATALOG: &[Action] = &[
    a(
        "docker-build-cache",
        "Docker 빌드 캐시 정리",
        &["docker"],
        "docker",
        &["docker", "system", "df"],
        &["docker", "builder", "prune", "-f"],
        Risk::Safe,
        "빌드 캐시만 지움. 다음 docker build가 느려질 수 있음",
    ),
    a(
        "docker-dangling-images",
        "Docker 태그 없는 이미지 정리",
        &["docker"],
        "docker",
        &["docker", "images", "--filter", "dangling=true"],
        &["docker", "image", "prune", "-f"],
        Risk::Safe,
        "<none> 태그 이미지만",
    ),
    a(
        "docker-stopped-containers",
        "Docker 중지된 컨테이너 삭제",
        &["docker"],
        "docker",
        &["docker", "ps", "-a", "--filter", "status=exited"],
        &["docker", "container", "prune", "-f"],
        Risk::Caution,
        "중지된 컨테이너와 그 안의 쓰기 레이어가 사라짐. 볼륨은 건드리지 않음",
    ),
    a(
        "docker-old-images",
        "Docker 30일 넘게 안 쓴 이미지 정리",
        &["docker"],
        "docker",
        &["docker", "system", "df", "-v"],
        &[
            "docker",
            "image",
            "prune",
            "-a",
            "-f",
            "--filter",
            "until=720h",
        ],
        Risk::Caution,
        "컨테이너가 쓰지 않는 30일 이상 된 이미지 전부. 필요하면 다시 pull. 볼륨은 대상 아님",
    ),
    a(
        "brew-cleanup",
        "Homebrew 옛 버전·캐시 정리",
        &["homebrew"],
        "brew",
        &["brew", "cleanup", "-n"],
        &["brew", "cleanup"],
        Risk::Safe,
        "설치된 최신 버전은 유지",
    ),
    a(
        "brew-autoremove",
        "Homebrew 안 쓰는 의존성 제거",
        &["homebrew unused"],
        "brew",
        &["brew", "autoremove", "-n"],
        &["brew", "autoremove"],
        Risk::Caution,
        "직접 설치하지 않은 의존성 패키지 제거",
    ),
    a(
        "npm-cache",
        "npm 캐시 비우기",
        &["npm cache"],
        "npm",
        &["npm", "config", "get", "cache"],
        &["npm", "cache", "clean", "--force"],
        Risk::Safe,
        "다음 install 때 다시 내려받음",
    ),
    a(
        "pnpm-store",
        "pnpm 스토어에서 안 쓰는 패키지 정리",
        &["pnpm"],
        "pnpm",
        &["pnpm", "store", "path"],
        &["pnpm", "store", "prune"],
        Risk::Safe,
        "어떤 프로젝트도 참조하지 않는 패키지만",
    ),
    a(
        "uv-cache",
        "uv 캐시에서 쓸모없는 항목 정리",
        &["uv cache"],
        "uv",
        &["uv", "cache", "dir"],
        &["uv", "cache", "prune"],
        Risk::Safe,
        "도달 불가능한 항목만 (전부 지우려면 uv cache clean)",
    ),
    a(
        "pip-cache",
        "pip 캐시 비우기",
        &["pip cache"],
        "pip3",
        &["pip3", "cache", "info"],
        &["pip3", "cache", "purge"],
        Risk::Safe,
        "",
    ),
    Action {
        os: Some("macos"),
        ..a(
            "xcode-unavailable-sims",
            "현재 Xcode가 지원 안 하는 시뮬레이터 삭제",
            &["simulator"],
            "xcrun",
            &["xcrun", "simctl", "list", "devices", "unavailable"],
            &["xcrun", "simctl", "delete", "unavailable"],
            Risk::Safe,
            "현재 SDK로 못 쓰는 기기만",
        )
    },
    a(
        "lima-prune",
        "Lima 다운로드 캐시 정리",
        &["lima"],
        "limactl",
        &["limactl", "list"],
        &["limactl", "prune"],
        Risk::Safe,
        "VM은 유지. 안 쓰는 VM 삭제는 limactl delete <이름>으로 직접",
    ),
    a(
        "nuget-packages",
        "NuGet 전역 패키지 캐시 비우기",
        &["nuget"],
        "dotnet",
        &["dotnet", "nuget", "locals", "all", "--list"],
        &["dotnet", "nuget", "locals", "global-packages", "--clear"],
        Risk::Caution,
        "다음 restore 때 전부 다시 내려받음",
    ),
    Action {
        interactive: true,
        ..a(
            "hf-cache",
            "Hugging Face 모델 골라서 삭제",
            &["hugging face"],
            "huggingface-cli",
            &["huggingface-cli", "scan-cache"],
            &["huggingface-cli", "delete-cache"],
            Risk::Caution,
            "터미널 UI에서 지울 리비전을 직접 선택",
        )
    },
    Action {
        interactive: true,
        ..a(
            "mole-purge",
            "프로젝트 빌드 산출물 골라서 삭제 (mo purge)",
            &["build artifacts", "project artifacts"],
            "mo",
            &["mo", "purge", "--dry-run"],
            &["mo", "purge"],
            Risk::Caution,
            "node_modules/dist/.venv 등을 목록에서 선택",
        )
    },
    Action {
        os: Some("macos"),
        ..a(
            "open-trash",
            "휴지통 열어서 직접 확인",
            &["trash"],
            "open",
            &[],
            &["open", "~/.Trash"],
            Risk::Safe,
            "Finder로 열기만 함. 비우기는 직접",
        )
    },
];

pub fn find(id: &str) -> Option<&'static Action> {
    CATALOG.iter().find(|a| a.id == id)
}

pub fn tool_available(tool: &str) -> bool {
    which::which(tool).is_ok()
}

#[derive(Debug, Clone, Serialize)]
pub struct Match {
    pub action: &'static Action,
    /// The Mole line that triggered it.
    pub evidence: String,
    pub bytes: f64,
    /// What the tool says this action would free (filled by [`crate::probe`]).
    pub estimate: Option<crate::probe::Estimate>,
}

/// Actions relevant to this digest whose tool passes `available`.
pub fn relevant(d: &Digest, available: impl Fn(&str) -> bool) -> Vec<Match> {
    let mut lines: Vec<(String, f64)> = d
        .review_only
        .iter()
        .map(|r| (r.what.clone(), r.bytes))
        .collect();
    for s in &d.sections {
        lines.extend(s.entries.iter().map(|e| (e.what.clone(), e.bytes)));
    }
    CATALOG
        .iter()
        .filter(|a| a.os.is_none_or(|os| os == std::env::consts::OS))
        .filter_map(|a| {
            let hit = lines
                .iter()
                .filter(|(text, _)| a.handles(text))
                .max_by(|x, y| x.1.total_cmp(&y.1))?;
            available(a.tool).then(|| Match {
                action: a,
                evidence: hit.0.clone(),
                bytes: hit.1,
                estimate: None,
            })
        })
        .collect()
}

impl Action {
    /// Whether this action handles the thing a Mole line is about.
    pub fn handles(&self, mole_line: &str) -> bool {
        let t = mole_line.to_lowercase();
        self.detect.iter().any(|k| t.contains(k))
    }
}

/// Something a person can open to deal with a review-only item by hand.
/// Derived from Mole's line and a fixed table, never from LLM text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opener {
    /// The app that owns the data (its files shouldn't be touched directly).
    App(&'static str),
    /// The directory Mole reported, in the file manager.
    Dir(PathBuf),
}

/// Review-only name prefix -> owning app (macOS).
const OWNING_APPS: &[(&str, &str)] = &[("mail data", "Mail")];

/// The home-relative directory at the end of a review-only line
/// (`Lima data · 15.97GB · ~/.lima` → `.lima`).
pub fn review_dir(what: &str) -> Option<&str> {
    let rest = what.rsplit('·').next()?.trim().strip_prefix("~/")?;
    let plain = !rest.is_empty() && !rest.split('/').any(|c| c == ".." || c.is_empty());
    plain.then_some(rest)
}

pub fn opener(what: &str) -> Option<Opener> {
    let lower = what.to_lowercase();
    if cfg!(target_os = "macos")
        && let Some((_, app)) = OWNING_APPS.iter().find(|(k, _)| lower.starts_with(k))
    {
        return Some(Opener::App(app));
    }
    let dir = dirs::home_dir()?.join(review_dir(what)?);
    dir.is_dir().then_some(Opener::Dir(dir))
}

impl Opener {
    pub fn label(&self) -> String {
        match self {
            Opener::App(app) => format!("{app} 앱 열기"),
            Opener::Dir(_) if cfg!(target_os = "macos") => "Finder에서 보기".into(),
            Opener::Dir(_) => "폴더 열기".into(),
        }
    }

    /// Opens a window; changes nothing on disk.
    pub fn command(&self) -> Command {
        let prog = if cfg!(target_os = "macos") {
            "open"
        } else if cfg!(windows) {
            "explorer"
        } else {
            "xdg-open"
        };
        let mut c = Command::new(prog);
        match self {
            Opener::App(app) => c.args(["-a", app]),
            Opener::Dir(dir) => c.arg(dir),
        };
        c
    }
}

pub fn expand(arg: &str) -> String {
    match arg.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()
            .unwrap_or_default()
            .join(rest)
            .to_string_lossy()
            .into_owned(),
        None => arg.to_string(),
    }
}

/// Build the process for an argv, resolving the tool via PATH (handles .cmd on Windows).
pub fn command(argv: &[&str]) -> Option<Command> {
    let (prog, args) = argv.split_first()?;
    let bin: PathBuf = which::which(prog).ok()?;
    let mut c = Command::new(bin);
    c.args(args.iter().map(|a| expand(a)));
    Some(c)
}

/// How to show an argv to a human (copy-pasteable in POSIX shells and PowerShell).
pub fn display(argv: &[&str]) -> String {
    argv.iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{a}\"")
            } else {
                (*a).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mole::parse_dry_run;

    #[test]
    fn catalog_is_well_formed() {
        let mut ids: Vec<_> = CATALOG.iter().map(|a| a.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), CATALOG.len(), "unique ids");
        for a in CATALOG {
            assert_eq!(a.run[0], a.tool, "{}: run uses its tool", a.id);
            assert!(
                a.preview.is_empty() || a.preview[0] == a.tool,
                "{}: preview uses its tool",
                a.id
            );
            assert!(
                a.detect.iter().all(|k| *k == k.to_lowercase()),
                "{}: lowercase keywords",
                a.id
            );
            assert!(
                !a.run.iter().any(|x| *x == "rm" || x.contains("volume")),
                "{}: no rm / volumes",
                a.id
            );
        }
    }

    #[test]
    fn matches_fixture_and_respects_availability() {
        let d = parse_dry_run(include_str!("../tests/fixtures/dry_run_macos.txt")).unwrap();
        let ids = |v: Vec<Match>| v.into_iter().map(|m| m.action.id).collect::<Vec<_>>();
        let all = ids(relevant(&d, |_| true));
        for want in ["docker-build-cache", "npm-cache", "hf-cache"] {
            assert!(all.contains(&want), "{want} in {all:?}");
        }
        assert!(!all.contains(&"lima-prune"), "lima not in fixture");
        assert!(
            !ids(relevant(&d, |t| t != "docker"))
                .iter()
                .any(|i| i.starts_with("docker"))
        );
    }

    #[test]
    fn openers_come_from_moles_line() {
        assert_eq!(
            review_dir("Hugging Face cache · 42.48GB · ~/.cache/huggingface"),
            Some(".cache/huggingface")
        );
        assert_eq!(review_dir("Docker storage · Images 12.56GB"), None);
        assert_eq!(review_dir("x · ~/../etc"), None, "stays inside home");
        assert_eq!(review_dir("x · ~/"), None);
        assert_eq!(opener("Nope · 1GB · ~/no/such/dir/here"), None);
        if cfg!(target_os = "macos") {
            // The app, not its files: Mail's store shouldn't be edited by hand.
            let mail = opener("Mail data · 19.79GB · ~/Library/Mail").unwrap();
            assert_eq!(mail, Opener::App("Mail"));
            assert_eq!(mail.label(), "Mail 앱 열기");
        }
        let hf = find("hf-cache").unwrap();
        assert!(hf.handles("Hugging Face cache · 3.92GB") && !hf.handles("Lima data"));
    }

    #[test]
    fn displays_and_expands() {
        assert_eq!(
            display(&["docker", "image", "prune", "-f"]),
            "docker image prune -f"
        );
        // Compare as paths: the separator is `\` on Windows.
        let p = expand("~/.Trash");
        assert!(std::path::Path::new(&p).ends_with(".Trash") && !p.starts_with('~'));
        assert_eq!(expand("plain"), "plain");
    }
}
