//! Git worktrees left behind by coding agents (Claude Code, Codex, Cursor…).
//!
//! Agents check out a worktree per task and often leave it when the session
//! ends. We find them through each repository's own `git worktree list`, and
//! offer to remove only the ones whose removal loses nothing:
//! no uncommitted or untracked changes, every commit reachable from a remote,
//! not locked by a live session, and untouched for a while. Removal goes through
//! `git worktree remove` without `--force`, so git itself refuses a dirty one.
//! Branches are left alone.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::WorktreeConfig;
use crate::util::run_with_timeout;

/// `ActionDone::id` / actions.jsonl id for a removed worktree: prefix + path.
pub const ID_PREFIX: &str = "worktree:";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    /// The main checkout that owns it (where `git worktree remove` runs).
    pub repo: PathBuf,
    /// "Claude Code", "Codex", "Cursor", or the matched pattern.
    pub agent: String,
    pub branch: Option<String>,
    pub bytes: u64,
    /// Days since the last git activity in this worktree (checkout, commit, add).
    pub idle_days: f64,
    /// Uncommitted + untracked entries (`git status --porcelain`).
    pub dirty: usize,
    /// Commits on HEAD not on any remote branch; None when the repo has no remote.
    pub unpushed: Option<usize>,
    /// `git worktree lock`, and whether whoever locked it is still running.
    pub locked: Option<Lock>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Lock {
    /// A running process holds it (or we can't tell who locked it).
    Held { pid: Option<u32> },
    /// Locked by a session that has exited: removal unlocks it first.
    Stale,
}

impl Worktree {
    /// Why removing this one could lose something. Empty → safe to remove.
    pub fn blockers(&self, min_idle_days: f64) -> Vec<String> {
        let mut b = vec![];
        if self.dirty > 0 {
            b.push(format!("커밋 안 한 변경 {}개", self.dirty));
        }
        match self.unpushed {
            None => b.push("원격 저장소 없음".into()),
            Some(n) if n > 0 => b.push(format!("원격에 없는 커밋 {n}개")),
            _ => {}
        }
        match self.locked {
            Some(Lock::Held { pid: Some(pid) }) => {
                b.push(format!("실행 중인 세션이 사용 중 (pid {pid})"))
            }
            Some(Lock::Held { pid: None }) => b.push("잠김 (git worktree lock)".into()),
            _ => {}
        }
        if self.idle_days < min_idle_days {
            b.push(format!(
                "최근 {min_idle_days:.0}일 안에 사용됨 (작업 중일 수 있음)"
            ));
        }
        b
    }

    /// A live agent session is working in it: never removed, even on request.
    pub fn in_use(&self) -> bool {
        matches!(self.locked, Some(Lock::Held { pid: Some(_) }))
    }

    /// "repo/name" — enough to recognise it without the full path.
    pub fn name(&self) -> String {
        let repo = self.repo.file_name().unwrap_or_default().to_string_lossy();
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        format!("{repo}/{name}")
    }
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, PartialEq)]
struct Listed {
    path: PathBuf,
    branch: Option<String>,
    /// The lock reason ("" when locked without one).
    locked: Option<String>,
    prunable: bool,
}

fn parse_porcelain(text: &str) -> Vec<Listed> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut l = Listed {
                path: PathBuf::new(),
                branch: None,
                locked: None,
                prunable: false,
            };
            for line in block.lines() {
                let (k, v) = line.split_once(' ').unwrap_or((line, ""));
                match k {
                    "worktree" => l.path = PathBuf::from(v),
                    "branch" => l.branch = Some(v.trim_start_matches("refs/heads/").to_string()),
                    "locked" => l.locked = Some(v.to_string()),
                    "prunable" => l.prunable = true,
                    _ => {}
                }
            }
            (!l.path.as_os_str().is_empty()).then_some(l)
        })
        .collect()
}

/// Which agent a path belongs to, by the configured patterns.
fn agent_of(path: &Path, patterns: &[String]) -> Option<String> {
    let s = path.to_string_lossy().replace('\\', "/");
    let pat = patterns.iter().find(|p| s.contains(p.as_str()))?;
    let lower = pat.to_lowercase();
    Some(
        if lower.contains("claude") {
            "Claude Code"
        } else if lower.contains("codex") {
            "Codex"
        } else if lower.contains("cursor") {
            "Cursor"
        } else {
            pat.trim_matches('/')
        }
        .to_string(),
    )
}

