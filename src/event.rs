//! Events for the main loop, from the terminal input thread, the PTY
//! sessions' threads, the hook socket and background work (git reloads and
//! removals, PR/MR reads).

use crate::app::{Loaded, PrsRead};
use crate::pane::PtyEvent;
use ratatui::crossterm::event::Event;
use std::path::PathBuf;

pub enum AppEvent {
    Term(Event),
    Pty(PtyEvent),
    /// A Claude Code hook reported on a session.
    Hook(crate::hook::HookEvent),
    /// A background reload of the repos finished.
    Reload(Loaded),
    /// A background read of the repos' PRs/MRs finished.
    Prs(PrsRead),
    /// Git finished removing the worktree at `path` (or failed to).
    Removed {
        path: PathBuf,
        result: anyhow::Result<()>,
    },
    /// Reading the terminal failed; the input thread has stopped.
    InputError(String),
}
