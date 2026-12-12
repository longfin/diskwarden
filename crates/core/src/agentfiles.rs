//! Find leftover files that coding agents produced, using their session
//! transcripts as provenance. Scanning is read-only. The one thing that moves
//! files is [`trash_group`]: on request, for one group, after a fresh scan,
//! into the system Trash.
//!
//! Claude Code keeps one JSONL transcript per session under
//! `~/.claude/projects/`. Each line carries the session `cwd` and a
//! `timestamp`, and a successful `Write` of a new file leaves a
//! `toolUseResult` of type `create` with the absolute `filePath`.
//!
//! Transcripts alone miss everything created through the shell, so they are
//! used as evidence rather than as the file list:
//! - candidates are files git does not track (untracked, or inside ignored
//!   directories that are not dependency/build output), plus agent-written
//!   files outside any repository;
//! - a candidate is kept when a transcript recorded its creation
//!   ([`Evidence::Written`]) or when it was last modified while a session was
//!   active in that repository ([`Evidence::DuringSession`], an inference).
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::config::AgentFilesConfig;
use crate::util::{now, run_with_timeout};

/// Lines further apart than this belong to separate bursts of activity.
const GAP_S: i64 = 30 * 60;
/// Tolerance around a burst when matching file modification times.
const SLACK_S: i64 = 120;
/// Give up walking ignored directories of one repository after this many files.
const MAX_WALK: usize = 100_000;
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// `git <these> <file>` succeeds only for a tracked file. Literal pathspecs:
/// `[id].tsx` must not match a tracked `i.tsx` as a glob.
const TRACKED: [&str; 4] = ["--literal-pathspecs", "ls-files", "--error-unmatch", "--"];
/// Dependency and build output: regenerable, and Mole's territory, not ours.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    ".nuxt",
    "__pycache__",
    ".gradle",
    "Pods",
    "DerivedData",
    ".tox",
    ".cache",
    ".turbo",
    "vendor",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".terraform",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// A transcript recorded the agent creating this exact file.
    Written,
    /// Not tracked by git and last modified while a session was active here.
    DuringSession,
}

/// What the transcripts say, before looking at the filesystem.
#[derive(Debug, Default)]
pub struct Index {
    pub transcripts: usize,
    pub transcript_bytes: u64,
    /// Files a `Write` call created.
    pub written: HashSet<PathBuf>,
    /// Session working directory -> bursts of activity (epoch seconds).
    pub activity: HashMap<PathBuf, Vec<(i64, i64)>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    /// Repository root, or `None` for files outside any repository.
    pub project: Option<String>,
    /// Deepest directory containing every file of the group (or the file itself).
    pub path: String,
    pub files: usize,
    pub bytes: u64,
    pub written: usize,
    pub during_session: usize,
    /// Days since the most recently modified file in the group was touched.
    pub idle_days: f64,
    /// The files themselves. Only in a fresh scan: never stored in a proposal,
    /// so nothing can be trashed from a stale list.
    #[serde(skip)]
    pub candidates: Vec<PathBuf>,
}

/// What [`trash_group`] moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trashed {
    pub bytes: u64,
    pub files: usize,
    /// The group's directory went as one item (it held nothing else).
    pub whole_dir: bool,
    /// Why it stopped early; `files` and `bytes` then cover what did move.
    pub failed: Option<String>,
}

/// True only on git's positive answer that it does not track `file`: status
/// reports it as untracked (`??`) or ignored (`!!`). Silence is not an answer
/// (a tracked file prints nothing, and so does one whose directory was
/// renamed in case only), and neither is a failure.
fn surely_untracked(file: &Path) -> bool {
    let args = [
        "--literal-pathspecs",
        "status",
        "--porcelain",
        "-z",
        "--ignored",
        "--",
    ];
    git(file, &args).is_some_and(|o| o.starts_with(b"?? ") || o.starts_with(b"!! "))
}

