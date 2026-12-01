//! Orchestration: state directory, proposals, tick, execute.
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::actions::{self, Action};
use crate::agentfiles::{self, Leftovers, Trashed};
use crate::config::{self, Config};
use crate::disk::{self, Growth, Sample};
use crate::judge::{self, DiskInfo, Judgment, Verdict};
use crate::mole::{self, Digest, Mole};
use crate::notify::notify;
use crate::report;
use crate::util::{
    gb, hours_since, load_json, now, parse_ts, run_with_timeout, save_json, ts, write_atomic,
};
use crate::worktrees::{self, Worktree};

/// Held while a run is in progress, so a second window, the tray or the CLI
/// can't start the same thing twice. Released on drop, or by the OS if the
/// process dies.
pub struct RunLock(#[allow(dead_code)] std::fs::File);

/// Result of a per-item action.
pub struct ActionRun {
    pub exit: Option<i32>,
    pub freed_bytes: i64,
    /// Captured output (empty when attached to a terminal).
    pub output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pending,
    Done,
    Failed,
    Aborted,
    Rejected,
    Expired,
    /// Replaced by a newer scan before anyone acted on it.
    Superseded,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Aborted => "aborted",
            Status::Rejected => "rejected",
            Status::Expired => "expired",
            Status::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub created_at: String,
    pub reason: String,
    pub disk: DiskInfo,
    pub digest: Digest,
    pub judgment: Judgment,
    /// Agent leftovers worth a look. Listed only: no command here deletes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_files: Option<Leftovers>,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freed_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mole_exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    /// Per-item actions run against this proposal (CLI or review window).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions_done: Vec<ActionDone>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionDone {
    pub id: String,
    pub at: String,
    pub exit: Option<i32>,
    pub freed_bytes: i64,
}

impl ActionDone {
    pub fn ok(&self) -> bool {
        self.exit == Some(0)
    }
}

impl Proposal {
    /// The latest run of an action against this proposal, if any.
    pub fn last_run(&self, action_id: &str) -> Option<&ActionDone> {
        self.actions_done.iter().rev().find(|d| d.id == action_id)
    }
}

pub enum TickOutcome {
    Quiet,
    Proposed(Proposal),
    AutoExecuted(Proposal),
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    last_scan: Option<String>,
}

/// Where a running scan is, for whoever is watching it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanStage {
    /// Mole started this section of its dry run.
    Mole(String),
    /// Mole is done; the LLM is judging the plan.
    Judge,
}

/// How long a proposal waits for the agent-files scan after the judgment.
const AGENT_FILES_WAIT: Duration = Duration::from_secs(60);

pub struct Warden {
    pub cfg: Config,
    pub state: PathBuf,
}

