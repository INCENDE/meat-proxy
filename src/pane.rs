//! Claude sessions running in pseudo-terminals inside the app.
//!
//! Each session has three threads: a reader that feeds the child's output to
//! a `vt100` parser (and answers its terminal queries), a writer that sends
//! our input to the child, and a waiter that reports the child's exit. The
//! main thread draws from the shared parser.

use crate::event::AppEvent;
use crate::hook::HookKind;
use crate::keys;
use portable_pty::CommandBuilder;
use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tui_term::vt100;

pub type SessionId = u64;

pub enum PtyEvent {
    /// New output was parsed. At most one is in flight per session: the
    /// receiver calls `clear_wake` before drawing.
    Output(SessionId),
    Exited(SessionId, ExitInfo),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExitInfo {
    pub code: u32,
    pub signal: Option<String>,
    pub success: bool,
}

impl From<portable_pty::ExitStatus> for ExitInfo {
    fn from(st: portable_pty::ExitStatus) -> Self {
        ExitInfo {
            code: st.exit_code(),
            signal: st.signal().map(signal_name),
            success: st.success(),
        }
    }
}

/// portable-pty names signals with `strsignal`, which on recent macOS
/// appends the number ("Hangup: 1"); keep just the name, except for an
/// unknown signal, where the number is all there is.
fn signal_name(desc: &str) -> String {
    match desc.rsplit_once(": ") {
        Some((name, num))
            if !name.starts_with("Unknown")
                && !num.is_empty()
                && num.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name.into()
        }
        _ => desc.into(),
    }
}

impl ExitInfo {
    /// The signal is checked first: portable-pty reports code 1 for a
    /// signal death.
    pub fn describe(&self) -> String {
        match &self.signal {
            Some(sig) => format!("stopped ({sig})"),
            None if self.success => "exited".into(),
            None => format!("exited with code {}", self.code),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum State {
    Running,
    /// Hung up, waiting for the child to exit.
    Stopping,
    Exited(ExitInfo),
}

/// What Claude is doing, read from its screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    /// At its prompt.
    #[default]
    Idle,
    /// Working on a turn: its status line offers "esc to interrupt", or
    /// its window title starts with a spinner.
    Busy,
    /// Asking a question, such as a permission prompt.
    Waiting,
}

/// How Claude's last turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// It ended on an API error.
    Error,
}

/// A change of `Activity` worth telling the user about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Started,
    Finished(Outcome),
    Waiting,
}

/// How long the screen must stop looking busy before a turn counts as
/// finished. A redraw read half-way can briefly lose the status line.
pub const SETTLE: Duration = Duration::from_millis(800);

/// Busy frames this long after an Ask hook mean no dialog is open: another
/// hook allowed the call, or the user answered before the hook arrived.
pub const ASK_GRACE: Duration = Duration::from_millis(300);

/// How long a hook and the screen each wait for the other to agree.
pub const HOOK_GRACE: Duration = Duration::from_secs(3);

/// Lines of history kept per session for scrolling back.
pub const SCROLLBACK: usize = 10_000;

/// What one look at the screen showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scan {
    pub activity: Activity,
    /// An API error is shown near the bottom of the screen.
    pub error: bool,
}

/// Read Claude's state off the live screen (not the scrolled-back view).
pub fn scan(parser: &mut Parser) -> Scan {
    let spinner_title = parser
        .callbacks()
        .title
        .as_deref()
        .and_then(|t| t.chars().next())
        .is_some_and(|c| ('\u{2800}'..='\u{28FF}').contains(&c) && c != '\u{2800}');
    let screen = parser.screen_mut();
    let offset = screen.scrollback();
    screen.set_scrollback(0);
    let (_, cols) = screen.size();
    let rows: Vec<String> = screen.rows(0, cols).collect();
    screen.set_scrollback(offset);

    let busy = spinner_title
        || rows
            .iter()
            .any(|r| r.to_lowercase().contains("esc to interrupt"));
    let question = rows.iter().any(|r| r.contains("Do you want"))
        && rows.iter().any(|r| r.trim_start().starts_with("❯ 1."));
    // The dialog a session in a repository not yet trusted opens with.
    let trust = rows
        .iter()
        .any(|r| r.contains("I trust this folder") || r.contains("Do you trust the files"));
    let asking = question || trust;
    let activity = if busy {
        Activity::Busy
    } else if asking {
        Activity::Waiting
    } else {
        Activity::Idle
    };
    // Only the turn's end counts, just above the prompt: the last lines
    // with something on them (Claude's output need not reach the bottom).
    let error = rows
        .iter()
        .rev()
        .filter(|r| !r.trim().is_empty())
        .take(15)
        .any(|r| r.contains("API Error"));
    Scan { activity, error }
}

/// Largest OSC 52 payload forwarded to the outer terminal.
const CLIPBOARD_MAX: usize = 1 << 20;

/// What the child asked of its terminal beyond drawing: replies to
/// queries, the title, bells, and modes vt100 doesn't track.
#[derive(Default)]
pub struct Hooks {
    /// Bytes to write back to the child (DSR/DA replies).
    pub replies: Vec<u8>,
    /// OSC 0/2 window title.
    pub title: Option<String>,
    /// BEL, OSC 9, OSC 99 or OSC 777;notify since last taken.
    pub bell: bool,
    /// Synchronized output (DECSET 2026) on since this instant.
    pub sync_since: Option<Instant>,
    /// Focus in/out reports (DECSET 1004) requested.
    pub focus_reporting: bool,
    /// The last OSC 52 clipboard write (base64), not yet forwarded.
    pub clipboard: Option<Vec<u8>>,
}

impl vt100::Callbacks for Hooks {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        if data.len() <= CLIPBOARD_MAX {
            self.clipboard = Some(data.to_vec());
        }
    }

    // vt100 calls this once per parameter it doesn't know, each time with
    // the full parameter list, so everything here must be idempotent.
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, i2, c) {
            (None, None, 'n') if first == 6 => {
                let (row, col) = screen.cursor_position();
                self.replies
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            (None, None, 'n') if first == 5 => self.replies.extend(b"\x1b[0n"),
            (None, None, 'c') if first == 0 => self.replies.extend(b"\x1b[?62;22c"),
            (Some(b'>'), None, 'c') => self.replies.extend(b"\x1b[>0;0;0c"),
            (Some(b'?'), None, 'h' | 'l') => {
                let on = c == 'h';
                for p in params {
                    match p.first() {
                        Some(2026) => {
                            self.sync_since = if on {
                                self.sync_since.or(Some(Instant::now()))
                            } else {
                                None
                            }
                        }
                        Some(1004) => self.focus_reporting = on,
                        _ => {}
                    }
                }
            }
            // Deliberately unanswered: `CSI ? u` (the kitty keyboard query).
            // Apps follow it with DA1 as a sentinel and, getting no `?u`
            // reply, stay on legacy keys, which is what `keys` produces.
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params.first() {
            Some(&b"9") | Some(&b"99") => self.bell = true,
            Some(&b"777") if params.get(1) == Some(&&b"notify"[..]) => self.bell = true,
            _ => {}
        }
    }
}