/// True when every entry under `dir` is one of `files`, a plain directory,
/// or a `.DS_Store` git does not track (Finder's bookkeeping, recreated on
/// demand, and left behind by the "show in Finder" button next door).
fn holds_only(dir: &Path, files: &HashSet<&Path>) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.into_iter().all(|e| {
        let Ok(e) = e else { return false };
        let path = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => holds_only(&path, files),
            Ok(t) if t.is_file() => {
                files.contains(path.as_path())
                    || (e.file_name() == ".DS_Store" && surely_untracked(&path))
            }
            _ => false, // symlinks and anything unreadable
        }
    })
}

/// Move one group of `report` to the Trash through `trash`, which receives
/// either the group's directory (when it holds nothing but candidates) or the
/// candidate files. Refuses a group that is no longer in the scan, that was
/// touched within `min_idle_days`, or that now holds more files than the
/// `shown_files` the person was looking at.
pub fn trash_from(
    report: &Report,
    path: &str,
    min_idle_days: f64,
    shown_files: usize,
    trash: &mut dyn FnMut(&[PathBuf]) -> Result<()>,
) -> Result<Trashed> {
    let g = report
        .groups
        .iter()
        .find(|g| g.path == path)
        .context("지금 스캔에서는 후보가 아니에요. 다시 스캔해 보세요")?;
    if g.idle_days < min_idle_days {
        bail!(
            "그 사이에 수정된 파일이 있어요 ({}일 전). 다시 스캔해 보세요",
            g.idle_days
        );
    }
    if g.files > shown_files {
        bail!(
            "후보가 {shown_files}개에서 {}개로 늘었어요. 다시 스캔해서 확인해 주세요",
            g.files
        );
    }
    // Still regular files (not swapped for links since the scan a moment ago).
    let files: Vec<(PathBuf, u64)> = g
        .candidates
        .iter()
        .filter_map(|p| Some((p.clone(), stat(p)?.0)))
        .collect();
    if files.is_empty() {
        bail!("옮길 파일이 없어요");
    }
    let dir = Path::new(&g.path);
    let set: HashSet<&Path> = files.iter().map(|(p, _)| p.as_path()).collect();
    // Only inside a repository: a loose group's directory can be a place like
    // ~/Desktop that merely happens to hold nothing else right now.
    let whole_dir = g.project.as_deref().is_some_and(|p| p != g.path)
        && std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && holds_only(dir, &set);
    let mut done = Trashed {
        bytes: 0,
        files: 0,
        whole_dir,
        failed: None,
    };
    if whole_dir {
        trash(&[dir.to_path_buf()])?;
        done.files = files.len();
        done.bytes = files.iter().map(|(_, b)| b).sum();
        return Ok(done);
    }
    // One request per batch keeps the command line bounded.
    for batch in files.chunks(200) {
        let paths: Vec<PathBuf> = batch.iter().map(|(p, _)| p.clone()).collect();
        let result = trash(&paths);
        // Count what actually left, whatever the call reported: a failed
        // batch may still have moved some of its files.
        for (_, bytes) in batch.iter().filter(|(p, _)| stat(p).is_none()) {
            done.files += 1;
            done.bytes += bytes;
        }
        if let Err(e) = result {
            if done.files == 0 {
                return Err(e);
            }
            done.failed = Some(format!("{e:#}"));
            break;
        }
    }
    Ok(done)
}

/// The system Trash. On macOS Finder does it, which keeps "Put Back"; when
/// Finder can't be asked (automation not allowed), the file manager API does
/// it instead, without that menu item on some systems.
fn system_trash(paths: &[PathBuf]) -> Result<()> {
    let Err(first) = trash::delete_all(paths) else {
        return Ok(());
    };
    let why = first.to_string();
    #[cfg(target_os = "macos")]
    let why = {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        // Finder may have moved part of the batch before failing.
        let left: Vec<&PathBuf> = paths
            .iter()
            .filter(|p| p.symlink_metadata().is_ok())
            .collect();
        let mut ctx = trash::TrashContext::default();
        ctx.set_delete_method(DeleteMethod::NsFileManager);
        match ctx.delete_all(left) {
            Ok(()) => return Ok(()),
            Err(e) => format!("{e} (Finder: {why})"),
        }
    };
    bail!("휴지통으로 옮기지 못했어요: {why}")
}