impl Warden {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            cfg: config::load(&config::config_path())?,
            state: config::state_dir(),
        })
    }

    pub fn new(cfg: Config, state: PathBuf) -> Self {
        Self { cfg, state }
    }

    pub fn proposals_dir(&self) -> PathBuf {
        self.state.join("proposals")
    }

    fn path(&self, id: &str, ext: &str) -> PathBuf {
        self.proposals_dir().join(format!("{id}.{ext}"))
    }

    pub fn report_md(&self, id: &str) -> PathBuf {
        self.path(id, "md")
    }

    /// Per-item actions relevant to this proposal (tool installed + Mole saw
    /// its data), without probing. Fast; use for rendering and permission checks.
    pub fn offered(&self, p: &Proposal) -> Vec<actions::Match> {
        actions::relevant(&p.digest, actions::tool_available)
    }

    /// Per-item actions worth offering now: the tool is installed, Mole saw
    /// its data, and a read-only probe doesn't say there's nothing to do.
    /// Probes run tools (`docker system df`, `brew cleanup -n`, …): seconds, not ms.
    pub fn actions_for(&self, p: &Proposal) -> Vec<actions::Match> {
        let prober = crate::probe::Prober::default();
        actions::relevant(&p.digest, actions::tool_available)
            .into_iter()
            .map(|mut m| {
                m.estimate = prober.estimate(&m);
                m
            })
            .filter(|m| !m.estimate.is_some_and(|e| e.is_empty()))
            .collect()
    }

    // ------------------------------------------------------------ tray presence
    fn tray_pid_path(&self) -> PathBuf {
        self.state.join("tray.pid")
    }

    /// Called by the tray on startup; the tray then owns (clickable) notifications.
    pub fn register_tray(&self) -> Result<()> {
        std::fs::create_dir_all(&self.state)?;
        std::fs::write(self.tray_pid_path(), std::process::id().to_string())?;
        Ok(())
    }

    /// The last proposal the user was told about (tray notification, or the
    /// review window that created it). Persisted so restarts don't re-notify.
    pub fn announced(&self) -> Option<String> {
        std::fs::read_to_string(self.state.join("announced"))
            .ok()
            .map(|s| s.trim().to_string())
    }

    pub fn mark_announced(&self, id: &str) {
        let _ = write_atomic(&self.state.join("announced"), id);
    }

    pub fn tray_running(&self) -> bool {
        let Some(pid) = std::fs::read_to_string(self.tray_pid_path())
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        else {
            return false;
        };
        #[cfg(unix)]
        {
            // SAFETY: signal 0 only checks that the process exists.
            unsafe { libc::kill(pid, 0) == 0 }
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            false
        }
    }

    pub fn log(&self, msg: &str) {
        let line = format!("{} {msg}", ts(now()));
        eprintln!("{line}");
        let _ = std::fs::create_dir_all(&self.state);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.join("warden.log"))
        {
            let _ = writeln!(f, "{line}");
        }
    }

    // ------------------------------------------------------------ measure
    pub fn measure(&self) -> Result<Sample> {
        let (free, total) = disk::usage(&disk::root())?;
        let s = Sample {
            ts: ts(now()),
            free,
            total,
        };
        std::fs::create_dir_all(&self.state)?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.join("history.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(&s)?)?;
        Ok(s)
    }

    pub fn trend(&self) -> Option<Growth> {
        let text = std::fs::read_to_string(self.state.join("history.jsonl")).ok()?;
        let cutoff = now().fixed_offset() - chrono::Duration::hours(24);
        let lines: Vec<&str> = text.lines().collect();
        let pts: Vec<_> = lines[lines.len().saturating_sub(5000)..]
            .iter()
            .filter_map(|l| serde_json::from_str::<Sample>(l).ok())
            .filter_map(|s| parse_ts(&s.ts).map(|t| (t, s.free)))
            .filter(|(t, _)| *t >= cutoff)
            .collect();
        disk::growth(&pts)
    }

    fn hours_since_last_scan(&self) -> Option<f64> {
        load_json::<State>(&self.state.join("state.json"))?
            .last_scan
            .as_deref()
            .and_then(hours_since)
    }

    // ------------------------------------------------------------ proposals
    pub fn all(&self) -> Vec<Proposal> {
        let Ok(rd) = std::fs::read_dir(self.proposals_dir()) else {
            return vec![];
        };
        let mut v: Vec<Proposal> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .filter_map(|p| load_json(&p))
            .collect();
        v.sort_by(|a, b| b.id.cmp(&a.id));
        v
    }

    /// The open proposal, expiring stale ones on the way.
    pub fn pending(&self) -> Option<Proposal> {
        for mut p in self
            .all()
            .into_iter()
            .filter(|p| p.status == Status::Pending)
        {
            if hours_since(&p.created_at).unwrap_or(f64::INFINITY) <= self.cfg.proposal_ttl_hours {
                return Some(p);
            }
            p.status = Status::Expired;
            let _ = self.save(&p);
        }
        None
    }

    pub fn get(&self, id: &str) -> Result<Proposal> {
        if id == "latest" {
            return self
                .pending()
                .or_else(|| self.all().into_iter().next())
                .context("no proposals yet");
        }
        load_json(&self.path(id, "json")).with_context(|| format!("no such proposal: {id}"))
    }

    pub fn save(&self, p: &Proposal) -> Result<()> {
        save_json(&self.path(&p.id, "json"), p)?;
        // Unprobed: saving must stay fast and side-effect free. `show` / the
        // review window render with probes.
        write_atomic(
            &self.report_md(&p.id),
            &report::markdown(p, &self.offered(p)),
        )
    }

    // ------------------------------------------------------------ tick
    pub fn tick(&self, force: bool) -> Result<TickOutcome> {
        self.tick_with(force, &mut |_| {})
    }

    /// [`Warden::tick`], reporting what a scan is doing as it goes.
    pub fn tick_with(
        &self,
        force: bool,
        progress: &mut dyn FnMut(ScanStage),
    ) -> Result<TickOutcome> {
        // Overlapping scans would each file a proposal. A scheduled tick just
        // yields to the one already running; a user-asked scan says so.
        let _lock = match self.try_lock("scan", "스캔") {
            Ok(l) => l,
            Err(_) if !force => return Ok(TickOutcome::Quiet),
            Err(e) => return Err(e),
        };
        let sample = self.measure()?;
        self.warm_worktree_sizes();
        let trend = self.trend();
        let pending = self.pending().is_some();
        let Some(reason) = disk::should_scan(
            &self.cfg,
            sample.free,
            pending,
            force,
            self.hours_since_last_scan(),
            trend.as_ref(),
        ) else {
            return Ok(TickOutcome::Quiet);
        };
        let p = match self.create_proposal(&reason, &sample, trend, progress) {
            Ok(p) => p,
            Err(e) => {
                self.log(&format!("scan failed: {e:#}"));
                self.notify("diskwarden", &format!("스캔 실패: {e}"));
                return Err(e);
            }
        };
        let j = &p.judgment;
        if self.cfg.auto_execute
            && j.verdict == Verdict::Approve
            && !j.has_high_risk()
            && (sample.free as f64) < self.cfg.critical_free_gb * 1e9
        {
            let mut p = p;
            self.execute(&mut p, "auto")?;
            return Ok(TickOutcome::AutoExecuted(p));
        }
        // A running tray picks the proposal up and posts a clickable notification
        // that opens the review window; otherwise fall back to a plain one.
        if !self.tray_running() && self.cfg.notify {
            crate::notify::notify_open(
                &format!("{} 정리할 수 있어요", gb(p.digest.potential_bytes)),
                &format!("판단: {} · 눌러서 검토", verdict_str(j.verdict)),
                Some(&p.id),
            );
            // Told already: a tray started later shouldn't announce it again.
            self.mark_announced(&p.id);
        }
        Ok(TickOutcome::Proposed(p))
    }

    pub fn create_proposal(
        &self,
        reason: &str,
        sample: &Sample,
        growth: Option<Growth>,
        progress: &mut dyn FnMut(ScanStage),
    ) -> Result<Proposal> {
        self.log(&format!("scan start ({reason})"));
        let mole = Mole::locate()?;
        // Independent of Mole and of the judgment, so it runs alongside both.
        // Deterministic: these paths never reach the LLM.
        let agent_scan = self.cfg.agent_files.enabled.then(|| {
            let cfg = self.cfg.agent_files.clone();
            let (tx, rx) = mpsc::channel();
            // Detached: if it outlives the wait below, its result is dropped.
            std::thread::spawn(move || tx.send(agentfiles::review(&cfg)));
            rx
        });
        let digest = mole.scan_with(&mut |name| progress(ScanStage::Mole(name.to_string())))?;
        save_json(
            &self.state.join("state.json"),
            &State {
                last_scan: Some(ts(now())),
            },
        )?;
        let disk = DiskInfo {
            free: sample.free,
            total: sample.total,
            growth,
        };
        if self.cfg.llm.enabled {
            progress(ScanStage::Judge);
        }
        let llm = judge::llm(&digest, &disk, &self.cfg, &self.state)
            .inspect_err(|e| self.log(&format!("llm judge unavailable, using rules: {e}")))
            .ok();
        let mut judgment = judge::apply_guards(llm, judge::rules(&digest));
        judge::ground_sizes(&mut judgment, &digest);
        let agent_files = agent_scan
            .and_then(|rx| {
                // Normally done long before Mole. A scan stuck on a dead
                // mount (or one that panicked) must not hold the proposal.
                rx.recv_timeout(AGENT_FILES_WAIT)
                    .inspect_err(|e| self.log(&format!("agent-files scan skipped: {e}")))
                    .ok()
            })
            .and_then(|r| {
                r.inspect_err(|e| self.log(&format!("agent-files scan skipped: {e:#}")))
                    .ok()
            })
            .inspect(|l| {
                l.notes
                    .iter()
                    .for_each(|n| self.log(&format!("agent-files: {n}")))
            })
            // Notes alone are worth showing: they say the list is incomplete.
            .filter(|l| !l.groups.is_empty() || !l.notes.is_empty());
        let t = now();
        let p = Proposal {
            id: format!(
                "{}-{:04x}",
                t.format("%Y%m%d-%H%M%S"),
                (t.timestamp_subsec_nanos() ^ std::process::id()) & 0xffff
            ),
            created_at: ts(t),
            reason: reason.into(),
            disk,
            digest,
            judgment,
            agent_files,
            status: Status::Pending,
            executed_at: None,
            executed_by: None,
            freed_bytes: None,
            mole_exit: None,
            abort_reason: None,
            actions_done: vec![],
        };
        // Only one open proposal: a fresh scan replaces older pending ones.
        for mut old in self
            .all()
            .into_iter()
            .filter(|o| o.status == Status::Pending)
        {
            old.status = Status::Superseded;
            self.save(&old)?;
        }
        self.save(&p)?;
        self.log(&format!(
            "proposal {}: {} verdict={} engine={}",
            p.id,
            gb(p.digest.potential_bytes),
            verdict_str(p.judgment.verdict),
            p.judgment.engine
        ));
        Ok(p)
    }

    // ------------------------------------------------------------ execute
    /// Re-scan, refuse if the plan grew, then run `mo clean`.
    pub fn execute(&self, p: &mut Proposal, actor: &str) -> Result<bool> {
        let _lock = self.try_lock("clean", "정리")?;
        // Another process may have run it while we waited for the lock.
        if let Ok(cur) = self.get(&p.id) {
            *p = cur;
        }
        if p.status != Status::Pending {
            bail!("proposal {} is {}, not pending", p.id, p.status.as_str());
        }
        self.log(&format!(
            "execute {} by {actor}: re-scanning to verify plan",
            p.id
        ));
        let mole = Mole::locate()?;
        let fresh = mole.scan()?;
        let limit = p.digest.potential_bytes * self.cfg.max_plan_growth + 500e6;
        if fresh.potential_bytes > limit {
            self.log(&format!(
                "abort: plan grew {} -> {}",
                gb(p.digest.potential_bytes),
                gb(fresh.potential_bytes)
            ));
            p.status = Status::Aborted;
            p.abort_reason = Some("plan grew since proposal; re-review needed".into());
            self.save(p)?;
            self.notify(
                "diskwarden",
                "정리 계획이 커져서 실행을 중단했어요. 새 제안을 확인하세요.",
            );
            return Ok(false);
        }
        let root = disk::root();
        let before = disk::usage(&root)?.0 as i64;
        let out = mole.clean()?;
        let after = disk::usage(&root)?.0 as i64;
        write_atomic(&self.path(&p.id, "exec.log"), &mole::combined(&out))?;
        let ok = out.status.success();
        p.status = if ok { Status::Done } else { Status::Failed };
        p.executed_at = Some(ts(now()));
        p.executed_by = Some(actor.into());
        p.freed_bytes = Some(after - before);
        p.mole_exit = out.status.code();
        self.save(p)?;
        self.log(&format!(
            "executed {}: exit={:?} freed={}",
            p.id,
            out.status.code(),
            gb((after - before) as f64)
        ));
        self.notify(
            "diskwarden",
            &format!("정리 완료: {} 확보", gb((after - before) as f64)),
        );
        Ok(ok)
    }

    /// Run one catalog action. `attached` = inherit the terminal (CLI);
    /// otherwise output is captured (review window), which interactive actions
    /// refuse. With `proposal`, the run is recorded on it so the review window
    /// stops offering a finished item.
    pub fn run_action(
        &self,
        a: &Action,
        attached: bool,
        proposal: Option<&str>,
    ) -> Result<ActionRun> {
        if a.interactive && !attached {
            bail!("{} needs a terminal: run `diskwarden run {}`", a.id, a.id);
        }
        let _lock = self.try_lock(&format!("action-{}", a.id), a.id)?;
        let mut cmd =
            actions::command(a.run).with_context(|| format!("{} not found on PATH", a.tool))?;
        self.log(&format!(
            "action {} start: {}",
            a.id,
            actions::display(a.run)
        ));
        let root = disk::root();
        let before = disk::usage(&root)?.0 as i64;
        // Interactive pickers need the terminal; everything else is captured so
        // we can read what the tool says it reclaimed (and echo it in the CLI).
        let (exit, output) = if attached && a.interactive {
            (cmd.status()?.code(), String::new())
        } else {
            let o = run_with_timeout(cmd, std::time::Duration::from_secs(1800))?;
            let out = mole::combined(&o);
            if attached {
                print!("{out}");
            }
            (o.status.code(), out)
        };
        let host_delta = disk::usage(&root)?.0 as i64 - before;
        // Docker frees space inside its VM disk, invisible to the host delta:
        // trust the tool's own "reclaimed" figure when it gives one.
        let freed = crate::probe::parse_reclaimed(&output)
            .map_or(host_delta, |r| (r as i64).max(host_delta));
        self.record(a.id, exit, freed, proposal)?;
        self.log(&format!(
            "action {} done: exit={exit:?} freed={}",
            a.id,
            gb(freed as f64)
        ));
        Ok(ActionRun {
            exit,
            freed_bytes: freed,
            output,
        })
    }

    /// Take the cross-process lock for `key`, or fail at once if another run
    /// holds it. `what` names the run in the error the user sees.
    pub fn try_lock(&self, key: &str, what: &str) -> Result<RunLock> {
        let dir = self.state.join("locks");
        std::fs::create_dir_all(&dir)?;
        let name: String = key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{name}.lock")))?;
        match f.try_lock() {
            Ok(()) => Ok(RunLock(f)),
            Err(std::fs::TryLockError::WouldBlock) => bail!("이미 실행 중이에요: {what}"),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Append to actions.jsonl and, if given, to the proposal's done list.
    fn record(
        &self,
        id: &str,
        exit: Option<i32>,
        freed: i64,
        proposal: Option<&str>,
    ) -> Result<()> {
        let record =
            serde_json::json!({"ts": ts(now()), "id": id, "exit": exit, "freed_bytes": freed});
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.join("actions.jsonl"))?;
        writeln!(f, "{record}")?;
        if let Some(pid) = proposal
            && let Ok(mut p) = self.get(pid)
        {
            p.actions_done.push(ActionDone {
                id: id.to_string(),
                at: ts(now()),
                exit,
                freed_bytes: freed,
            });
            self.save(&p)?;
        }
        Ok(())
    }

    fn worktree_cache(&self) -> PathBuf {
        self.state.join("worktree-sizes.json")
    }

    /// Keep the worktree size cache fresh in the background so the review
    /// window's search is quick. At most hourly; only changed trees are re-walked.
    fn warm_worktree_sizes(&self) {
        if !self.cfg.worktrees.enabled {
            return;
        }
        let age = std::fs::metadata(self.worktree_cache())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_none_or(|a| a.as_secs() >= 3600) {
            let n = self.worktrees().len();
            self.log(&format!("worktree sizes refreshed ({n} found)"));
        }
    }

    /// Agent worktrees under the configured roots (slow-ish: sizes every tree).
    pub fn worktrees(&self) -> Vec<Worktree> {
        worktrees::find(&self.cfg.worktrees, Some(&self.worktree_cache()))
    }

    /// Re-check and remove one agent worktree; recorded like an action
    /// (id `worktree:<path>`).
    pub fn remove_worktree(&self, wt: &Worktree, proposal: Option<&str>) -> Result<u64> {
        let id = format!("{}{}", worktrees::ID_PREFIX, wt.path.display());
        let _lock = self.try_lock(&format!("wt-{}", wt.path.display()), &wt.name())?;
        match worktrees::remove(wt, self.cfg.worktrees.min_idle_days) {
            Ok(bytes) => {
                self.record(&id, Some(0), bytes as i64, proposal)?;
                self.log(&format!(
                    "worktree removed: {} ({})",
                    wt.path.display(),
                    gb(bytes as f64)
                ));
                Ok(bytes)
            }
            Err(e) => {
                self.log(&format!("worktree kept: {}: {e:#}", wt.path.display()));
                Err(e)
            }
        }
    }

    /// Remove a held agent worktree on request, stashing/branching what it
    /// had first (see [`worktrees::remove_anyway`]). Returns bytes and notes.
    pub fn remove_worktree_anyway(
        &self,
        wt: &Worktree,
        proposal: Option<&str>,
    ) -> Result<(u64, Vec<String>)> {
        let id = format!("{}{}", worktrees::ID_PREFIX, wt.path.display());
        let _lock = self.try_lock(&format!("wt-{}", wt.path.display()), &wt.name())?;
        match worktrees::remove_anyway(wt) {
            Ok((bytes, kept)) => {
                self.record(&id, Some(0), bytes as i64, proposal)?;
                self.log(&format!(
                    "worktree removed on request: {} ({}){}",
                    wt.path.display(),
                    gb(bytes as f64),
                    kept.iter().map(|k| format!("; {k}")).collect::<String>()
                ));
                Ok((bytes, kept))
            }
            Err(e) => {
                self.log(&format!("worktree kept: {}: {e:#}", wt.path.display()));
                Err(e)
            }
        }
    }

    /// One agent-leftover group as this proposal lists it, with the idle
    /// threshold it was listed under. Only groups the proposal lists can be
    /// shown or trashed from the page.
    fn listed_agent_group(&self, pid: &str, path: &str) -> Result<(agentfiles::Group, f64)> {
        let l = self
            .get(pid)?
            .agent_files
            .context("이 제안에는 산출물 후보가 없어요")?;
        let g = l.groups.into_iter().find(|g| g.path == path);
        Ok((g.context("이 제안에 없는 항목이에요")?, l.min_idle_days))
    }

    /// The path to reveal for one agent-leftover group of this proposal.
    pub fn agent_files_path(&self, pid: &str, path: &str) -> Result<PathBuf> {
        let (g, _) = self.listed_agent_group(pid, path)?;
        let path = PathBuf::from(g.path);
        if std::fs::symlink_metadata(&path).is_err() {
            bail!("더 이상 없어요");
        }
        Ok(path)
    }

    /// Move one agent-leftover group of this proposal to the Trash. The files
    /// come from a fresh scan made now, never from the stored proposal; a
    /// group touched since the proposal's idle threshold, or grown since it
    /// was listed, is refused.
    pub fn trash_agent_files(&self, pid: &str, path: &str) -> Result<Trashed> {
        let (shown, min_idle) = self.listed_agent_group(pid, path)?;
        let _lock = self.try_lock("agent-files-trash", "산출물 정리")?;
        match agentfiles::trash_group(path, min_idle, shown.files) {
            Ok(t) => {
                self.log(&format!(
                    "agent files trashed: {path} ({} files, {}{}{})",
                    t.files,
                    gb(t.bytes as f64),
                    if t.whole_dir { ", whole directory" } else { "" },
                    t.failed
                        .as_ref()
                        .map(|e| format!("; stopped early: {e}"))
                        .unwrap_or_default()
                ));
                // The files have moved whatever happens to the bookkeeping
                // (the disk may be full: the Trash frees nothing yet).
                let update = || -> Result<()> {
                    let mut p = self.get(pid)?;
                    if let Some(l) = &mut p.agent_files {
                        // Totals follow what the proposal listed, not the fresh scan.
                        let (gone_bytes, gone_files) = match &t.failed {
                            None => (shown.bytes, shown.files),
                            Some(_) => (t.bytes.min(shown.bytes), t.files.min(shown.files)),
                        };
                        match &t.failed {
                            // Gone from the list, so a reload doesn't offer it again.
                            None => l.groups.retain(|g| g.path != path),
                            Some(_) => {
                                if let Some(g) = l.groups.iter_mut().find(|g| g.path == path) {
                                    g.bytes -= gone_bytes;
                                    g.files -= gone_files;
                                }
                            }
                        }
                        l.bytes = l.bytes.saturating_sub(gone_bytes);
                        l.files = l.files.saturating_sub(gone_files);
                        self.save(&p)?;
                    }
                    Ok(())
                };
                if let Err(e) = update() {
                    self.log(&format!("agent files: proposal not updated: {e:#}"));
                }
                Ok(t)
            }
            Err(e) => {
                self.log(&format!("agent files kept: {path}: {e:#}"));
                Err(e)
            }
        }
    }

    pub fn reject(&self, p: &mut Proposal) -> Result<()> {
        p.status = Status::Rejected;
        self.save(p)?;
        self.log(&format!("rejected {}", p.id));
        Ok(())
    }

    pub fn notify(&self, title: &str, body: &str) {
        if self.cfg.notify {
            notify(title, body);
        }
    }

    pub fn state_path(&self) -> &Path {
        &self.state
    }
}

pub fn verdict_str(v: Verdict) -> &'static str {
    match v {
        Verdict::Approve => "approve",
        Verdict::Hold => "hold",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mole::parse_dry_run;

    fn warden() -> (tempfile::TempDir, Warden) {
        let dir = tempfile::tempdir().unwrap();
        let s = Warden::new(
            Config {
                notify: false,
                ..Config::default()
            },
            dir.path().to_path_buf(),
        );
        (dir, s)
    }

    pub(crate) fn proposal(id: &str, created_at: String) -> Proposal {
        let digest = parse_dry_run(include_str!("../tests/fixtures/dry_run_macos.txt")).unwrap();
        Proposal {
            id: id.into(),
            created_at,
            reason: "test".into(),
            disk: DiskInfo {
                free: 1,
                total: 2,
                growth: None,
            },
            judgment: judge::rules(&digest),
            digest,
            agent_files: None,
            status: Status::Pending,
            executed_at: None,
            executed_by: None,
            freed_bytes: None,
            mole_exit: None,
            abort_reason: None,
            actions_done: vec![],
        }
    }

    #[test]
    fn save_roundtrip_writes_reports() {
        let (_d, s) = warden();
        s.save(&proposal("20260101-000000-abcd", ts(now())))
            .unwrap();
        let p = s.get("latest").unwrap();
        assert_eq!(p.id, "20260101-000000-abcd");
        assert!(s.report_md(&p.id).is_file());
        assert!(!s.tray_running());
    }

    #[test]
    fn stale_pending_expires() {
        let (_d, s) = warden();
        s.save(&proposal("old", ts(now() - chrono::Duration::hours(48))))
            .unwrap();
        assert!(s.pending().is_none());
        assert_eq!(s.get("old").unwrap().status, Status::Expired);
    }

    #[test]
    fn only_pending_can_execute() {
        let (_d, s) = warden();
        let mut p = proposal("x", ts(now()));
        p.status = Status::Rejected;
        assert!(s.execute(&mut p, "test").is_err());
    }

    #[test]
    fn a_held_run_lock_refuses_a_second_run() {
        let (_d, s) = warden();
        let held = s.try_lock("action-docker-prune", "docker-prune").unwrap();
        let err = s
            .try_lock("action-docker-prune", "docker-prune")
            .err()
            .unwrap();
        assert!(format!("{err}").contains("이미 실행 중"));
        assert!(s.try_lock("action-other", "other").is_ok());
        drop(held);
        // A process another test thread is forking shares the lock until it
        // execs, so the release can lag for a moment.
        let freed = (0..100).any(|_| {
            s.try_lock("action-docker-prune", "docker-prune").is_ok() || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(freed);
    }

    #[test]
    fn a_scheduled_tick_yields_to_a_running_scan() {
        let (_d, s) = warden();
        let _held = s.try_lock("scan", "스캔").unwrap();
        assert!(matches!(s.tick(false), Ok(TickOutcome::Quiet)));
        assert!(s.tick(true).is_err());
    }
}