pub type Parser = vt100::Parser<Hooks>;

const IDLE_SCAN: Scan = Scan {
    activity: Activity::Idle,
    error: false,
};

pub struct PaneSession {
    pub id: SessionId,
    pub path: PathBuf,
    pub parser: Arc<Mutex<Parser>>,
    /// To the writer thread. An empty message closes it (see `Drop`).
    input: Option<mpsc::Sender<Vec<u8>>>,
    /// The writer thread has ended and closed its fd.
    #[cfg_attr(not(test), allow(dead_code))]
    writer_done: Arc<AtomicBool>,
    /// An `Output` event is in flight.
    wake: Arc<AtomicBool>,
    /// The wait thread has reaped the child.
    reaped: Arc<AtomicBool>,
    /// `None` for test fakes.
    pty: Option<PtyHandles>,
    pub state: State,
    /// Remove the session from the app once its `Exited` event arrives.
    pub close_on_exit: bool,
    /// Rows, cols last applied.
    pub size: (u16, u16),
    /// Wants the user's attention (rang the bell, asked a question, or
    /// started unseen).
    pub attention: bool,
    /// What Claude is doing, as last settled from its screen.
    pub activity: Activity,
    /// What the latest scan showed, and since when it has shown it.
    seen: (Scan, Instant),
    /// How the last turn ended; `None` before the first one.
    pub last_turn: Option<Outcome>,
    /// `last_turn` happened while the user was looking elsewhere.
    pub unseen: bool,
    /// The error kind a StopFailure hook reported for the last turn.
    pub last_error: Option<String>,
    hooks: HookTrack,
}

/// What the session's Claude Code hooks (see `hook`) have said.
#[derive(Default)]
struct HookTrack {
    /// Any hook event arrived for this process.
    live: bool,
    /// When the last Prompt, Ask, Stop or StopFailure was applied.
    last_at: Option<Instant>,
    /// The current Waiting came from a hook.
    ask: bool,
    /// Busy frames overruled the last hook, an Ask.
    overruled: bool,
    /// The screen agreed with `activity` after `last_at` (see
    /// `screen_agrees`).
    confirmed: bool,
    /// The last key or paste that can answer a question (see
    /// `App::on_key_pane`).
    input_at: Option<Instant>,
}

struct PtyHandles {
    master: Box<dyn portable_pty::MasterPty + Send>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl PaneSession {
    /// Start `cmd` in a new PTY of `size` (rows, cols). Output and exit are
    /// reported on `tx`.
    #[cfg(unix)]
    pub fn spawn(
        id: SessionId,
        path: PathBuf,
        cmd: CommandBuilder,
        size: (u16, u16),
        tx: mpsc::Sender<AppEvent>,
    ) -> anyhow::Result<Self> {
        use portable_pty::{PtySize, native_pty_system};
        use std::io::{Read, Write};
        use std::thread;

        let (rows, cols) = size;
        let pair = native_pty_system().openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut child = pair.slave.spawn_command(cmd)?;
        // Without this the reader never sees EOF when the child exits.
        drop(pair.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            rows,
            cols,
            SCROLLBACK,
            Hooks::default(),
        )));
        let wake = Arc::new(AtomicBool::new(false));
        let reaped = Arc::new(AtomicBool::new(false));

        // Writer: our own dup of the master fd, never `take_writer()`,
        // whose drop types "\n" + EOF into the child.
        let mut writer = dup_master(&*pair.master)?;
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let writer_done = Arc::new(AtomicBool::new(false));
        {
            let done = writer_done.clone();
            thread::spawn(move || {
                // The reader thread holds a sender too (for replies), so
                // the channel never closes by itself: an empty message
                // from `Drop` ends this thread.
                while let Ok(bytes) = in_rx.recv() {
                    if bytes.is_empty()
                        || writer
                            .write_all(&bytes)
                            .and_then(|_| writer.flush())
                            .is_err()
                    {
                        break;
                    }
                }
                drop(writer);
                done.store(true, SeqCst);
            });
        }

