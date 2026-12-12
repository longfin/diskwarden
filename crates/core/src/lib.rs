//! diskwarden core: a resident disk-hygiene agent built on top of Mole (`mo`).
//!
//! One `tick` (fired by the OS scheduler):
//! 1. measure — free space, history, growth / time-to-full ([`disk`])
//! 2. trigger — only scan when space is low, filling fast, or daily ([`disk::should_scan`])
//! 3. scan    — `mo clean --dry-run`, never deletes ([`mole`])
//! 4. judge   — LLM verdict + hard-rule guards the LLM cannot override ([`judge`])
//! 5. propose — proposal + report + notification ([`warden`], [`report`])
//! 6. approve — re-scan, abort if the plan grew, then `mo clean` ([`Warden::execute`])
//!
//! Besides the all-or-nothing Mole plan, [`actions`] offers per-item,
//! tool-native commands from a fixed catalog ([`Warden::run_action`]).
//!
//! Each proposal also lists leftovers that coding agents produced, traced
//! through their session transcripts ([`agentfiles`]). Nothing in the approve
//! or action paths touches them; the review window can move one group to the
//! Trash on request ([`Warden::trash_agent_files`]).

pub mod actions;
pub mod agentfiles;
pub mod config;
pub mod disk;
pub mod judge;
pub mod mole;
pub mod notify;
pub mod probe;
pub mod report;
pub mod schedule;
pub mod util;
pub mod warden;
pub mod worktrees;

pub use config::Config;
pub use warden::{Proposal, ScanStage, Status, TickOutcome, Warden};
