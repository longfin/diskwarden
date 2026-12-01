use std::io::{BufRead, Write};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use diskwarden_core::actions::{self, Risk, display};
use diskwarden_core::agentfiles;
use diskwarden_core::judge::Verdict;
use diskwarden_core::util::{gb, size};
use diskwarden_core::{Status, TickOutcome, Warden, config, report, schedule};

#[cfg(feature = "gui")]
mod tray;
#[cfg(feature = "gui")]
mod ui;

#[derive(Parser)]
#[command(
    name = "diskwarden",
    version,
    about = "Resident disk-hygiene agent on top of Mole"
)]
struct Cli {
    /// Without one: inside diskwarden.app, start the tray (or open the review
    /// window if the tray is already running); otherwise print help.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// One measure → trigger → scan → judge → propose cycle (what the scheduler runs)
    Tick {
        /// Scan regardless of triggers (still never deletes)
        #[arg(long)]
        force: bool,
    },
    /// Disk, scheduler and recent proposals
    Status,
    /// Print a proposal (default: latest)
    Show {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// List per-item actions for a proposal (default: latest)
    Actions {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Run one per-item action: shows its preview, asks, then runs it
    Run {
        /// Action id (see `diskwarden actions`)
        action: String,
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// Re-verify the whole Mole plan and run `mo clean`
    Approve {
        #[arg(default_value = "latest")]
        id: String,
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// Discard a proposal
    Reject {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Git worktrees left by coding agents (Claude Code, Codex, Cursor)
    Worktrees {
        /// Remove every one whose removal loses nothing (asks first)
        #[arg(long)]
        clean: bool,
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// List leftovers coding agents produced, traced through their session transcripts (never deletes)
    AgentFiles {
        /// Hide groups smaller than this
        #[arg(long, default_value_t = 1.0)]
        min_mb: f64,
        /// Hide groups touched more recently than this
        #[arg(long, default_value_t = 0.0)]
        min_idle_days: f64,
        /// Show at most this many groups
        #[arg(long, default_value_t = 40)]
        top: usize,
        /// Print the full report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Register `tick` (and the tray at login) with the OS scheduler
    Install,
    /// Remove the scheduler entries
    Uninstall,
    /// Menu-bar / system-tray app: clickable notifications that open the review window
    #[cfg(feature = "gui")]
    Tray,
    /// Review window for a proposal: per-item run buttons and whole-plan approval
    #[cfg(feature = "gui")]
    Ui {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Post a clickable notification and wait for the click (spawned by
    /// other commands; see `post_clickable`)
    #[cfg(all(feature = "gui", target_os = "macos"))]
    #[command(hide = true)]
    Notify {
        title: String,
        body: String,
        /// Proposal to open on click (default: the pending or latest one)
        #[arg(long)]
        open: Option<String>,
    },
}

fn main() -> Result<()> {
    #[cfg(feature = "gui")]
    if in_app_bundle() {
        // Finder starts apps with a bare PATH (no Homebrew), and every review
        // window and action this process spawns inherits it.
        let path = std::env::var("PATH").unwrap_or_default();
        let path = diskwarden_core::util::path_with_tool_dirs(&path);
        // SAFETY: first thing in main, before any other thread exists.
        unsafe { std::env::set_var("PATH", path) };
    }
    let cli = Cli::parse();
    #[cfg(all(feature = "gui", target_os = "macos"))]
    if !matches!(cli.cmd, Some(Cmd::Notify { .. })) {
        diskwarden_core::notify::set_handler(post_clickable);
    }
    let s = Warden::from_env()?;
    let Some(cmd) = cli.cmd else {
        return launched_without_command(s);
    };
    match cmd {
        Cmd::Tick { force } => match s.tick(force)? {
            TickOutcome::Quiet => {}
            TickOutcome::Proposed(p) => print!("{}", report::markdown(&p, &s.actions_for(&p))),
            TickOutcome::AutoExecuted(p) => {
                println!("auto-executed {} ({})", p.id, p.status.as_str())
            }
        },
        Cmd::Status => status(&s),
        Cmd::Show { id } => {
            let p = s.get(&id)?;
            print!("{}", report::markdown(&p, &s.actions_for(&p)));
        }
        Cmd::Actions { id } => {
            let p = s.get(&id)?;
            let ms = s.actions_for(&p);
            if ms.is_empty() {
                println!("no per-item actions for {}", p.id);
            }
            for m in ms {
                let a = m.action;
                println!(
                    "{:<26} [{}{}] {}\n{:<26}   $ {}\n{:<26}   {}",
                    a.id,
                    if a.risk == Risk::Safe {
                        "safe"
                    } else {
                        "caution"
                    },
                    if a.interactive { ", terminal" } else { "" },
                    a.title,
                    "",
                    display(a.run),
                    "",
                    report::basis(&m)
                );
            }
        }
        Cmd::Run { action, yes } => run_action(&s, &action, yes)?,
        Cmd::Approve { id, yes } => {
            let mut p = s.get(&id)?;
            if p.status != Status::Pending {
                bail!("proposal {} is {}, not pending", p.id, p.status.as_str());
            }
            print!("{}", report::markdown(&p, &s.actions_for(&p)));
            if p.judgment.verdict == Verdict::Hold {
                println!("\n⚠ 판단 결과가 hold입니다. 위험 항목을 확인하세요.");
            }
            if !yes && !confirm("이 계획대로 mo clean 을 실행할까요? [y/N] ")? {
                bail!("cancelled");
            }
            if !s.execute(&mut p, "user")? {
                std::process::exit(1);
            }
            println!("done: freed {}", gb(p.freed_bytes.unwrap_or(0) as f64));
        }
        Cmd::Reject { id } => {
            let mut p = s.get(&id)?;
            s.reject(&mut p)?;
        }
        Cmd::Worktrees { clean, yes } => worktrees(&s, clean, yes)?,
        Cmd::AgentFiles {
            min_mb,
            min_idle_days,
            top,
            json,
        } => agent_files(min_mb, min_idle_days, top, json)?,
        Cmd::Install => {
            for at in schedule::install(&s.cfg, &s.state, cfg!(feature = "gui"))? {
                println!("installed {at}");
            }
        }
        Cmd::Uninstall => {
            schedule::uninstall()?;
            println!("uninstalled");
        }
        #[cfg(feature = "gui")]
        Cmd::Tray => tray::run(s)?,
        #[cfg(feature = "gui")]
        Cmd::Ui { id } => ui::run(s, &id)?,
        #[cfg(all(feature = "gui", target_os = "macos"))]
        Cmd::Notify { title, body, open } => {
            if tray::wait_for_click(&title, &body) {
                let id = open.or_else(|| {
                    s.pending()
                        .or_else(|| s.all().into_iter().next())
                        .map(|p| p.id)
                });
                if let Some(id) = id {
                    ui::run(s, &id)?;
                }
            }
        }
    }
    Ok(())
}

/// Double-clicking diskwarden.app (or `open -a diskwarden`) runs the binary
/// with no arguments.
fn launched_without_command(s: Warden) -> Result<()> {
    #[cfg(feature = "gui")]
    if in_app_bundle() {
        if !s.tray_running() {
            return tray::run(s);
        }
        // Already in the menu bar: show what it has instead.
        return match s.pending().or_else(|| s.all().into_iter().next()) {
            Some(p) => ui::run(s, &p.id),
            None => Ok(()),
        };
    }
    let _ = s;
    use clap::CommandFactory;
    Cli::command().print_help()?;
    Ok(())
}

/// Notification handler: `osascript` notifications open Script Editor when
/// clicked, so post ours from a detached `diskwarden notify`, which waits for
/// the click (the caller, e.g. a scheduled `tick`, must not) and then opens
/// the review window.
#[cfg(all(feature = "gui", target_os = "macos"))]
fn post_clickable(title: &str, body: &str, open: Option<&str>) {
    use std::process::{Command, Stdio};
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut c = Command::new(exe);
        c.args(["notify", title, body]);
        if let Some(id) = open {
            c.args(["--open", id]);
        }
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    });
    if spawned.is_err() {
        diskwarden_core::notify::plain(title, body);
    }
}

/// Running from `diskwarden.app/Contents/MacOS/`.
#[cfg(feature = "gui")]
fn in_app_bundle() -> bool {
    std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
}

fn run_action(s: &Warden, id: &str, yes: bool) -> Result<()> {
    let a = actions::find(id)
        .with_context(|| format!("unknown action: {id} (see `diskwarden actions`)"))?;
    if !actions::tool_available(a.tool) {
        bail!("{} is not installed", a.tool);
    }
    println!(
        "▶ {} [{}]",
        a.title,
        if a.risk == Risk::Safe {
            "safe"
        } else {
            "caution"
        }
    );
    if !a.note.is_empty() {
        println!("  {}", a.note);
    }
    if !a.preview.is_empty() {
        println!("\n$ {}", display(a.preview));
        if let Some(mut c) = actions::command(a.preview) {
            let _ = c.status();
        }
    }
    println!("\n$ {}", display(a.run));
    if !yes && !confirm("실행할까요? [y/N] ")? {
        bail!("cancelled");
    }
    // Record against the open proposal so its review window drops the item.
    let open = s.pending().map(|p| p.id);
    let r = s.run_action(a, true, open.as_deref())?;
    println!("\n→ exit {:?} · 확보 {}", r.exit, gb(r.freed_bytes as f64));
    if r.exit != Some(0) {
        std::process::exit(1);
    }
    Ok(())
}

fn worktrees(s: &Warden, clean: bool, yes: bool) -> Result<()> {
    let min = s.cfg.worktrees.min_idle_days;
    let all = s.worktrees();
    let (safe, held): (Vec<_>, Vec<_>) = all.iter().partition(|w| w.blockers(min).is_empty());
    let sum = |v: &[&diskwarden_core::worktrees::Worktree]| {
        gb(v.iter().map(|w| w.bytes as f64).fold(0.0, |a, b| a + b))
    };
    println!("지워도 잃을 게 없는 것 {}개 · {}", safe.len(), sum(&safe));
    for w in &safe {
        println!(
            "  {:>9}  {:<11} {}",
            gb(w.bytes as f64),
            w.agent,
            w.path.display()
        );
    }
    println!("보류 {}개 · {}", held.len(), sum(&held));
    for w in &held {
        println!(
            "  {:>9}  {:<11} {}  — {}",
            gb(w.bytes as f64),
            w.agent,
            w.path.display(),
            w.blockers(min).join(", ")
        );
    }
    if !clean || safe.is_empty() {
        if !safe.is_empty() {
            println!(
                "\n삭제: diskwarden worktrees --clean  (git worktree remove, 강제 옵션 없음 · 브랜치는 유지)"
            );
        }
        return Ok(());
    }
    if !yes && !confirm(&format!("{}개를 삭제할까요? [y/N] ", safe.len()))? {
        bail!("cancelled");
    }
    let open = s.pending().map(|p| p.id);
    let mut total = 0;
    for w in safe {
        match s.remove_worktree(w, open.as_deref()) {
            Ok(b) => {
                total += b;
                println!("  ✓ {}", w.path.display());
            }
            Err(e) => println!("  - 남김 {e:#}"),
        }
    }
    println!("확보 {}", gb(total as f64));
    Ok(())
}

fn agent_files(min_mb: f64, min_idle_days: f64, top: usize, json: bool) -> Result<()> {
    let r = agentfiles::scan_local()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(());
    }
    println!(
        "에이전트 산출물 후보: {} · 파일 {}개 · 프로젝트 {}곳",
        size(r.bytes as f64),
        r.files,
        r.projects
    );
    println!(
        "근거: 세션 기록 {}개 ({}) · {}\n",
        r.transcripts,
        size(r.transcript_bytes as f64),
        agentfiles::transcripts_root().display()
    );
    let notes = r.notes.clone();
    let l = r.review(min_mb, min_idle_days, top);
    for g in &l.groups {
        println!(
            "{:>9}  {}\n{:>9}  파일 {}개 · 기록 확인 {} / 세션 중 수정 추정 {} · {}일 전 수정",
            size(g.bytes as f64),
            g.label(),
            "",
            g.files,
            g.written,
            g.during_session,
            g.idle_days
        );
    }
    if l.more > 0 {
        println!("… 외 {}개 그룹 (--top 으로 더 보기)", l.more);
    }
    for n in &notes {
        println!("note: {n}");
    }
    println!("\n목록만 보여줍니다. 아무것도 삭제하지 않습니다.");
    Ok(())
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("y"))
}

fn status(s: &Warden) {
    let root = diskwarden_core::disk::root();
    match diskwarden_core::disk::usage(&root) {
        Ok((free, total)) => println!("free {} / {} ({root})", gb(free as f64), gb(total as f64)),
        Err(e) => println!("free: unknown ({e})"),
    }
    match s.trend() {
        Some(g) => println!(
            "trend: {}GB/day{}",
            g.consumed_per_day_gb,
            g.days_to_full
                .map(|d| format!(", full in ~{d} days"))
                .unwrap_or_default()
        ),
        None => println!("trend: n/a (need >1h of samples)"),
    }
    println!(
        "scheduler: {} · tray: {} · state: {} · config: {}",
        if schedule::installed() {
            "installed"
        } else {
            "not installed"
        },
        if s.tray_running() {
            "running"
        } else {
            "not running"
        },
        s.state.display(),
        config::config_path().display()
    );
    for p in s.all().iter().take(10) {
        let freed = p
            .freed_bytes
            .map(|b| format!(" freed={}", gb(b as f64)))
            .unwrap_or_default();
        println!(
            "  {}  {:8} plan={}  verdict={}({}){freed}",
            p.id,
            p.status.as_str(),
            gb(p.digest.potential_bytes),
            diskwarden_core::warden::verdict_str(p.judgment.verdict),
            p.judgment.engine
        );
    }
}