fn expand(root: &str) -> PathBuf {
    match root.strip_prefix('~') {
        Some(rest) => dirs::home_dir()
            .unwrap_or_default()
            .join(rest.trim_start_matches(['/', '\\'])),
        None => PathBuf::from(root),
    }
}

/// Main checkouts (a `.git` directory) under `root`, `depth` levels down.
/// Hidden directories and build/dependency trees are skipped.
fn repos(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if root.join(".git").is_dir() {
        out.push(root.to_path_buf());
    }
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.filter_map(Result::ok) {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.')
            || matches!(
                name.as_ref(),
                "Library" | "node_modules" | "target" | "vendor" | "Applications"
            )
        {
            continue;
        }
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            repos(&e.path(), depth - 1, out);
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args);
    let o = run_with_timeout(c, Duration::from_secs(30))?;
    if !o.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Claude Code locks its worktrees with "… (pid N start <ctime>)". The lock is
/// live only if that pid is running *and* started then (pids get reused).
fn lock_state(reason: &str) -> Lock {
    let re = regex::Regex::new(r"pid (\d+) start ([^)]+)").expect("regex");
    let Some(c) = re.captures(reason) else {
        return Lock::Held { pid: None };
    };
    let Ok(pid) = c[1].parse::<u32>() else {
        return Lock::Held { pid: None };
    };
    match process_start(pid) {
        None => Lock::Stale,
        Some(started) if same_start(&c[2], &started) => Lock::Held { pid: Some(pid) },
        Some(_) => Lock::Stale,
    }
}

/// `ps -o lstart=` for a pid, None if it isn't running.
#[cfg(unix)]
fn process_start(pid: u32) -> Option<String> {
    let mut c = Command::new("ps");
    c.args(["-o", "lstart=", "-p", &pid.to_string()]);
    let o = run_with_timeout(c, Duration::from_secs(5)).ok()?;
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(not(unix))]
fn process_start(pid: u32) -> Option<String> {
    // Can't check cheaply: treat as running so the lock is respected.
    Some(format!("unknown {pid}"))
}

/// Both are ctime-style ("Mon Nov 16 01:16:31 2026"); the lock may be written
/// in UTC and `ps` in local time, so allow a whole time-zone offset.
fn same_start(a: &str, b: &str) -> bool {
    let parse = |s: &str| {
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        chrono::NaiveDateTime::parse_from_str(&s, "%a %b %d %H:%M:%S %Y").ok()
    };
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => {
            let d = (a - b).num_seconds().abs();
            d <= 14 * 3600 && d % 900 == 0
        }
        // Unparseable: be conservative and treat it as the same process.
        _ => true,
    }
}