        let mut reader = pair.master.try_clone_reader()?;
        {
            let (parser, wake, tx, replies) =
                (parser.clone(), wake.clone(), tx.clone(), in_tx.clone());
            thread::spawn(move || {
                let mut buf = vec![0u8; 1 << 16];
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let out = {
                        let mut p = lock(&parser);
                        p.process(&buf[..n]);
                        std::mem::take(&mut p.callbacks_mut().replies)
                    };
                    if !out.is_empty() {
                        let _ = replies.send(out);
                    }
                    if !wake.swap(true, SeqCst)
                        && tx.send(AppEvent::Pty(PtyEvent::Output(id))).is_err()
                    {
                        break;
                    }
                }
            });
        }

        let killer = child.clone_killer();
        {
            let reaped = reaped.clone();
            thread::spawn(move || {
                let info = match child.wait() {
                    Ok(st) => st.into(),
                    Err(_) => ExitInfo {
                        code: 1,
                        signal: None,
                        success: false,
                    },
                };
                reaped.store(true, SeqCst);
                let _ = tx.send(AppEvent::Pty(PtyEvent::Exited(id, info)));
            });
        }

        Ok(PaneSession {
            id,
            path,
            parser,
            input: Some(in_tx),
            writer_done,
            wake,
            reaped,
            pty: Some(PtyHandles {
                master: pair.master,
                killer,
            }),
            state: State::Running,
            close_on_exit: false,
            size,
            attention: false,
            activity: Activity::Idle,
            seen: (IDLE_SCAN, Instant::now()),
            last_turn: None,
            unseen: false,
            last_error: None,
            hooks: HookTrack::default(),
        })
    }

    #[cfg(not(unix))]
    pub fn spawn(
        _id: SessionId,
        _path: PathBuf,
        _cmd: CommandBuilder,
        _size: (u16, u16),
        _tx: mpsc::Sender<AppEvent>,
    ) -> anyhow::Result<Self> {
        anyhow::bail!("the Claude pane needs a Unix system")
    }

    /// A session with no process: what's sent arrives on the receiver.
    #[cfg(test)]
    pub fn fake(id: SessionId, path: PathBuf) -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let session = PaneSession {
            id,
            path,
            parser: Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
                24,
                80,
                SCROLLBACK,
                Hooks::default(),
            ))),
            input: Some(tx),
            writer_done: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(AtomicBool::new(false)),
            reaped: Arc::new(AtomicBool::new(false)),
            pty: None,
            state: State::Running,
            close_on_exit: false,
            size: (24, 80),
            attention: false,
            activity: Activity::Idle,
            seen: (IDLE_SCAN, Instant::now()),
            last_turn: None,
            unseen: false,
            last_error: None,
            hooks: HookTrack::default(),
        };
        (session, rx)
    }

    pub fn lock(&self) -> MutexGuard<'_, Parser> {
        lock(&self.parser)
    }

    /// Queue bytes for the child. Does nothing unless it's running.
    pub fn send(&self, bytes: Vec<u8>) {
        if self.is_running()
            && !bytes.is_empty()
            && let Some(input) = &self.input
        {
            let _ = input.send(bytes);
        }
    }

    pub fn paste(&self, text: &str) {
        let bracketed = self.lock().screen().bracketed_paste();
        self.send(keys::paste_bytes(text, bracketed));
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if let Some(pty) = &self.pty {
            let _ = pty.master.resize(portable_pty::PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        self.lock().screen_mut().set_size(rows, cols);
        self.size = (rows, cols);
    }

    /// Send SIGHUP, the way closing a terminal window does. Only while the
    /// child is running and unreaped, so a reused pid is never signalled.
    pub fn hangup(&mut self) {
        if self.state != State::Running || self.reaped.load(SeqCst) {
            return;
        }
        if let Some(pty) = &mut self.pty {
            let _ = pty.killer.kill();
        }
        self.state = State::Stopping;
    }

    pub fn is_running(&self) -> bool {
        self.state == State::Running
    }

    /// Running and busy with a turn.
    pub fn working(&self) -> bool {
        self.is_running() && self.activity == Activity::Busy
    }

    /// Look at the screen after new output. A frame still being drawn
    /// (synchronized output) is skipped: its end sends more output.
    pub fn observe(&mut self, now: Instant) {
        let scan = {
            let mut p = self.lock();
            if p.callbacks().sync_since.is_some() {
                return;
            }
            scan(&mut p)
        };
        if scan.activity != self.seen.0.activity {
            self.seen = (scan, now);
        } else {
            self.seen.0.error = scan.error;
        }
    }

    /// Hooks have reported on this process.
    pub fn hooks_live(&self) -> bool {
        self.hooks.live
    }

    /// The screen has agreed with what the last hook said (always true
    /// without hooks).
    pub fn hooks_confirmed(&self) -> bool {
        !self.hooks.live || self.hooks.last_at.is_none() || self.hooks.confirmed
    }

    /// A key or paste that can answer a question reached Claude.
    pub fn note_input(&mut self, now: Instant) {
        self.hooks.input_at = Some(now);
    }

    /// The screen has shown `activity` without a break for `SETTLE` since
    /// the later of when it started showing it and the last hook.
    fn screen_agrees(&self, now: Instant) -> bool {
        let (scan, since) = self.seen;
        let from = self.hooks.last_at.map_or(since, |t| since.max(t));
        scan.activity == self.activity && now.saturating_duration_since(from) >= SETTLE
    }

    /// Apply a hook's report: a turn starts, asks something or ends at
    /// once. `detail` is a StopFailure's error kind. Returns the change, if
    /// it's one to report.
    pub fn on_hook(&mut self, kind: HookKind, detail: &str, now: Instant) -> Option<Change> {
        if !self.is_running() {
            return None;
        }
        self.hooks.live = true;
        if kind == HookKind::SessionStart {
            return None;
        }
        self.hooks.last_at = Some(now);
        self.hooks.confirmed = false;
        self.hooks.overruled = false;
        self.hooks.ask = kind == HookKind::Ask;
        let prev = self.activity;
        match kind {
            HookKind::Prompt if prev != Activity::Busy => {
                self.activity = Activity::Busy;
                self.last_turn = None;
                self.unseen = false;
                self.attention = false;
                self.last_error = None;
                Some(Change::Started)
            }
            HookKind::Ask if prev != Activity::Waiting => {
                self.activity = Activity::Waiting;
                Some(Change::Waiting)
            }
            HookKind::Stop if prev != Activity::Idle => {
                self.activity = Activity::Idle;
                self.last_turn = Some(Outcome::Done);
                self.attention = false;
                Some(Change::Finished(Outcome::Done))
            }
            // Also corrects a turn already counted as done.
            HookKind::StopFailure
                if !(prev == Activity::Idle && self.last_turn == Some(Outcome::Error)) =>
            {
                self.activity = Activity::Idle;
                self.last_turn = Some(Outcome::Error);
                self.last_error = (!detail.is_empty()).then(|| detail.to_string());
                self.attention = false;
                Some(Change::Finished(Outcome::Error))
            }
            _ => None,
        }
    }

    /// Bring `activity` up to what the screen has shown. Without hooks,
    /// Busy counts at once; leaving Busy for the prompt only once it has
    /// held for `SETTLE`. With hooks, see `settle_with_hooks`. Returns the
    /// change, if it's one to report.
    pub fn settle(&mut self, now: Instant) -> Option<Change> {
        let (scan, since) = self.seen;
        let prev = self.activity;
        if !self.is_running() {
            return None;
        }
        if self.hooks.live {
            return self.settle_with_hooks(now);
        }
        if scan.activity == prev {
            return None;
        }
        if prev == Activity::Busy
            && scan.activity == Activity::Idle
            && now.duration_since(since) < SETTLE
        {
            return None;
        }
        self.screen_change(prev, scan)
    }

    /// `settle` while hooks report. Hooks lead; the screen confirms them,
    /// overrules an Ask that busy frames contradict, wins after
    /// `HOOK_GRACE` when it never agreed, and covers what hooks don't
    /// report (an Esc interrupt, a cancelled question, compaction).
    /// Anything it showed before the last hook is old news.
    fn settle_with_hooks(&mut self, now: Instant) -> Option<Change> {
        let (scan, since) = self.seen;
        let prev = self.activity;
        let last_at = self.hooks.last_at;
        if scan.activity == prev {
            if self.screen_agrees(now) {
                self.hooks.confirmed = true;
            }
            return None;
        }
        // An Ask is wrong if Claude starts drawing busy frames well after
        // it (the user answered first, or another hook allowed it). A
        // spinner that never stopped proves nothing: another slow hook may
        // still run before the dialog shows.
        if prev == Activity::Waiting
            && self.hooks.ask
            && scan.activity == Activity::Busy
            && last_at.is_some_and(|t| since > t + ASK_GRACE)
        {
            self.activity = Activity::Busy;
            self.attention = false;
            self.hooks.ask = false;
            self.hooks.overruled = true;
            self.hooks.confirmed = true;
            return None;
        }
        // A hook's claim the screen never confirmed gives way, silently;
        // only a question on the screen is still reported.
        if !self.hooks.confirmed
            && prev != Activity::Waiting
            && last_at.is_some_and(|t| now.saturating_duration_since(t) >= HOOK_GRACE)
        {
            self.activity = scan.activity;
            self.hooks.ask = false;
            self.hooks.confirmed = true;
            return match scan.activity {
                Activity::Busy => {
                    self.last_turn = None;
                    self.unseen = false;
                    self.attention = false;
                    None
                }
                Activity::Waiting => Some(Change::Waiting),
                Activity::Idle => None,
            };
        }
        // A change the screen shows, timed from when it began or from the
        // last answer key, whichever is later.
        let input_at = self.hooks.input_at;
        let fresh = input_at.map_or(since, |i| since.max(i));
        if last_at.is_some_and(|t| fresh < t) {
            return None;
        }
        let answered = input_at.is_some_and(|i| last_at.is_none_or(|t| i > t));
        // A hook's question ends only with an answer: a dialog the scan
        // doesn't recognise reads as the prompt.
        if prev == Activity::Waiting
            && self.hooks.ask
            && scan.activity == Activity::Idle
            && !answered
        {
            return None;
        }
        let hold = match (prev, scan.activity) {
            (_, Activity::Waiting) => Duration::ZERO,
            // The Stop hook should have come.
            (Activity::Busy, Activity::Idle) if !answered => HOOK_GRACE,
            // A turn starting, an Esc interrupt, a cancelled question.
            _ => SETTLE,
        };
        if now.saturating_duration_since(fresh) < hold {
            return None;
        }
        self.hooks.ask = false;
        self.hooks.confirmed = true;
        // After an overruled Ask, the prompt without an answer may be that
        // question after all: not a finished turn.
        if self.hooks.overruled
            && !answered
            && (prev, scan.activity) == (Activity::Busy, Activity::Idle)
        {
            self.activity = Activity::Idle;
            return None;
        }
        self.screen_change(prev, scan)
    }

    /// Take the activity the screen shows, coming from `prev`.
    fn screen_change(&mut self, prev: Activity, scan: Scan) -> Option<Change> {
        self.activity = scan.activity;
        match (prev, scan.activity) {
            (_, Activity::Busy) => {
                self.last_turn = None;
                self.last_error = None;
                self.unseen = false;
                self.attention = false;
                Some(Change::Started)
            }
            (_, Activity::Waiting) => Some(Change::Waiting),
            (Activity::Busy, Activity::Idle) => {
                let outcome = if scan.error {
                    Outcome::Error
                } else {
                    Outcome::Done
                };
                self.last_turn = Some(outcome);
                // Claude rings as a turn ends, before it has settled:
                // the finished turn says more than that bell.
                self.attention = false;
                Some(Change::Finished(outcome))
            }
            // A question answered with Esc.
            _ => {
                self.attention = false;
                None
            }
        }
    }

    /// Whether Claude scrolls its own view. Its fullscreen renderer draws on
    /// the alternate screen, which keeps no history here, so scrolling has
    /// to be asked of Claude.
    pub fn scrolls_itself(&self) -> bool {
        self.is_running() && self.lock().screen().alternate_screen()
    }

    /// Whether Claude reads the mouse (its fullscreen renderer does): then
    /// mouse events over the pane are Claude's, as in a terminal of its own.
    pub fn reads_mouse(&self) -> bool {
        self.is_running()
            && self.lock().screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
    }

    /// Pass a mouse event at the pane's 0-based cell (`col`, `row`) to
    /// Claude, if the kind of reporting it asked for includes it.
    pub fn send_mouse(&self, event: &MouseEvent, col: u16, row: u16) {
        use vt100::MouseProtocolMode as Mode;
        let (mode, encoding) = {
            let p = self.lock();
            let screen = p.screen();
            (
                screen.mouse_protocol_mode(),
                screen.mouse_protocol_encoding(),
            )
        };
        let wanted = match event.kind {
            MouseEventKind::Down(_)
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => mode != Mode::None,
            MouseEventKind::Up(_) => !matches!(mode, Mode::None | Mode::Press),
            MouseEventKind::Drag(_) => matches!(mode, Mode::ButtonMotion | Mode::AnyMotion),
            MouseEventKind::Moved => mode == Mode::AnyMotion,
        };
        if wanted && let Some(bytes) = keys::mouse(event, col, row, encoding) {
            self.send(bytes);
        }
    }

    /// Scroll back (positive) or forward (negative) by `lines`, within the
    /// history.
    pub fn scroll(&mut self, lines: isize) {
        let mut p = self.lock();
        let screen = p.screen_mut();
        let to = screen.scrollback().saturating_add_signed(lines);
        screen.set_scrollback(to);
    }

    /// Lines of history above the live screen.
    pub fn history_len(&self) -> usize {
        let mut p = self.lock();
        let screen = p.screen_mut();
        let at = screen.scrollback();
        screen.set_scrollback(usize::MAX);
        let len = screen.scrollback();
        screen.set_scrollback(at);
        len
    }

    /// The text from `start` to `end` (inclusive), as (line, column).
    /// Lines count from the top of the live screen, so history lines are
    /// negative and a position stays on its text while the view scrolls.
    /// Trailing blanks are dropped; rows that wrapped are joined.
    pub fn text_between(&self, start: (i64, u16), end: (i64, u16)) -> String {
        let mut p = self.lock();
        let screen = p.screen_mut();
        let at = screen.scrollback();
        let (_, cols) = screen.size();
        let mut out = String::new();
        for line in start.0..=end.0 {
            // Bring the line into view, then read it.
            let want = usize::try_from(-line).unwrap_or(0);
            screen.set_scrollback(want);
            if screen.scrollback() != want {
                continue; // Dropped from the history.
            }
            let Ok(row) = u16::try_from(line + want as i64) else {
                continue;
            };
            let from = if line == start.0 { start.1 } else { 0 };
            let to = if line == end.0 {
                end.1.saturating_add(1).min(cols)
            } else {
                cols
            };
            let text = screen
                .rows(from, to.saturating_sub(from))
                .nth(usize::from(row))
                .unwrap_or_default();
            let wrapped = line != end.0 && screen.row_wrapped(row);
            if wrapped {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                if line != end.0 {
                    out.push('\n');
                }
            }
        }
        screen.set_scrollback(at);
        out
    }

    pub fn scroll_to_bottom(&mut self) {
        self.lock().screen_mut().set_scrollback(0);
    }

    pub fn clear_wake(&self) {
        self.wake.store(false, SeqCst);
    }
}

/// Ends the writer thread, closing its fd (a plain `close`, which types
/// nothing). The child keeps running until hung up.
impl Drop for PaneSession {
    fn drop(&mut self) {
        if let Some(input) = self.input.take() {
            let _ = input.send(Vec::new());
        }
    }
}

fn lock(parser: &Mutex<Parser>) -> MutexGuard<'_, Parser> {
    parser.lock().unwrap_or_else(|e| e.into_inner())
}

