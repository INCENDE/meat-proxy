//! Events for the main loop, from the terminal input thread and from the
//! PTY sessions' threads.

use crate::pane::PtyEvent;
use ratatui::crossterm::event::Event;

pub enum AppEvent {
    Term(Event),
    Pty(PtyEvent),
    /// Reading the terminal failed; the input thread has stopped.
    InputError(String),
}