/// Sizes from earlier searches. Walking node_modules is most of a search's
/// time, and an idle worktree's size doesn't change: reuse it while its last
/// activity stamp is the same and the measurement is under a week old.
#[derive(Default)]
struct Sizes {
    file: Option<PathBuf>,
    map: Mutex<HashMap<String, Measured>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Measured {
    /// Last-activity time (unix secs) when measured.
    stamp: u64,
    measured_at: u64,
    bytes: u64,
}

const SIZE_TTL_SECS: u64 = 7 * 86400;

fn unix(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Sizes {
    fn load(file: Option<&Path>) -> Self {
        let map = file
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self {
            file: file.map(Path::to_path_buf),
            map: Mutex::new(map),
        }
    }

    fn get(&self, path: &Path, last: SystemTime) -> u64 {
        let key = path.to_string_lossy().into_owned();
        let (stamp, now) = (unix(last), unix(SystemTime::now()));
        if let Ok(m) = self.map.lock()
            && let Some(c) = m.get(&key)
            && c.stamp == stamp
            && now.saturating_sub(c.measured_at) < SIZE_TTL_SECS
        {
            return c.bytes;
        }
        let bytes = crate::probe::dir_size(path);
        if let Ok(mut m) = self.map.lock() {
            m.insert(
                key,
                Measured {
                    stamp,
                    measured_at: now,
                    bytes,
                },
            );
        }
        bytes
    }

    /// Keep only what this search saw, so removed worktrees drop out.
    fn save(self, seen: &[Worktree]) {
        let Some(file) = self.file else { return };
        let mut map = self.map.into_inner().unwrap_or_default();
        map.retain(|k, _| seen.iter().any(|w| w.path.to_string_lossy() == *k));
        if let Ok(text) = serde_json::to_string(&map) {
            let _ = crate::util::write_atomic(&file, &text);
        }
    }
}

/// A linked worktree's private git dir, from its `.git` file ("gitdir: …"),
/// without spawning git.
fn git_dir(worktree: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let dir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    Some(if dir.is_absolute() {
        dir
    } else {
        worktree.join(dir)
    })
}

/// Fill in state, size and idleness for one listed worktree.
fn inspect(repo: &Path, l: &Listed, agent: String, sizes: &Sizes) -> Result<Worktree> {
    let path = &l.path;
    let dirty = git(path, &["status", "--porcelain"])?.lines().count();
    let has_remote = !git(path, &["remote"])?.trim().is_empty();
    let unpushed = if has_remote {
        Some(
            git(path, &["rev-list", "--count", "HEAD", "--not", "--remotes"])?
                .trim()
                .parse()
                .unwrap_or(usize::MAX),
        )
    } else {
        None
    };
    // The worktree's private git dir records every checkout/commit/add.
    let gitdir = match git_dir(path) {
        Some(d) => d,
        None => PathBuf::from(git(path, &["rev-parse", "--absolute-git-dir"])?.trim()),
    };
    let last = ["HEAD", "index", "logs/HEAD"]
        .iter()
        .filter_map(|f| mtime(&gitdir.join(f)))
        .chain(mtime(path))
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let idle_days = SystemTime::now()
        .duration_since(last)
        .unwrap_or_default()
        .as_secs_f64()
        / 86400.0;
    Ok(Worktree {
        path: path.clone(),
        repo: repo.to_path_buf(),
        agent,
        branch: l.branch.clone(),
        bytes: sizes.get(path, last),
        idle_days,
        dirty,
        unpushed,
        locked: l.locked.as_deref().map(lock_state),
    })
}

/// Every agent worktree under the configured roots, largest first.
/// `size_cache` (a JSON file) makes repeat searches skip re-measuring idle trees.
pub fn find(cfg: &WorktreeConfig, size_cache: Option<&Path>) -> Vec<Worktree> {
    if !cfg.enabled {
        return vec![];
    }
    let mut mains = vec![];
    for r in &cfg.roots {
        repos(&expand(r), cfg.search_depth, &mut mains);
    }
    mains.sort();
    mains.dedup();
    // One `git worktree list` per repo: independent, so run them side by side.
    let listed = par_map(&mains, |repo| {
        git(repo, &["worktree", "list", "--porcelain"])
            .map(|t| parse_porcelain(&t))
            .unwrap_or_default()
    });
    let mut todo: Vec<(PathBuf, Listed, String)> = vec![];
    for (repo, list) in mains.iter().zip(listed) {
        // The first entry is the main checkout itself.
        for l in list.into_iter().skip(1) {
            if l.prunable || !l.path.is_dir() {
                continue;
            }
            if let Some(agent) = agent_of(&l.path, &cfg.patterns)
                && !todo.iter().any(|(_, t, _)| t.path == l.path)
            {
                todo.push((repo.clone(), l, agent));
            }
        }
    }
    // git checks + walking node_modules & co for the size.
    let sizes = Sizes::load(size_cache);
    let mut out: Vec<Worktree> = par_map(&todo, |(repo, l, agent)| {
        inspect(repo, l, agent.clone(), &sizes).ok()
    })
    .into_iter()
    .flatten()
    .collect();
    sizes.save(&out);
    out.sort_by_key(|w| std::cmp::Reverse(w.bytes));
    out
}

/// `f` over `items` on a pool of threads pulling from a shared index, so one
/// slow item (a huge node_modules) doesn't hold up a whole fixed chunk.
/// Results keep the input order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    // Past ~8 walkers the kernel's vnode locks make it slower, not faster
    // (measured: 8 threads 12s, 16-32 threads 16-17s on a 16-core Mac).
    let threads = std::thread::available_parallelism()
        .map_or(8, |n| n.get())
        .clamp(4, 8)
        .min(items.len().max(1));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let r = f(item);
                    if let Ok(mut slot) = slots[i].lock() {
                        *slot = Some(r);
                    }
                }
            });
        }
    });
    slots
        .into_iter()
        .filter_map(|m| m.into_inner().ok().flatten())
        .collect()
}

