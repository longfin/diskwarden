//! Configuration and filesystem locations.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const LABEL: &str = "dev.diskwarden";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Scan when free space drops below this.
    pub min_free_gb: f64,
    /// `auto_execute` only fires below this.
    pub critical_free_gb: f64,
    /// Scan when the disk is projected to be full within N days.
    pub days_to_full_trigger: f64,
    /// Also scan once a day regardless.
    pub daily_scan: bool,
    /// Never rescan more often than this.
    pub scan_cooldown_hours: f64,
    pub proposal_ttl_hours: f64,
    /// Abort execution if the re-scan plan grew beyond this ratio.
    pub max_plan_growth: f64,
    pub auto_execute: bool,
    /// Scheduler interval (re-run `install` after changing).
    pub interval_seconds: u64,
    pub notify: bool,
    pub llm: LlmConfig,
    pub worktrees: WorktreeConfig,
    pub agent_files: AgentFilesConfig,
}

/// Which agent leftovers ([`crate::agentfiles`]) a proposal lists for review.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentFilesConfig {
    pub enabled: bool,
    /// Hide groups smaller than this.
    pub min_mb: f64,
    /// Hide groups touched more recently than this: fresh output is likely still in use.
    pub min_idle_days: f64,
    pub max_groups: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    pub enabled: bool,
    /// Passed to `claude -p --model`.
    pub model: String,
    pub timeout_seconds: u64,
}

/// Git worktrees left behind by coding agents (see `worktrees`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreeConfig {
    pub enabled: bool,
    /// Where to look for repositories (`~` expands).
    pub roots: Vec<String>,
    /// How many directory levels below each root to look for repositories.
    pub search_depth: usize,
    /// A linked worktree counts as an agent's when its path contains one of these.
    pub patterns: Vec<String>,
    /// Untouched for at least this long before it is offered for removal.
    pub min_idle_days: f64,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            roots: vec!["~".into()],
            search_depth: 3,
            patterns: vec![
                "/.claude/worktrees/".into(),
                "/.codex/worktrees/".into(),
                "/.cursor/worktrees/".into(),
            ],
            min_idle_days: 3.0,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            min_free_gb: 30.0,
            critical_free_gb: 15.0,
            days_to_full_trigger: 7.0,
            daily_scan: true,
            scan_cooldown_hours: 6.0,
            proposal_ttl_hours: 24.0,
            max_plan_growth: 1.25,
            auto_execute: false,
            interval_seconds: 900,
            notify: true,
            llm: LlmConfig::default(),
            worktrees: WorktreeConfig::default(),
            agent_files: AgentFilesConfig::default(),
        }
    }
}

impl Default for AgentFilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_mb: 50.0,
            min_idle_days: 14.0,
            max_groups: 8,
        }
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: "haiku".into(),
            timeout_seconds: 120,
        }
    }
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// `$DISKWARDEN_CONFIG`, else `~/.config/diskwarden/config.toml`
/// (`%APPDATA%\diskwarden\config.toml` on Windows).
pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("DISKWARDEN_CONFIG") {
        return p.into();
    }
    if cfg!(windows) {
        dirs::config_dir()
            .unwrap_or_else(home)
            .join("diskwarden")
            .join("config.toml")
    } else {
        home().join(".config/diskwarden/config.toml")
    }
}

/// `$DISKWARDEN_STATE`, else `~/.local/state/diskwarden`
/// (`%LOCALAPPDATA%\diskwarden` on Windows).
pub fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("DISKWARDEN_STATE") {
        return p.into();
    }
    if cfg!(windows) {
        dirs::data_local_dir()
            .unwrap_or_else(home)
            .join("diskwarden")
    } else {
        home().join(".local/state/diskwarden")
    }
}

pub fn load(path: &Path) -> Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_keeps_defaults() {
        let c: Config = toml::from_str("min_free_gb = 50\n[llm]\nmodel = \"sonnet\"\n").unwrap();
        assert_eq!(c.min_free_gb, 50.0);
        assert_eq!(c.llm.model, "sonnet");
        assert_eq!(c.llm.timeout_seconds, 120);
        assert!(!c.auto_execute);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("auto_exec = true\n").is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../config.example.toml");
        toml::from_str::<Config>(text).unwrap();
    }
}