/// Re-scan, then move the group at `path` to the system Trash (recoverable;
/// frees space only once the Trash is emptied).
pub fn trash_group(path: &str, min_idle_days: f64, shown_files: usize) -> Result<Trashed> {
    let report = scan_local()?;
    trash_from(&report, path, min_idle_days, shown_files, &mut system_trash)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub transcripts: usize,
    pub transcript_bytes: u64,
    pub projects: usize,
    pub files: usize,
    pub bytes: u64,
    /// Largest first.
    pub groups: Vec<Group>,
    /// Repositories that could not be listed.
    pub notes: Vec<String>,
}

impl Group {
    /// `<repository> → <relative path>`, or the bare path outside a repository.
    pub fn label(&self) -> String {
        match &self.project {
            Some(p) => {
                let rel = self.path.strip_prefix(p.as_str()).unwrap_or(&self.path);
                let rel = rel.trim_start_matches(['/', '\\']);
                format!("{p} → {}", if rel.is_empty() { "." } else { rel })
            }
            None => format!("{} (저장소 밖)", self.path),
        }
    }
}

/// The part of a [`Report`] worth a human's attention.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Leftovers {
    /// Totals over every group that passed the filter, shown or not.
    pub bytes: u64,
    pub files: usize,
    /// Largest first, at most `max_groups`.
    pub groups: Vec<Group>,
    /// Groups that passed the filter but were cut by `max_groups`.
    pub more: usize,
    pub min_idle_days: f64,
    /// Why the list may be incomplete (a repository that could not be listed,
    /// a walk that ran out of budget).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl Report {
    pub fn review(self, min_mb: f64, min_idle_days: f64, max_groups: usize) -> Leftovers {
        let mut groups = self.groups;
        groups.retain(|g| g.bytes as f64 >= min_mb * 1e6 && g.idle_days >= min_idle_days);
        let more = groups.len().saturating_sub(max_groups);
        // `more` and the totals describe everything that passed the filter.
        let (bytes, files) = groups
            .iter()
            .fold((0, 0), |(b, f), g| (b + g.bytes, f + g.files));
        groups.truncate(max_groups);
        Leftovers {
            bytes,
            files,
            groups,
            more,
            min_idle_days,
            notes: self.notes,
        }
    }
}

/// Index the local transcripts and scan, excluding the agent's own config
/// directory (memory, skills, settings).
pub fn scan_local() -> Result<Report> {
    let root = transcripts_root();
    let exclude: Vec<PathBuf> = root.parent().map(Path::to_path_buf).into_iter().collect();
    scan(&index(&root), &exclude)
}

/// What a proposal lists for review.
pub fn review(cfg: &AgentFilesConfig) -> Result<Leftovers> {
    Ok(scan_local()?.review(cfg.min_mb, cfg.min_idle_days, cfg.max_groups))
}

/// `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`.
pub fn transcripts_root() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
        .unwrap_or_else(|| PathBuf::from(".claude"))
        .join("projects")
}

#[derive(Deserialize)]
struct Line {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default, rename = "toolUseResult")]
    result: Option<ToolResult>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ToolResult {
    Obj(ResultObj),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct ResultObj {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default, rename = "filePath")]
    file_path: Option<String>,
}

fn jsonl_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() && depth > 0 {
            jsonl_files(&p, depth - 1, out);
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

/// Read every transcript under `root` (sessions and their subagents).
pub fn index(root: &Path) -> Index {
    let mut files = vec![];
    jsonl_files(root, 4, &mut files);
    let mut idx = Index::default();
    for f in files {
        let Ok(text) = std::fs::read(&f) else {
            continue;
        };
        idx.transcripts += 1;
        idx.transcript_bytes += text.len() as u64;
        // The open burst: (cwd, start, end).
        let mut open: Option<(String, i64, i64)> = None;
        for raw in text.split(|b| *b == b'\n') {
            let Ok(line) = serde_json::from_slice::<Line>(raw) else {
                continue;
            };
            if let Some(ToolResult::Obj(r)) = line.result
                && r.kind.as_deref() == Some("create")
                && let Some(p) = r.file_path.map(PathBuf::from)
                && p.is_absolute()
            {
                idx.written.insert(p);
            }
            let (Some(cwd), Some(t)) = (
                line.cwd,
                line.timestamp
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.timestamp()),
            ) else {
                continue;
            };
            match &mut open {
                Some((c, _, end)) if *c == cwd && t - *end <= GAP_S => *end = (*end).max(t),
                _ => {
                    if let Some((c, a, b)) = open.replace((cwd, t, t)) {
                        idx.activity.entry(c.into()).or_default().push((a, b));
                    }
                }
            }
        }
        if let Some((c, a, b)) = open {
            idx.activity.entry(c.into()).or_default().push((a, b));
        }
    }
    idx
}