/// Re-check `wt` right now and remove it if nothing would be lost.
/// Returns the bytes it occupied.
pub fn remove(wt: &Worktree, min_idle_days: f64) -> Result<u64> {
    let text = git(&wt.repo, &["worktree", "list", "--porcelain"])?;
    let l = parse_porcelain(&text)
        .into_iter()
        .skip(1)
        .find(|l| l.path == wt.path)
        .with_context(|| {
            format!(
                "{} is no longer a worktree of {}",
                wt.path.display(),
                wt.repo.display()
            )
        })?;
    let fresh = inspect(&wt.repo, &l, wt.agent.clone(), &Sizes::default())?;
    let why = fresh.blockers(min_idle_days);
    if !why.is_empty() {
        bail!("{}: {}", fresh.name(), why.join(", "));
    }
    // The session that locked it is gone; unlock rather than force.
    if fresh.locked == Some(Lock::Stale) {
        git(
            &wt.repo,
            &["worktree", "unlock", &fresh.path.to_string_lossy()],
        )?;
    }
    // No --force: git refuses if anything changed since the check above.
    git(
        &wt.repo,
        &["worktree", "remove", &fresh.path.to_string_lossy()],
    )?;
    Ok(fresh.bytes)
}

/// Remove a held worktree on the user's say-so, keeping what can be kept:
/// uncommitted changes (untracked files too) go to the repo's `git stash`, and
/// commits no branch or remote has get a `diskwarden/<name>` branch. Refuses
/// one a running session is using. Returns the bytes freed and what was kept.
pub fn remove_anyway(wt: &Worktree) -> Result<(u64, Vec<String>)> {
    let text = git(&wt.repo, &["worktree", "list", "--porcelain"])?;
    let l = parse_porcelain(&text)
        .into_iter()
        .skip(1)
        .find(|l| l.path == wt.path)
        .with_context(|| format!("{} is no longer a worktree", wt.path.display()))?;
    let fresh = inspect(&wt.repo, &l, wt.agent.clone(), &Sizes::default())?;
    if fresh.in_use() {
        bail!(
            "{}: 실행 중인 세션이 사용 중이라 지우지 않아요",
            fresh.name()
        );
    }
    let path = &fresh.path;
    if has_submodules(path) {
        bail!(
            "{}: 서브모듈이 있는 worktree는 지우지 않아요 (서브모듈 안의 커밋이 함께 사라질 수 있어요)",
            fresh.name()
        );
    }
    let dir = path.file_name().unwrap_or_default().to_string_lossy();
    let mut kept = vec![];
    if fresh.dirty > 0 {
        // Stashes live in the shared repo, so they outlive the worktree.
        let msg = format!(
            "diskwarden: {} ({})",
            fresh.name(),
            fresh.branch.as_deref().unwrap_or("detached")
        );
        let mut args = identity(path);
        args.extend(["stash", "push", "--include-untracked", "-m", &msg]);
        git(path, &args)?;
        if !git(path, &["status", "--porcelain"])?.trim().is_empty() {
            bail!(
                "{}: stash 후에도 변경이 남아 있어 지우지 않아요",
                fresh.name()
            );
        }
        kept.push(format!("변경 {}개 → git stash (\"{msg}\")", fresh.dirty));
    }
    if fresh.branch.is_none() {
        let only_here: usize = git(
            path,
            &[
                "rev-list",
                "--count",
                "HEAD",
                "--not",
                "--branches",
                "--remotes",
            ],
        )?
        .trim()
        .parse()
        .unwrap_or(0);
        if only_here > 0 {
            let name = (0..)
                .map(|n| match n {
                    0 => format!("diskwarden/{dir}"),
                    n => format!("diskwarden/{dir}-{n}"),
                })
                .find(|b| {
                    git(
                        path,
                        &[
                            "rev-parse",
                            "--verify",
                            "--quiet",
                            &format!("refs/heads/{b}"),
                        ],
                    )
                    .is_err()
                })
                .expect("a free branch name");
            git(path, &["branch", &name, "HEAD"])?;
            kept.push(format!("브랜치에 없던 커밋 {only_here}개 → 브랜치 {name}"));
        }
    }
    let p = path.to_string_lossy();
    if fresh.locked.is_some() {
        git(&wt.repo, &["worktree", "unlock", &p])?;
    }
    // No --force: git still drops ignored files (builds, node_modules), but
    // refuses if something wrote to the worktree after the stash above.
    if let Err(e) = git(&wt.repo, &["worktree", "remove", &p]) {
        if fresh.locked.is_some() {
            let reason = l.locked.as_deref().unwrap_or("");
            let _ = git(&wt.repo, &["worktree", "lock", "--reason", reason, &p]);
        }
        let changed = git(path, &["status", "--porcelain"]).is_ok_and(|s| !s.trim().is_empty());
        return Err(if changed {
            e.context(format!(
                "{}: 정리 중에 다시 바뀌어서 지우지 않았어요",
                fresh.name()
            ))
        } else {
            e
        });
    }
    Ok((fresh.bytes, kept))
}

