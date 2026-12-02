//! Events for the main loop, from the terminal input thread, the PTY
//! sessions' threads and background git work (reloads, removals).

use crate::app::Loaded;
use crate::pane::PtyEvent;
use ratatui::crossterm::event::Event;
use std::path::PathBuf;

pub enum AppEvent {
    Term(Event),
    Pty(PtyEvent),
    /// A background reload of the repos finished.
    Reload(Loaded),
    /// Git finished removing the worktree at `path` (or failed to).
    Removed {
        path: PathBuf,
        result: anyhow::Result<()>,
    },
    /// Reading the terminal failed; the input thread has stopped.
    InputError(String),
}