/// A `File` on a duplicate of the master fd. Dropping it is a plain
/// `close`, unlike portable-pty's writer.
#[cfg(unix)]
fn dup_master(master: &dyn portable_pty::MasterPty) -> std::io::Result<std::fs::File> {
    use std::os::fd::BorrowedFd;
    let fd = master
        .as_raw_fd()
        .ok_or_else(|| std::io::Error::other("no master fd"))?;
    // SAFETY: `fd` is the live master fd owned by `master` for the duration
    // of this call; it's duplicated (F_DUPFD_CLOEXEC), not taken.
    let owned = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    Ok(std::fs::File::from(owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser() -> Parser {
        vt100::Parser::new_with_callbacks(24, 80, SCROLLBACK, Hooks::default())
    }

    fn replies(p: &mut Parser) -> Vec<u8> {
        std::mem::take(&mut p.callbacks_mut().replies)
    }

    #[test]
    fn hooks_dsr_reply() {
        let mut p = parser();
        p.process(b"\x1b[3;5H\x1b[6n");
        assert_eq!(replies(&mut p), b"\x1b[3;5R");
        p.process(b"\x1b[5n");
        assert_eq!(replies(&mut p), b"\x1b[0n");
    }

    #[test]
    fn hooks_da_replies() {
        let mut p = parser();
        p.process(b"\x1b[c");
        assert_eq!(replies(&mut p), b"\x1b[?62;22c");
        p.process(b"\x1b[>c");
        assert_eq!(replies(&mut p), b"\x1b[>0;0;0c");
    }

    #[test]
    fn hooks_kitty_query_unanswered() {
        let mut p = parser();
        p.process(b"\x1b[?u");
        assert!(replies(&mut p).is_empty());
        p.process(b"\x1b[?u\x1b[c");
        assert_eq!(replies(&mut p), b"\x1b[?62;22c");
    }

    #[test]
    fn hooks_decset_combined_idempotent() {
        let mut p = parser();
        p.process(b"\x1b[?1004;2026h");
        assert!(p.callbacks().focus_reporting);
        let since = p.callbacks().sync_since;
        assert!(since.is_some());
        p.process(b"\x1b[?2026h");
        assert_eq!(p.callbacks().sync_since, since, "start time kept");
        p.process(b"\x1b[?1;2026l");
        assert!(p.callbacks().sync_since.is_none());
        assert!(p.callbacks().focus_reporting);
        p.process(b"\x1b[?1004l");
        assert!(!p.callbacks().focus_reporting);
    }

    #[test]
    fn hooks_title_bell_notify() {
        let mut p = parser();
        p.process(b"\x1b]0;hi\x07");
        assert_eq!(p.callbacks().title.as_deref(), Some("hi"));
        assert!(!p.callbacks().bell, "a BEL ending an OSC isn't a bell");
        for seq in [&b"\x07"[..], b"\x1b]9;done\x07", b"\x1b]777;notify;a;b\x07"] {
            p.callbacks_mut().bell = false;
            p.process(seq);
            assert!(p.callbacks().bell, "{seq:?}");
        }
    }

    #[test]
    fn hooks_osc52_captured() {
        let mut p = parser();
        p.process(b"\x1b]52;c;aGk=\x07");
        assert_eq!(p.callbacks().clipboard.as_deref(), Some(&b"aGk="[..]));
    }

    /// A fake session showing `bytes` (on a cleared screen), observed at `at`.
    fn show(s: &mut PaneSession, bytes: &[u8], at: Instant) {
        s.lock().process(b"\x1b[H\x1b[2J");
        s.lock().process(bytes);
        s.observe(at);
    }

    #[test]
    fn scan_reads_claude_state() {
        let mut p = parser();
        assert_eq!(scan(&mut p).activity, Activity::Idle);
        p.process("✻ Thinking… (3s · esc to interrupt)".as_bytes());
        assert_eq!(scan(&mut p).activity, Activity::Busy);

        let mut p = parser();
        p.process("Do you want to proceed?\r\n❯ 1. Yes\r\n  2. No".as_bytes());
        assert_eq!(scan(&mut p).activity, Activity::Waiting);

        let mut p = parser();
        p.process("Quick safety check: Is this a project you created or one you trust?\r\n\r\n❯ No, exit\r\n  Yes, I trust this folder and its repository".as_bytes());
        assert_eq!(scan(&mut p).activity, Activity::Waiting, "trust dialog");

        let mut p = parser();
        p.process("\x1b]0;⠐ Fix the bug\x07".as_bytes());
        assert_eq!(scan(&mut p).activity, Activity::Busy, "spinner title");
        p.process("\x1b]0;✳ Fix the bug\x07".as_bytes());
        assert_eq!(scan(&mut p).activity, Activity::Idle);

        let mut p = parser();
        p.process("  ⎿  API Error: 529 Overloaded\r\n> ".as_bytes());
        assert!(scan(&mut p).error);
    }

    #[test]
    fn scan_ignores_scrolled_view() {
        let mut p = parser();
        p.process(b"esc to interrupt");
        for _ in 0..100 {
            p.process(b"\r\nline");
        }
        assert_eq!(scan(&mut p).activity, Activity::Idle, "scrolled off");
        p.process(b"\r\nesc to interrupt");
        p.screen_mut().set_scrollback(20);
        assert_eq!(scan(&mut p).activity, Activity::Busy);
        assert_eq!(p.screen().scrollback(), 20, "view kept");
    }

    #[test]
    fn turn_finishes_after_settling() {
        let (mut s, _rx) = PaneSession::fake(1, PathBuf::from("/"));
        let t0 = Instant::now();
        show(&mut s, b"esc to interrupt", t0);
        assert_eq!(s.settle(t0), Some(Change::Started));
        assert!(s.working());

        show(&mut s, b"> ", t0);
        s.attention = true; // The bell Claude rings as it finishes.
        assert_eq!(s.settle(t0 + SETTLE / 2), None, "a half-drawn frame");
        assert!(s.working());
        assert_eq!(s.settle(t0 + SETTLE), Some(Change::Finished(Outcome::Done)));
        assert_eq!(s.last_turn, Some(Outcome::Done));
        assert!(!s.attention, "the finished turn replaces the bell");
        assert!(!s.working());

        show(&mut s, b"esc to interrupt", t0);
        assert_eq!(s.settle(t0), Some(Change::Started));
        assert_eq!(s.last_turn, None, "a new turn clears the old outcome");
        show(&mut s, "⎿  API Error: 500\r\n> ".as_bytes(), t0);
        assert_eq!(
            s.settle(t0 + SETTLE),
            Some(Change::Finished(Outcome::Error))
        );
    }

    #[test]
    fn question_is_reported_at_once() {
        let (mut s, _rx) = PaneSession::fake(1, PathBuf::from("/"));
        let t0 = Instant::now();
        show(&mut s, b"esc to interrupt", t0);
        s.settle(t0);
        show(
            &mut s,
            "Do you want to make this edit?\r\n❯ 1. Yes".as_bytes(),
            t0,
        );
        assert_eq!(s.settle(t0), Some(Change::Waiting));
        show(&mut s, b"> ", t0);
        assert_eq!(
            s.settle(t0 + SETTLE),
            None,
            "cancelled: not a finished turn"
        );
    }

    // --- Hooks ---

    const BUSY: &[u8] = b"esc to interrupt";
    const PROMPT: &[u8] = b"> ";

    /// A fake session whose hooks are live, showing the prompt since `t0`.
    fn hooked(t0: Instant) -> (PaneSession, mpsc::Receiver<Vec<u8>>) {
        let (mut s, rx) = PaneSession::fake(1, PathBuf::from("/"));
        show(&mut s, PROMPT, t0);
        assert_eq!(s.on_hook(HookKind::SessionStart, "", t0), None);
        assert!(s.hooks_live());
        (s, rx)
    }

    /// `hooked`, then a turn started by its Prompt hook at `t0` with a
    /// busy screen, confirmed.
    fn mid_turn(t0: Instant) -> (PaneSession, mpsc::Receiver<Vec<u8>>) {
        let (mut s, rx) = hooked(t0);
        assert_eq!(s.on_hook(HookKind::Prompt, "", t0), Some(Change::Started));
        show(&mut s, BUSY, t0);
        assert_eq!(s.settle(t0 + SETTLE), None);
        assert!(s.hooks_confirmed());
        (s, rx)
    }

    #[test]
    fn hook_prompt_starts_turn_at_once() {
        let t0 = Instant::now();
        let (mut s, _rx) = hooked(t0);
        s.last_turn = Some(Outcome::Done);
        s.unseen = true;
        s.attention = true;
        assert_eq!(s.on_hook(HookKind::Prompt, "", t0), Some(Change::Started));
        assert!(s.working());
        assert_eq!(s.last_turn, None);
        assert!(!s.unseen && !s.attention);
        assert!(!s.hooks_confirmed(), "the screen still shows the prompt");
        assert_eq!(s.on_hook(HookKind::Prompt, "", t0), None, "already busy");
        assert_eq!(s.settle(t0 + SETTLE), None, "old prompt on screen");
        assert!(s.working());
    }

    #[test]
    fn hook_stop_flips_at_once_confirms_later() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        assert_eq!(
            s.on_hook(HookKind::Stop, "", t1),
            Some(Change::Finished(Outcome::Done))
        );
        assert_eq!(s.activity, Activity::Idle);
        assert_eq!(s.last_turn, Some(Outcome::Done));
        assert!(!s.hooks_confirmed());
        assert_eq!(s.settle(t1 + SETTLE * 2), None, "old busy screen");
        assert_eq!(s.activity, Activity::Idle);
        assert!(!s.hooks_confirmed());

        let t2 = t1 + SETTLE * 2;
        show(&mut s, PROMPT, t2);
        assert_eq!(s.settle(t2 + SETTLE / 2), None);
        assert!(!s.hooks_confirmed());
        assert_eq!(s.settle(t2 + SETTLE), None);
        assert!(s.hooks_confirmed());
        assert_eq!(s.last_turn, Some(Outcome::Done));
    }

    #[test]
    fn stop_on_already_idle_screen_confirms() {
        let t0 = Instant::now();
        let (mut s, _rx) = hooked(t0);
        s.on_hook(HookKind::Prompt, "", t0);
        // Claude drew its prompt before the Stop hook ran.
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(
            s.on_hook(HookKind::Stop, "", t1),
            Some(Change::Finished(Outcome::Done))
        );
        assert_eq!(s.settle(t1 + SETTLE - Duration::from_millis(1)), None);
        assert!(!s.hooks_confirmed());
        assert_eq!(s.settle(t1 + SETTLE), None);
        assert!(s.hooks_confirmed());
    }

    #[test]
    fn stop_failure_beats_screen() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        show(&mut s, PROMPT, t1);
        assert_eq!(
            s.on_hook(HookKind::StopFailure, "rate_limit", t1),
            Some(Change::Finished(Outcome::Error))
        );
        assert_eq!(s.last_turn, Some(Outcome::Error));
        assert_eq!(s.last_error.as_deref(), Some("rate_limit"));

        assert_eq!(s.on_hook(HookKind::Prompt, "", t1), Some(Change::Started));
        assert_eq!(s.last_error, None);
        show(&mut s, "⎿  API Error: 500\r\n> ".as_bytes(), t1);
        assert_eq!(
            s.on_hook(HookKind::Stop, "", t1),
            Some(Change::Finished(Outcome::Done))
        );
        assert_eq!(s.settle(t1 + SETTLE), None);
        assert_eq!(
            s.last_turn,
            Some(Outcome::Done),
            "the screen's text ignored"
        );
    }

    #[test]
    fn late_stop_failure_corrects_done() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        s.on_hook(HookKind::Stop, "", t1);
        assert_eq!(
            s.on_hook(HookKind::StopFailure, "", t1),
            Some(Change::Finished(Outcome::Error))
        );
        assert_eq!(s.last_turn, Some(Outcome::Error));
        assert_eq!(s.last_error, None, "no kind given");
        assert_eq!(s.on_hook(HookKind::StopFailure, "", t1), None, "once");
        assert_eq!(s.on_hook(HookKind::Stop, "", t1), None);
        assert_eq!(s.last_turn, Some(Outcome::Error));
    }

    #[test]
    fn ask_overruled_by_busy_frames() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        assert_eq!(s.on_hook(HookKind::Ask, "Bash", t1), Some(Change::Waiting));
        s.attention = true; // As the app sets it.
        let ms = Duration::from_millis;
        // The spinner pauses for the dialog and comes back soon after.
        show(&mut s, DIALOG, t1 + ms(50));
        show(&mut s, BUSY, t1 + ms(100));
        assert_eq!(s.settle(t1 + ms(100)), None);
        assert_eq!(s.activity, Activity::Waiting);

        // It comes back well after the hook.
        show(&mut s, DIALOG, t1 + ms(200));
        let late = t1 + ASK_GRACE + ms(1);
        show(&mut s, BUSY, late);
        assert_eq!(s.settle(late), None);
        assert_eq!(s.activity, Activity::Busy);
        assert!(!s.attention);

        // That may have been another dialog: the prompt without an answer
        // isn't a finished turn.
        let idle = late + SETTLE;
        show(&mut s, DIALOG, idle);
        for t in [idle + SETTLE, idle + HOOK_GRACE, idle + HOOK_GRACE * 2] {
            assert_eq!(s.settle(t), None);
        }
        assert_eq!(s.activity, Activity::Idle);
        assert_eq!(s.last_turn, None);
    }

    /// A question Claude asks that the screen scan doesn't recognise.
    const DIALOG: &[u8] = b"Which approach?\r\n  1. Fast\r\n  2. Safe";

    #[test]
    fn ask_dialog_drawn_after_hook() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        assert_eq!(s.on_hook(HookKind::Ask, "", t1), Some(Change::Waiting));
        let drawn = t1 + Duration::from_millis(20);
        show(&mut s, DIALOG, drawn);
        for t in [drawn + SETTLE, drawn + HOOK_GRACE, drawn + HOOK_GRACE * 20] {
            assert_eq!(s.settle(t), None);
            assert_eq!(s.activity, Activity::Waiting, "still open");
        }
        // Only an answer ends it.
        let t2 = drawn + HOOK_GRACE * 20;
        s.note_input(t2);
        assert_eq!(s.settle(t2 + SETTLE), None);
        assert_eq!(s.activity, Activity::Idle);
    }

    #[test]
    fn slow_user_hook_then_dialog() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        s.on_hook(HookKind::Ask, "Bash", t1);
        // Another hook runs alongside ours: the spinner goes on.
        let busy = t1 + Duration::from_millis(500);
        show(&mut s, BUSY, busy);
        assert_eq!(s.settle(busy), None);
        let drawn = busy + Duration::from_millis(100);
        show(&mut s, DIALOG, drawn);
        for t in [
            drawn,
            drawn + SETTLE,
            drawn + HOOK_GRACE,
            drawn + HOOK_GRACE * 2,
        ] {
            assert_eq!(s.settle(t), None, "no false done");
            assert_eq!(s.activity, Activity::Waiting);
        }
        assert_eq!(s.last_turn, None);
    }

    #[test]
    fn ask_survives_old_idle_screen() {
        let t0 = Instant::now();
        let (mut s, _rx) = hooked(t0);
        let t1 = t0 + SETTLE;
        assert_eq!(s.on_hook(HookKind::Ask, "", t1), Some(Change::Waiting));
        assert_eq!(s.settle(t1 + Duration::from_secs(60)), None);
        assert_eq!(s.activity, Activity::Waiting);
    }

    #[test]
    fn answer_input_clears_ask() {
        let t0 = Instant::now();
        let (mut s, _rx) = hooked(t0);
        let t1 = t0 + SETTLE;
        s.on_hook(HookKind::Ask, "", t1);
        s.attention = true;
        let t2 = t1 + SETTLE;
        s.note_input(t2);
        assert_eq!(s.settle(t2 + SETTLE / 2), None);
        assert_eq!(s.activity, Activity::Waiting);
        assert_eq!(s.settle(t2 + SETTLE), None);
        assert_eq!(s.activity, Activity::Idle);
        assert!(!s.attention);
    }

    #[test]
    fn turn_without_stop_falls_back() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t2 = t0 + SETTLE * 2;
        show(&mut s, PROMPT, t2);
        assert_eq!(s.settle(t2 + SETTLE), None);
        assert!(s.working(), "waits for the Stop hook");
        assert_eq!(
            s.settle(t2 + HOOK_GRACE),
            Some(Change::Finished(Outcome::Done))
        );
        assert!(s.hooks_confirmed());
    }

    #[test]
    fn esc_interrupt_settles_in_settle() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t2 = t0 + SETTLE * 2;
        show(&mut s, PROMPT, t2);
        s.note_input(t2);
        assert_eq!(s.settle(t2 + SETTLE / 2), None);
        assert_eq!(s.settle(t2 + SETTLE), Some(Change::Finished(Outcome::Done)));
    }

    #[test]
    fn unconfirmed_prompt_reverts_silently() {
        let t0 = Instant::now();
        let (mut s, _rx) = hooked(t0);
        let t1 = t0 + SETTLE;
        s.on_hook(HookKind::Prompt, "", t1);
        assert_eq!(s.settle(t1 + HOOK_GRACE - Duration::from_millis(1)), None);
        assert!(s.working());
        assert_eq!(s.settle(t1 + HOOK_GRACE), None);
        assert_eq!(s.activity, Activity::Idle);
        assert_eq!(s.last_turn, None);
        assert!(s.hooks_confirmed());
    }

    #[test]
    fn blocking_stop_hook_reverts_to_working() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        s.on_hook(HookKind::Stop, "", t1);
        s.unseen = true;
        // The busy screen goes on: a user's Stop hook made Claude carry on.
        assert_eq!(s.settle(t1 + HOOK_GRACE - Duration::from_millis(1)), None);
        assert_eq!(s.activity, Activity::Idle);
        assert_eq!(s.settle(t1 + HOOK_GRACE), None);
        assert!(s.working());
        assert_eq!(s.last_turn, None);
        assert!(!s.unseen);
    }

    #[test]
    fn screen_turn_start_waits_settle_with_hooks() {
        let t0 = Instant::now();
        let (mut s, _rx) = hooked(t0);
        let t1 = t0 + SETTLE;
        show(&mut s, BUSY, t1);
        assert_eq!(s.settle(t1), None);
        assert!(!s.working());
        assert_eq!(s.settle(t1 + SETTLE), Some(Change::Started));
    }

    #[test]
    fn one_frame_busy_after_stop_ignored() {
        let t0 = Instant::now();
        let (mut s, _rx) = mid_turn(t0);
        let t1 = t0 + SETTLE * 2;
        show(&mut s, PROMPT, t1);
        s.on_hook(HookKind::Stop, "", t1);
        let t2 = t1 + SETTLE / 4;
        show(&mut s, BUSY, t2);
        assert_eq!(s.settle(t2), None);
        show(&mut s, PROMPT, t2 + Duration::from_millis(50));
        for t in [t2 + SETTLE / 2, t2 + SETTLE * 2, t2 + HOOK_GRACE * 2] {
            assert_eq!(s.settle(t), None);
            assert_eq!(s.activity, Activity::Idle);
        }
        assert_eq!(s.last_turn, Some(Outcome::Done));
    }

    #[test]
    fn hooks_ignored_unless_running() {
        let t0 = Instant::now();
        let (mut s, _rx) = PaneSession::fake(1, PathBuf::from("/"));
        s.hangup();
        assert_eq!(s.state, State::Stopping);
        assert_eq!(s.on_hook(HookKind::Prompt, "", t0), None);
        assert_eq!(s.activity, Activity::Idle);
        assert!(!s.hooks_live());

        let (mut s, _rx) = PaneSession::fake(1, PathBuf::from("/"));
        s.state = State::Exited(ExitInfo {
            code: 0,
            signal: None,
            success: true,
        });
        assert_eq!(s.on_hook(HookKind::Prompt, "", t0), None);
        assert_eq!(s.activity, Activity::Idle);
    }

    #[test]
    fn scrolls_within_history() {
        let (mut s, _rx) = PaneSession::fake(1, PathBuf::from("/"));
        for i in 0..100 {
            s.lock().process(format!("line {i}\r\n").as_bytes());
        }
        let history = s.history_len();
        assert!(history > 0);
        s.scroll(5);
        assert_eq!(s.lock().screen().scrollback(), 5);
        assert_eq!(s.history_len(), history, "length read keeps the view");
        s.scroll(isize::MAX);
        assert_eq!(s.lock().screen().scrollback(), history);
        s.scroll(-3);
        assert_eq!(s.lock().screen().scrollback(), history - 3);
        s.scroll_to_bottom();
        assert_eq!(s.lock().screen().scrollback(), 0);
    }

    #[test]
    fn text_between_spans_history() {
        let (mut s, _rx) = PaneSession::fake(1, PathBuf::from("/"));
        for i in 0..40 {
            s.lock().process(format!("line {i}   \r\n").as_bytes());
        }
        // 24 rows: "line 17" is the top row of the live screen.
        assert_eq!(s.text_between((0, 0), (0, 6)), "line 17");
        assert_eq!(s.text_between((-1, 5), (1, 3)), "16\nline 17\nline");
        s.scroll(4);
        assert_eq!(
            s.text_between((0, 0), (0, 6)),
            "line 17",
            "view-independent"
        );
        assert_eq!(s.lock().screen().scrollback(), 4, "view kept");

        let (s, _rx) = PaneSession::fake(2, PathBuf::from("/"));
        s.lock()
            .process(format!("{}tail", "x".repeat(80)).as_bytes());
        assert_eq!(
            s.text_between((0, 78), (1, 3)),
            "xxtail",
            "wrapped rows join"
        );
    }

    #[test]
    fn exit_info_describe() {
        let hup = ExitInfo {
            code: 1,
            signal: Some("Hangup".into()),
            success: false,
        };
        assert_eq!(hup.describe(), "stopped (Hangup)");
        let ok = ExitInfo {
            code: 0,
            signal: None,
            success: true,
        };
        assert_eq!(ok.describe(), "exited");
        let bad = ExitInfo {
            code: 2,
            signal: None,
            success: false,
        };
        assert_eq!(bad.describe(), "exited with code 2");
    }
}