/// A submodule was ever checked out here: its git data sits in this
/// worktree's admin dir (`modules/`) or in the submodule's own `.git` inside
/// the worktree, and removing the worktree (only possible with --force) would
/// delete commits that exist nowhere else. Unsure → true.
fn has_submodules(worktree: &Path) -> bool {
    let Ok(admin) = git(worktree, &["rev-parse", "--absolute-git-dir"]) else {
        return true;
    };
    if Path::new(admin.trim()).join("modules").exists() {
        return true;
    }
    // -z: paths unquoted (non-ASCII ones are C-quoted otherwise).
    let Ok(index) = git(worktree, &["ls-files", "--stage", "-z"]) else {
        return true;
    };
    // Gitlinks (mode 160000) that are checked out; uninitialized ones are empty dirs.
    index.split('\0').any(|l| {
        l.starts_with("160000 ")
            && l.split_once('\t')
                .is_some_and(|(_, p)| worktree.join(p).join(".git").exists())
    })
}

/// `-c user.*` for a stash commit when git has no identity configured.
fn identity(dir: &Path) -> Vec<&'static str> {
    if git(dir, &["config", "user.email"]).is_ok() {
        vec![]
    } else {
        vec![
            "-c",
            "user.name=diskwarden",
            "-c",
            "user.email=diskwarden@localhost",
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain() {
        let t = "worktree /r\nHEAD abc\nbranch refs/heads/main\n\n\
                 worktree /r/.claude/worktrees/a\nHEAD def\ndetached\nlocked claude agent\n\n\
                 worktree /gone\nHEAD 123\nbranch refs/heads/x\nprunable gitdir file points to non-existent location\n";
        let l = parse_porcelain(t);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].branch.as_deref(), Some("main"));
        assert!(l[1].locked.as_deref() == Some("claude agent") && l[1].branch.is_none());
        assert!(l[2].prunable);
    }

    #[test]
    fn agents_by_pattern() {
        let pats = WorktreeConfig::default().patterns;
        let a = |p: &str| agent_of(Path::new(p), &pats);
        assert_eq!(
            a("/u/x/.claude/worktrees/foo").as_deref(),
            Some("Claude Code")
        );
        assert_eq!(a("/u/.codex/worktrees/1a2b/x").as_deref(), Some("Codex"));
        assert_eq!(a("/u/x-feature"), None, "a hand-made worktree is not ours");
    }

    #[test]
    fn blockers_spell_out_what_would_be_lost() {
        let w = Worktree {
            path: "/r/.claude/worktrees/a".into(),
            repo: "/r".into(),
            agent: "Claude Code".into(),
            branch: None,
            bytes: 1,
            idle_days: 10.0,
            dirty: 0,
            unpushed: Some(0),
            locked: None,
        };
        assert!(w.blockers(3.0).is_empty());
        assert_eq!(w.name(), "r/a");
        let held = Worktree {
            dirty: 2,
            unpushed: None,
            idle_days: 1.0,
            ..w
        };
        assert_eq!(held.blockers(3.0).len(), 3);
    }

    #[test]
    fn par_map_keeps_order() {
        let v: Vec<u64> = (0..100).collect();
        assert_eq!(
            par_map(&v, |x| x * 2),
            v.iter().map(|x| x * 2).collect::<Vec<_>>()
        );
        assert!(par_map(&Vec::<u8>::new(), |x| *x).is_empty());
    }

    #[test]
    fn stale_locks() {
        assert_eq!(lock_state("whatever"), Lock::Held { pid: None });
        // No such process: stale where we can check (unix); elsewhere a lock
        // is always respected.
        let gone = lock_state("claude session x (pid 4000000 start Mon Nov 16 01:16:31 2026)");
        if cfg!(unix) {
            assert_eq!(gone, Lock::Stale);
        } else {
            assert_eq!(gone, Lock::Held { pid: Some(4000000) });
        }
        assert!(same_start(
            "Mon Nov 16 01:16:31 2026",
            "Mon Nov 16 10:16:31 2026"
        ));
        assert!(!same_start(
            "Mon Nov 16 01:16:31 2026",
            "Mon Nov 16 01:16:32 2026"
        ));
        assert!(!same_start(
            "Mon Nov 16 01:16:31 2026",
            "Sat Oct 24 06:52:06 2026"
        ));
    }

    /// End to end against real git: pushed+clean is removed, dirty is refused.
    #[test]
    fn removes_only_what_is_safe() {
        if which::which("git").is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let sh = |dir: &Path, args: &[&str]| {
            let o = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        let origin = tmp.path().join("origin.git");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            tmp.path(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        sh(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a"), "a").unwrap();
        sh(&repo, &["add", "a"]);
        sh(&repo, &["commit", "-qm", "a"]);
        sh(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        sh(&repo, &["push", "-q", "origin", "main"]);
        for n in ["clean", "dirty"] {
            let p = repo.join(".claude/worktrees").join(n);
            sh(
                &repo,
                &["worktree", "add", "-q", "--detach", p.to_str().unwrap()],
            );
        }
        std::fs::write(repo.join(".claude/worktrees/dirty/new"), "x").unwrap();

        let cfg = WorktreeConfig {
            roots: vec![tmp.path().to_string_lossy().into()],
            min_idle_days: 0.0,
            ..Default::default()
        };
        let cache = tmp.path().join("sizes.json");
        let found = find(&cfg, Some(&cache));
        assert!(cache.exists());
        let key = |v: &[Worktree]| {
            v.iter()
                .map(|w| (w.path.clone(), w.bytes))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            key(&find(&cfg, Some(&cache))),
            key(&found),
            "cached sizes agree"
        );
        assert_eq!(found.len(), 2);
        let get = |n: &str| found.iter().find(|w| w.path.ends_with(n)).unwrap();
        assert!(get("clean").blockers(0.0).is_empty());
        assert_eq!(get("dirty").blockers(0.0), vec!["커밋 안 한 변경 1개"]);

        remove(get("clean"), 0.0).unwrap();
        assert!(!repo.join(".claude/worktrees/clean").exists());
        assert!(remove(get("dirty"), 0.0).is_err());
        assert!(repo.join(".claude/worktrees/dirty/new").exists());

        // On request a held one goes too, with its work kept in the repo.
        let d = repo.join(".claude/worktrees/dirty");
        sh(&d, &["commit", "-qm", "local only", "--allow-empty"]);
        std::fs::write(d.join("a"), "changed").unwrap();
        // Ignored build output goes without --force.
        std::fs::write(repo.join(".git/info/exclude"), "build/\n").unwrap();
        std::fs::create_dir(d.join("build")).unwrap();
        std::fs::write(d.join("build/out"), "x").unwrap();
        // Submodule git data lives in the worktree's admin dir: refused, and
        // refused before anything is stashed.
        let modules = repo.join(".git/worktrees/dirty/modules");
        std::fs::create_dir(&modules).unwrap();
        assert!(remove_anyway(get("dirty")).is_err());
        assert!(d.join("a").exists() && !repo.join(".git/refs/stash").exists());
        std::fs::remove_dir(&modules).unwrap();
        let (_, kept) = remove_anyway(get("dirty")).unwrap();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(!d.exists());
        sh(&repo, &["rev-parse", "--verify", "refs/stash"]);
        sh(
            &repo,
            &["rev-parse", "--verify", "refs/heads/diskwarden/dirty"],
        );
        sh(&repo, &["show", "stash@{0}^3:new"]); // the untracked file
    }
}
