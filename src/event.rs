//! Events for the main loop, from the terminal input thread, the PTY
//! sessions' threads, the hook socket and the background git reloads.

use crate::app::Loaded;
use crate::pane::PtyEvent;
use ratatui::crossterm::event::Event;

pub enum AppEvent {
    Term(Event),
    Pty(PtyEvent),
    /// A Claude Code hook reported on a session.
    Hook(crate::hook::HookEvent),
    /// A background reload of the repos finished.
    Reload(Loaded),
    /// Reading the terminal failed; the input thread has stopped.
    InputError(String),
}