/// `git -C <dir> <args>`; when `dir` is a file, it runs in the file's
/// directory with the file as the last argument.
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Option<Vec<u8>> {
    let mut c = Command::new("git");
    if dir.is_file() {
        c.arg("-C").arg(dir.parent()?).args(args).arg(dir);
    } else {
        c.arg("-C").arg(dir).args(args);
    }
    // Bounded: a listing stuck on a dead mount or a hook must not stall the scan.
    let o = run_with_timeout(c, GIT_TIMEOUT).ok()?;
    o.status.success().then_some(o.stdout)
}

/// Root of the work tree containing `dir`: the nearest ancestor with a `.git`
/// entry (a directory, or a file for worktrees and submodules).
fn toplevel(dir: &Path, cache: &mut HashMap<PathBuf, Option<PathBuf>>) -> Option<PathBuf> {
    if let Some(t) = cache.get(dir) {
        return t.clone();
    }
    let t = if dir.join(".git").exists() {
        Some(dir.to_path_buf())
    } else {
        dir.parent().and_then(|p| toplevel(p, cache))
    };
    cache.insert(dir.to_path_buf(), t.clone());
    t
}

fn skipped(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
}

/// Join a git-style (`/`-separated) relative path onto `root`.
fn join_rel(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .filter(|c| !c.is_empty())
        .fold(root.to_path_buf(), |p, c| p.join(c))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>, budget: &mut usize) {
    // A nested repository or worktree is its own project: its files are
    // judged against its own index, never as this repository's leftovers.
    if dir.join(".git").exists() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if *budget == 0 {
            return;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if !skipped(&e.file_name().to_string_lossy()) {
                walk(&e.path(), out, budget);
            }
        } else if ft.is_file() {
            *budget -= 1;
            out.push(e.path());
        }
    }
}

/// Files under `top` that git does not track, minus dependency/build output,
/// and whether the walk of ignored directories ran out of budget.
fn untracked(top: &Path) -> Option<(Vec<PathBuf>, bool)> {
    let list = |args: &[&str]| -> Option<Vec<String>> {
        let o = git(top, args)?;
        Some(
            String::from_utf8_lossy(&o)
                .split('\0')
                .filter(|s| !s.is_empty() && !s.split('/').any(skipped))
                .map(str::to_string)
                .collect(),
        )
    };
    let mut out = vec![];
    let mut budget = MAX_WALK;
    // Untracked and not ignored. A trailing `/` is a nested repository: skip.
    for rel in list(&["ls-files", "-z", "--others", "--exclude-standard"])? {
        if !rel.ends_with('/') {
            out.push(join_rel(top, &rel));
        }
    }
    // Ignored: whole directories come back collapsed (`outs/`).
    let mut walked: Option<PathBuf> = None;
    for rel in list(&[
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
    ])? {
        let p = join_rel(top, &rel);
        // An untracked directory whose files are all ignored by pattern
        // (`*.log`) comes back collapsed, then again level by level and file
        // by file. The walk of the first entry already covered those.
        if walked.as_ref().is_some_and(|w| p.starts_with(w)) {
            continue;
        }
        if rel.ends_with('/') {
            walk(&p, &mut out, &mut budget);
            walked = Some(p);
        } else {
            out.push(p);
        }
    }
    out.sort();
    out.dedup();
    Some((out, budget == 0))
}