/// Integration tests against real processes in real PTYs. They skip (and
/// pass) where no PTY can be opened.
#[cfg(all(test, unix))]
mod pty_tests {
    use super::*;
    use portable_pty::{PtySize, native_pty_system};
    use std::io::{Read, Write};

    const DEADLINE: Duration = Duration::from_secs(10);

    fn pty_or_skip() -> bool {
        match native_pty_system().openpty(PtySize::default()) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("skipping: no pty available ({e})");
                false
            }
        }
    }

    fn sh(script: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    fn wait_until(mut f: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + DEADLINE;
        while Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn text(parser: &Mutex<Parser>) -> String {
        lock(parser).screen().contents()
    }

    fn spawn(script: &str, size: (u16, u16)) -> (PaneSession, mpsc::Receiver<AppEvent>) {
        let (tx, rx) = mpsc::channel();
        let s = PaneSession::spawn(1, PathBuf::from("/"), sh(script), size, tx).expect("spawn");
        (s, rx)
    }

    fn wait_exit(rx: &mpsc::Receiver<AppEvent>) -> ExitInfo {
        let end = Instant::now() + DEADLINE;
        while let Ok(ev) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if let AppEvent::Pty(PtyEvent::Exited(_, info)) = ev {
                return info;
            }
        }
        panic!("no Exited event");
    }

    #[test]
    fn pty_output_and_exit_any_order() {
        if !pty_or_skip() {
            return;
        }
        let (s, rx) = spawn("printf hi; exit 3", (24, 80));
        let (mut output, mut exit) = (false, None);
        let end = Instant::now() + DEADLINE;
        while !(output && exit.is_some()) {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(AppEvent::Pty(PtyEvent::Output(1))) => output = true,
                Ok(AppEvent::Pty(PtyEvent::Exited(1, info))) => exit = Some(info),
                Ok(_) => {}
                Err(_) => panic!("timed out: output={output} exit={exit:?}"),
            }
        }
        let info = exit.unwrap();
        assert_eq!(info.code, 3);
        assert!(!info.success);
        assert!(wait_until(|| text(&s.parser).contains("hi")));
    }

    #[test]
    fn pty_echo() {
        if !pty_or_skip() {
            return;
        }
        let (mut s, _rx) = spawn("exec cat", (24, 80));
        s.send(b"abc\r".to_vec());
        assert!(wait_until(|| text(&s.parser).contains("abc")));
        s.hangup();
    }

    #[test]
    fn pty_initial_and_resized_size() {
        if !pty_or_skip() {
            return;
        }
        let (mut s, rx) = spawn("stty size; read x; stty size", (30, 100));
        assert!(wait_until(|| text(&s.parser).contains("30 100")));
        s.resize(40, 120);
        s.send(b"\r".to_vec());
        assert!(wait_until(|| text(&s.parser).contains("40 120")));
        assert!(wait_exit(&rx).success);
    }

    #[test]
    fn signal_name_drops_number() {
        assert_eq!(signal_name("Hangup: 1"), "Hangup");
        assert_eq!(signal_name("Hangup"), "Hangup");
        assert_eq!(signal_name("Unknown signal: 99"), "Unknown signal: 99");
        assert_eq!(signal_name("a: b"), "a: b");
    }

    #[test]
    fn pty_hangup_reports_signal() {
        if !pty_or_skip() {
            return;
        }
        let (mut s, rx) = spawn("exec sleep 30", (24, 80));
        s.hangup();
        assert_eq!(s.state, State::Stopping);
        let info = wait_exit(&rx);
        assert_eq!(info.signal.as_deref(), Some("Hangup"));
        assert_eq!(info.describe(), "stopped (Hangup)");
        s.state = State::Exited(info.clone());
        assert!(s.reaped.load(SeqCst));
        s.hangup();
        assert_eq!(s.state, State::Exited(info));
    }

    /// The child echoes "ready" once its tty is raw, then dumps the first
    /// four bytes it reads.
    const OD4: &str = "stty raw -echo; echo ready; dd bs=1 count=4 2>/dev/null | od -An -c";

    #[test]
    fn writer_drop_sends_nothing() {
        if !pty_or_skip() {
            return;
        }
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut child = pair.slave.spawn_command(sh(OD4)).unwrap();
        drop(pair.slave);
        let out = Arc::new(Mutex::new(Vec::new()));
        let mut reader = pair.master.try_clone_reader().unwrap();
        {
            let out = out.clone();
            std::thread::spawn(move || {
                let mut b = [0u8; 4096];
                while let Ok(n) = reader.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    out.lock().unwrap().extend_from_slice(&b[..n]);
                }
            });
        }
        let got = || String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        assert!(wait_until(|| got().contains("ready")));

        let mut w = dup_master(&*pair.master).unwrap();
        w.write_all(b"ab").unwrap();
        drop(w);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!got().contains("004"), "{:?}", got());
        assert!(child.try_wait().unwrap().is_none(), "child still running");

        // And the bytes did arrive: two more complete the dump.
        let mut w = dup_master(&*pair.master).unwrap();
        w.write_all(b"cd").unwrap();
        assert!(
            wait_until(|| got().contains("a   b   c   d")),
            "{:?}",
            got()
        );
        let _ = child.wait();
    }

    #[test]
    fn session_drop_after_close_sends_nothing() {
        if !pty_or_skip() {
            return;
        }
        let (s, rx) = spawn(OD4, (24, 80));
        assert!(wait_until(|| text(&s.parser).contains("ready")));
        s.send(b"ab".to_vec());
        let parser = s.parser.clone();
        let done = s.writer_done.clone();
        let mut killer = s.pty.as_ref().unwrap().killer.clone_killer();
        drop(s);
        // Its writer must really be gone: `take_writer()`'s would type
        // "\n" + EOF on drop, completing the child's four bytes.
        assert!(
            wait_until(|| done.load(SeqCst)),
            "writer thread still running"
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(!text(&parser).contains("004"), "{:?}", text(&parser));
        killer.kill().unwrap();
        assert!(wait_exit(&rx).signal.is_some());
    }

    #[test]
    fn dsr_answered_over_pty() {
        if !pty_or_skip() {
            return;
        }
        let (s, rx) = spawn(
            r#"stty raw -echo; printf "\033[6n"; dd bs=1 count=6 2>/dev/null | od -An -c"#,
            (24, 80),
        );
        assert!(
            wait_until(|| {
                let t = text(&s.parser);
                t.contains("033") && t.contains('R')
            }),
            "{:?}",
            text(&s.parser)
        );
        assert!(wait_exit(&rx).success);
    }
}