fn merge(mut v: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    v.sort_unstable();
    let mut out: Vec<(i64, i64)> = vec![];
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 + 2 * SLACK_S => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn active_at(bursts: &[(i64, i64)], t: i64) -> bool {
    let i = bursts.partition_point(|(a, _)| *a - SLACK_S <= t);
    i > 0 && t <= bursts[i - 1].1 + SLACK_S
}

struct Found {
    path: PathBuf,
    bytes: u64,
    mtime: i64,
    evidence: Evidence,
}

/// Size and mtime of a regular file (symlinks are not followed).
fn stat(p: &Path) -> Option<(u64, i64)> {
    let m = std::fs::symlink_metadata(p).ok()?;
    if !m.is_file() {
        return None;
    }
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((m.len(), t.as_secs() as i64))
}

fn hidden(rel: &Path) -> bool {
    rel.components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

/// Split by first path component under `base`; each group is named after the
/// deepest directory shared by its files.
fn groups(project: Option<&Path>, base: &Path, found: Vec<Found>, now_s: i64) -> Vec<Group> {
    let mut by_head: HashMap<PathBuf, Vec<Found>> = HashMap::new();
    for f in found {
        let rel = f.path.strip_prefix(base).unwrap_or(&f.path);
        let head = rel.components().next().map(|c| base.join(c));
        by_head.entry(head.unwrap_or_default()).or_default().push(f);
    }
    by_head
        .into_values()
        .map(|fs| {
            let mut common = fs[0].path.clone();
            for f in &fs[1..] {
                while !f.path.starts_with(&common) {
                    common.pop();
                }
            }
            let newest = fs.iter().map(|f| f.mtime).max().unwrap_or(now_s);
            Group {
                project: project.map(|p| p.display().to_string()),
                path: common.display().to_string(),
                files: fs.len(),
                bytes: fs.iter().map(|f| f.bytes).sum(),
                written: fs
                    .iter()
                    .filter(|f| f.evidence == Evidence::Written)
                    .count(),
                during_session: fs
                    .iter()
                    .filter(|f| f.evidence == Evidence::DuringSession)
                    .count(),
                idle_days: ((now_s - newest).max(0) as f64 / 8640.0).round() / 10.0,
                candidates: fs.into_iter().map(|f| f.path).collect(),
            }
        })
        .collect()
}

/// Match the index against the filesystem. Paths under `exclude` (the agent's
/// own config directory: memory, skills, settings) are never reported.
pub fn scan(idx: &Index, exclude: &[PathBuf]) -> Result<Report> {
    which::which("git").context("git is required to tell tracked files from leftovers")?;
    let exclude: Vec<PathBuf> = exclude
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    let excluded = |p: &Path| exclude.iter().any(|x| p.starts_with(x));
    let home = dirs::home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let mut cache = HashMap::new();

    // Repository root -> bursts of every session that ran inside it.
    let mut repos: HashMap<PathBuf, Vec<(i64, i64)>> = HashMap::new();
    for (cwd, bursts) in &idx.activity {
        let Ok(cwd) = std::fs::canonicalize(cwd) else {
            continue; // the project is gone
        };
        if let Some(top) = toplevel(&cwd, &mut cache) {
            repos.entry(top).or_default().extend(bursts);
        }
    }
    let mut written = HashSet::new();
    let mut loose = vec![];
    for w in &idx.written {
        let Ok(p) = std::fs::canonicalize(w) else {
            continue; // already cleaned up
        };
        if excluded(&p) {
            continue;
        }
        // A dotfiles repository at $HOME is never listed (see below), so a
        // file whose only repository is that one counts as outside any.
        let mut top = p.parent().and_then(|d| toplevel(d, &mut cache));
        if top.is_some() && top.as_deref() == home.as_deref() {
            if git(&p, &TRACKED).is_some() {
                continue; // a dotfile the person has since committed
            }
            top = None;
        }
        match top {
            Some(top) => {
                repos.entry(top).or_default();
                written.insert(p);
            }
            None => {
                if let Some((bytes, mtime)) = stat(&p) {
                    loose.push(Found {
                        path: p,
                        bytes,
                        mtime,
                        evidence: Evidence::Written,
                    });
                }
            }
        }
    }

    let now_s = now().timestamp();
    let mut report = Report {
        transcripts: idx.transcripts,
        transcript_bytes: idx.transcript_bytes,
        ..Default::default()
    };
    for (top, bursts) in repos {
        // A dotfiles repository rooted at $HOME would list the whole home directory.
        if excluded(&top) || home.as_deref() == Some(top.as_path()) {
            continue;
        }
        let Some((files, truncated)) = untracked(&top) else {
            report
                .notes
                .push(format!("could not list {}", top.display()));
            continue;
        };
        if truncated {
            report.notes.push(format!(
                "{}: stopped after {MAX_WALK} files in ignored directories, totals are a lower bound",
                top.display()
            ));
        }
        let bursts = merge(bursts);
        let found: Vec<Found> = files
            .into_iter()
            .filter(|p| !excluded(p))
            .filter_map(|p| {
                let (bytes, mtime) = stat(&p)?;
                let evidence = if written.contains(&p) {
                    Evidence::Written
                } else if active_at(&bursts, mtime) && !hidden(p.strip_prefix(&top).unwrap_or(&p)) {
                    // Hidden files (.env, editor state) are too easy to
                    // misjudge from a modification time alone.
                    Evidence::DuringSession
                } else {
                    return None;
                };
                Some(Found {
                    path: p,
                    bytes,
                    mtime,
                    evidence,
                })
            })
            .collect();
        if !found.is_empty() {
            report.projects += 1;
            report.groups.extend(groups(Some(&top), &top, found, now_s));
        }
    }
    // Outside any repository: group by containing directory.
    let mut by_dir: HashMap<PathBuf, Vec<Found>> = HashMap::new();
    for f in loose {
        let dir = f.path.parent().unwrap_or(&f.path).to_path_buf();
        by_dir.entry(dir).or_default().push(f);
    }
    for (dir, fs) in by_dir {
        let parent = dir.parent().unwrap_or(&dir).to_path_buf();
        report.groups.extend(groups(None, &parent, fs, now_s));
    }
    report.files = report.groups.iter().map(|g| g.files).sum();
    report.bytes = report.groups.iter().map(|g| g.bytes).sum();
    report
        .groups
        .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    report.notes.sort();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(dir: &Path, args: &[&str]) {
        assert!(git(dir, args).is_some(), "git {args:?} failed");
    }

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn rfc(t: i64) -> String {
        chrono::DateTime::from_timestamp(t, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[test]
    fn bursts_split_on_gaps_and_match_with_slack() {
        let b = merge(vec![(5000, 6000), (1000, 2000), (2100, 2500)]);
        assert_eq!(b, vec![(1000, 2500), (5000, 6000)]);
        assert!(active_at(&b, 1000 - SLACK_S) && active_at(&b, 2500 + SLACK_S));
        assert!(!active_at(&b, 3500) && !active_at(&b, 0) && !active_at(&b, 9000));
    }

    #[test]
    fn review_filters_small_and_fresh_groups() {
        let g = |path: &str, bytes: u64, idle_days: f64| Group {
            project: Some("/r".into()),
            path: path.into(),
            files: 1,
            bytes,
            written: 0,
            during_session: 1,
            idle_days,
            candidates: vec![],
        };
        let r = Report {
            groups: vec![
                g("/r/a", 900_000_000, 30.0),
                g("/r/fresh", 800_000_000, 1.0),
                g("/r/b", 70_000_000, 20.0),
                g("/r/c", 60_000_000, 15.0),
                g("/r/small", 1_000_000, 90.0),
            ],
            ..Default::default()
        };
        let l = r.review(50.0, 14.0, 2);
        let paths: Vec<_> = l.groups.iter().map(|g| g.label()).collect();
        assert_eq!(paths, ["/r → a", "/r → b"]);
        assert_eq!((l.bytes, l.files, l.more), (1_030_000_000, 3, 1));
    }

    /// Puts a temp directory in the real Trash: run by hand with `--ignored`.
    #[test]
    #[ignore]
    fn real_trash_takes_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("diskwarden-trash-test");
        write(&dir.join("a.bin"), "x");
        trash::delete_all([&dir]).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn index_reads_creates_and_activity() {
        let root = tempfile::tempdir().unwrap();
        // Absolute on every platform (`/w/a/x` is not absolute on Windows).
        let created = root.path().join("outs").join("x.txt");
        let lines = [
            json!({"cwd": "/w/a", "timestamp": rfc(1000), "type": "user", "message": {"content": "hi"}}),
            json!({"cwd": "/w/a", "timestamp": rfc(1100),
                   "toolUseResult": {"type": "create", "filePath": created, "content": "…"}}),
            json!({"cwd": "/w/a", "timestamp": rfc(1150),
                   "toolUseResult": {"type": "create", "filePath": "relative/y.txt"}}),
            json!({"cwd": "/w/a", "timestamp": rfc(1200),
                   "toolUseResult": {"type": "update", "filePath": "/w/a/src/lib.rs"}}),
            json!({"cwd": "/w/a", "timestamp": rfc(1300), "toolUseResult": "plain text result"}),
            json!({"cwd": "/w/a", "timestamp": rfc(1300 + GAP_S + 1)}),
            json!({"cwd": "/w/b", "timestamp": rfc(1300 + GAP_S + 2)}),
        ];
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        write(
            &root.path().join("-w-a/s1/subagents/agent-1.jsonl"),
            &format!("{body}not json\n"),
        );
        let idx = index(root.path());
        assert_eq!(idx.transcripts, 1);
        assert_eq!(idx.written, HashSet::from([created]));
        let t = 1300 + GAP_S;
        assert_eq!(
            idx.activity[Path::new("/w/a")],
            vec![(1000, 1300), (t + 1, t + 1)]
        );
        assert_eq!(idx.activity[Path::new("/w/b")], vec![(t + 2, t + 2)]);
    }

    #[test]
    fn scan_reports_only_untracked_agent_era_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let cfg = tmp.path().join("claude");
        write(
            &repo.join(".gitignore"),
            "outs/\nnode_modules/\n.env\nclones/\n*.log\n",
        );
        write(&repo.join("src/main.rs"), "fn main() {}");
        run(&repo, &["init", "-q"]);
        run(&repo, &["add", "."]);
        write(&repo.join("outs/run1/a.bin"), "aaaa"); // ignored dir, during session
        write(&repo.join("outs/run2/b.bin"), "bb"); // same
        write(&repo.join("node_modules/x/index.js"), "x"); // dependency: skipped
        write(&repo.join("notes.md"), "n"); // untracked, written by the agent
        // Ignored by pattern: git lists `logs/` and each file; count them once.
        write(&repo.join("logs/a.log"), "l1");
        write(&repo.join("logs/deep/b.log"), "l2");
        write(&repo.join(".env"), "SECRET=1"); // hidden: no mtime inference
        // A nested checkout inside an ignored directory: its tracked files
        // belong to it, whether touched during a session or written by the agent.
        let nested = repo.join("clones/other");
        write(&nested.join("tracked.rs"), "tracked");
        write(&nested.join("also.rs"), "tracked too");
        run(&nested, &["init", "-q"]);
        run(&nested, &["add", "."]);
        write(&cfg.join("projects/p/memory/m.md"), "m"); // agent config: excluded
        let loose = tmp.path().join("scratch/tmp.txt"); // outside any repository
        write(&loose, "loose");

        let now_s = now().timestamp();
        let active = Index {
            written: HashSet::from([
                repo.join("notes.md"),
                repo.join("src/main.rs"), // tracked: never a candidate
                nested.join("tracked.rs"),
                cfg.join("projects/p/memory/m.md"),
                loose.clone(),
                tmp.path().join("gone.txt"),
            ]),
            activity: HashMap::from([(repo.join("src"), vec![(now_s - 60, now_s)])]),
            ..Default::default()
        };
        let r = scan(&active, std::slice::from_ref(&cfg)).unwrap();
        let top = std::fs::canonicalize(&repo).unwrap();
        let name = |g: &Group| {
            Path::new(&g.path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let got: Vec<_> = r
            .groups
            .iter()
            .map(|g| (name(g), g.files, g.bytes, g.written, g.during_session))
            .collect();
        assert_eq!(
            got,
            vec![
                ("outs".to_string(), 2, 6, 0, 2),
                ("tmp.txt".to_string(), 1, 5, 1, 0),
                ("logs".to_string(), 2, 4, 0, 2),
                ("notes.md".to_string(), 1, 1, 1, 0),
            ]
        );
        assert_eq!(r.groups[0].project.as_deref(), Some(top.to_str().unwrap()));
        assert_eq!(r.groups[1].project, None);
        assert_eq!((r.projects, r.files, r.bytes), (1, 6, 16));

        // Trash: `outs/` holds only candidates, so it goes as one directory;
        // `logs` likewise; a single file goes as itself. Nothing is touched
        // when the group was modified too recently or is not in the scan.
        let mut moved: Vec<Vec<PathBuf>> = vec![];
        let mut fake = |p: &[PathBuf]| {
            moved.push(p.to_vec());
            Ok(())
        };
        let outs = r.groups[0].path.clone();
        assert!(
            trash_from(&r, &outs, 1.0, 9, &mut fake).is_err(),
            "too fresh"
        );
        assert!(trash_from(&r, "/no/such/group", 0.0, 9, &mut fake).is_err());
        assert!(trash_from(&r, &outs, 0.0, 1, &mut fake).is_err(), "grew");
        write(&top.join("outs").join(".DS_Store"), "finder"); // doesn't count
        let t = trash_from(&r, &outs, 0.0, 2, &mut fake).unwrap();
        assert_eq!((t.bytes, t.files, t.whole_dir), (6, 2, true));
        // ...unless the repository tracks it: then only the files may go.
        run(&repo, &["add", "-f", "outs/.DS_Store"]);
        let t = trash_from(&r, &outs, 0.0, 2, &mut fake).unwrap();
        assert!(!t.whole_dir);
        run(&repo, &["rm", "-q", "--cached", "outs/.DS_Store"]);
        std::fs::remove_file(top.join("outs").join(".DS_Store")).unwrap();
        // A stray non-candidate keeps the directory and sends the files only.
        // (The fake moves nothing, so nothing is counted as moved.)
        write(&top.join("outs").join("keep.txt"), "");
        let t = trash_from(&r, &outs, 0.0, 2, &mut fake).unwrap();
        assert_eq!((t.files, t.whole_dir, t.failed), (0, false, None));
        // Outside a repository, never the containing directory.
        let t = trash_from(&r, &r.groups[1].path, 0.0, 1, &mut fake).unwrap();
        assert!(!t.whole_dir);
        let a = top.join("outs").join("run1").join("a.bin");
        let b = top.join("outs").join("run2").join("b.bin");
        assert_eq!(
            moved,
            vec![
                vec![top.join("outs")],
                vec![a.clone(), b.clone()], // tracked .DS_Store
                vec![a.clone(), b.clone()], // stray keep.txt
                vec![std::fs::canonicalize(&loose).unwrap()],
            ]
        );
        // A batch that fails after moving part of it reports that part.
        let mut half = |p: &[PathBuf]| {
            std::fs::remove_file(&p[0])?;
            bail!("finder said no")
        };
        let t = trash_from(&r, &outs, 0.0, 2, &mut half).unwrap();
        assert_eq!((t.files, t.bytes), (1, 4));
        assert!(t.failed.is_some_and(|e| e.contains("finder said no")));
        assert!(!a.exists() && b.exists());
        // Nothing moved at all is a plain error.
        let mut none = |_: &[PathBuf]| bail!("no");
        assert!(trash_from(&r, &outs, 0.0, 2, &mut none).is_err());

        // Without a session covering their mtime, only recorded writes remain.
        let idle = Index {
            activity: HashMap::from([(repo.clone(), vec![(1000, 2000)])]),
            written: HashSet::from([repo.join("notes.md")]),
            ..Default::default()
        };
        let r = scan(&idle, &[]).unwrap();
        assert_eq!(r.groups.len(), 1);
        assert_eq!(name(&r.groups[0]), "notes.md");
    }
}
