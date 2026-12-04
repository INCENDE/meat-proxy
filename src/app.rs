//! Application state and key handling.

use crate::claude::{self, HookTarget, Session};
use crate::config::{FocusKey, expand_tilde, tilde};
use crate::event::AppEvent;
use crate::forge::{self, PullRequest, RepoPrs};
use crate::hook::HookEvent;
use crate::input::TextInput;
use crate::notify::{self, Method, Note, Notifier, Verdict};
use crate::pane::{Activity, Change, Outcome, PaneSession, PtyEvent, SETTLE, SessionId, State};
use crate::{config, git, keys, naming};
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::widgets::ListState;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

pub struct Repo {
    pub root: PathBuf,
    pub worktrees: Vec<git::Worktree>,
    pub error: Option<String>,
}

impl Repo {
    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// List the repo's worktrees and how many changed files each has.
    fn load(root: PathBuf) -> Self {
        match git::list_worktrees(&root) {
            Ok(mut worktrees) => {
                for wt in worktrees.iter_mut().filter(|wt| !wt.prunable) {
                    let changes = git::changes(&wt.path).ok();
                    wt.changed = changes.as_ref().map(Vec::len);
                    wt.changes = changes.unwrap_or_default();
                }
                Repo {
                    root,
                    worktrees,
                    error: None,
                }
            }
            Err(e) => Repo {
                root,
                worktrees: vec![],
                error: Some(e.to_string()),
            },
        }
    }
}

/// Repos as read from git, by a background thread.
pub struct Loaded {
    /// When the read started: anything shown that is newer wins.
    at: Instant,
    repos: Vec<Repo>,
}

/// Read every repo in `roots` from git (slow: one `git status` per worktree).
fn load_all(roots: Vec<PathBuf>) -> Loaded {
    let at = Instant::now();
    Loaded {
        at,
        repos: roots.into_iter().map(Repo::load).collect(),
    }
}

/// How long a `gh` or `glab` call may take before it is killed, as
/// `naming` does for `claude -p`: both go over the network and can hang.
const FORGE_DEADLINE: Duration = Duration::from_secs(30);

/// One tracked repo's open PRs/MRs, as read by a background thread.
pub struct PrsRead {
    root: PathBuf,
    result: RepoPrs,
}

/// A binary's path: the environment variable `var` if set, else `name`. The
/// environment is read once, as the app starts, and the reader takes the
/// paths as parameters, so tests give fakes without setting a variable
/// (`set_var` is `unsafe` in edition 2024 and races with parallel tests).
fn binary(var: &str, name: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| name.into(), PathBuf::from)
}

/// Open `url` in the browser with `opener` (macOS `open`). A failure to
/// start it is the error. Otherwise a thread waits for it and sends
/// `AppEvent::Opened` with the one line it failed with, if it did, so the UI
/// thread never waits and nothing is printed under the screen.
fn open_url(opener: &Path, url: &str, events: Sender<AppEvent>) -> anyhow::Result<()> {
    use anyhow::Context;
    let child = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run `{}` (macOS only)", opener.display()))?;
    let name = opener.file_name().map_or_else(
        || opener.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    std::thread::spawn(move || {
        let failure = match child.wait_with_output() {
            Ok(out) if out.status.success() => None,
            Ok(out) => {
                let line = git::one_line(&String::from_utf8_lossy(&out.stderr));
                Some(if line.is_empty() {
                    match out.status.code() {
                        Some(code) => format!("{name} exited with code {code}"),
                        None => format!("{name} was stopped by a signal"),
                    }
                } else {
                    line
                })
            }
            Err(e) => Some(format!("failed to wait for {name}: {e}")),
        };
        let _ = events.send(AppEvent::Opened(failure));
    });
    Ok(())
}

/// A line in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Row {
    Repo(usize),
    Worktree(usize, usize),
}

/// A line in the PRs/MRs panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PrRow {
    Repo(usize),
    /// The line under a repo's header that stands in for its PRs/MRs
    /// (`pr_note`). A row of its own, so a header at the bottom of the
    /// panel shows with its note cut rather than not at all; never
    /// selected, as it belongs to its header.
    Note(usize),
    /// The repo's `n`th PR/MR.
    Pr(usize, usize),
}

impl PrRow {
    /// The selection can rest on it.
    pub fn selectable(self) -> bool {
        !matches!(self, PrRow::Note(_))
    }
}

/// What the sidebar shows, picked on the rail. Not saved between runs: the
/// app starts on Worktrees.
///
/// While the PRs/MRs panel is shown a key or click acts only if it means
/// something for the PR/MR list; anything that acts on a worktree or on the
/// Claude session it hides does nothing (see `on_key_normal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Worktrees,
    Prs,
}

impl Panel {
    /// In rail order, top to bottom.
    pub const ALL: [Panel; 2] = [Panel::Worktrees, Panel::Prs];
}

/// The note for a repository's read `result` (`None` while it is unread),
/// when it has one: what stands in for rows.
pub fn repo_note(result: Option<&RepoPrs>) -> Option<String> {
    match result {
        None => Some("reading…".into()),
        Some(RepoPrs::Prs { forge, prs, .. }) if prs.is_empty() => {
            Some(format!("no open {}", forge.noun()))
        }
        Some(RepoPrs::Prs { .. }) => None,
        Some(RepoPrs::NoForge) => Some("no GitHub/GitLab remote".into()),
        Some(RepoPrs::Failed(line)) => Some(line.clone()),
    }
}

pub enum Mode {
    Normal,
    /// `error` holds why the last submit was refused.
    NewWorktree {
        repo: usize,
        input: TextInput,
        error: Option<String>,
    },
    /// `error` holds why the last path couldn't be added; `matches`, the
    /// folders the last Tab couldn't choose between.
    AddRepo {
        input: TextInput,
        error: Option<String>,
        matches: Vec<String>,
    },
    /// Remove the worktree at `path`? Held by path, not index, as git is
    /// re-read while it's open. `error` holds the reason a previous
    /// removal attempt failed. While `removing`, git is at work on a
    /// background thread and keys are ignored until it reports back.
    ConfirmRemove {
        path: PathBuf,
        error: Option<String>,
        removing: bool,
    },
    /// Untrack (stop listing) the repo at `root`?
    ConfirmUntrack {
        root: PathBuf,
    },
    /// Quitting would stop Claude sessions or a creation (see
    /// `App::quit_stakes`, read afresh while it's open).
    ConfirmQuit,
    /// Stop the Claude session in `path`?
    ConfirmStop {
        path: PathBuf,
    },
    Help,
}

/// Text selected with the mouse in a session's pane. Positions are
/// (line, column), lines counted from the top of the live screen (history
/// is negative), as in `PaneSession::text_between`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Selection {
    pub session: SessionId,
    pub anchor: (i64, u16),
    pub head: (i64, u16),
    /// The button is still down.
    pub dragging: bool,
}

impl Selection {
    /// Start and end, in reading order.
    pub fn ordered(&self) -> ((i64, u16), (i64, u16)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// The cell is selected.
    pub fn contains(&self, line: i64, col: u16) -> bool {
        let (start, end) = self.ordered();
        (start..=end).contains(&(line, col))
    }
}

/// Where the keyboard goes. Invariant: `Pane` only in `Mode::Normal` and
/// only while the selection has a session.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Focus {
    Sidebar,
    Pane,
}

/// The sidebar keys that also work from the Claude pane with ⌥ held, plus
/// `h` (back to the sidebar). Claude Code 2.1.333 binds ⌥B ⌥F ⌥D ⌥Y in its
/// prompt and ⌥O ⌥P ⌥T ⌥W app-wide; of those only ⌥D (delete word forward)
/// is taken here.
const ALT_COMMANDS: &str = "jkJKgGhlnxdar?q";

/// The plain sidebar key for an ⌥ command chord, so `on_key_normal` handles
/// both. With the kitty keyboard protocol ⌥⇧J arrives as ⌥⇧j and ⌥? as ⌥⇧/
/// (the base key plus Shift), so those are mapped back.
fn alt_command(key: &KeyEvent) -> Option<KeyEvent> {
    let mods = key.modifiers;
    if !mods.contains(KeyModifiers::ALT)
        || mods.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
    {
        return None;
    }
    let KeyCode::Char(c) = key.code else {
        return None;
    };
    let c = match c {
        '/' if mods.contains(KeyModifiers::SHIFT) => '?',
        c if mods.contains(KeyModifiers::SHIFT) => c.to_ascii_uppercase(),
        c => c,
    };
    ALT_COMMANDS
        .contains(c)
        .then(|| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

/// How long a confirmation popup ignores its confirming keys after it
/// opens, so a key typed just before (say, to Claude, right after an
/// accidental ⌥X) can't answer it.
pub const CONFIRM_GUARD: Duration = Duration::from_millis(400);

/// What a key does in a confirmation popup.
#[derive(Debug, PartialEq)]
enum Answer {
    /// One of the popup's own keys, once the guard is over.
    Confirm(char),
    /// One of its own keys, typed too soon after it opened.
    TooSoon(char),
    /// Anything else closes the popup.
    Cancel,
}

/// Where the user was when a creation was submitted, to tell whether they
/// have moved on by the time it's done.
struct CreateOrigin {
    target: Option<PathBuf>,
    focus: Focus,
}

/// The message on the status line.
pub struct Status {
    pub text: String,
    pub is_error: bool,
    /// When it was set.
    pub at: Instant,
    /// The worktree whose session it's about, so it can go once that
    /// session is restarted.
    pub about: Option<PathBuf>,
    /// Set when it tells you to press `1`: what it says once the Worktrees
    /// panel is shown (empty: it goes).
    pub on_1: Option<String>,
    /// Set when it is an instruction for this panel's rows only ("Select a
    /// PR/MR to open it"): it goes once the other panel shows.
    pub only_on: Option<Panel>,
}

/// Whether `a` and `b` are the same folder, however they're spelled.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// What keys that need a repository say when there's none.
const NO_REPOS: &str = "Press a to add a repository first";

/// What a Worktrees key says on the PRs/MRs panel, after the key.
const WORKTREES_KEY: &str = "is a Worktrees key: press 1";

/// The status while `r` on the PRs/MRs panel reads them, kept up for as
/// long as they're read, a round asked for meanwhile included, and back
/// once a message shown meanwhile fades; "PRs/MRs read" replaces it when
/// the last repository is in.
const READING_PRS: &str = "Reading PRs/MRs…";

/// How long a message that isn't an error stays on the status line, so
/// it doesn't read as news long after the fact. Errors stay until
/// replaced, dismissed by a key in the sidebar, or (for a session's)
/// that session is restarted.
pub const STATUS_FOR: Duration = Duration::from_secs(6);

impl Status {
    /// Whether the status line still shows it at `now`.
    pub fn shown(&self, now: Instant) -> bool {
        !self.text.is_empty()
            && (self.is_error || now.saturating_duration_since(self.at) < STATUS_FOR)
    }

    /// Whether the status line shows at `now` a message that tells you to
    /// press `1`.
    pub fn says_press_1(&self, now: Instant) -> bool {
        self.on_1.is_some() && self.shown(now)
    }
}

/// Lazily computed info for the details pane.
pub struct Details {
    pub last_commit: Option<String>,
    pub prompt: Option<String>,
}

pub enum Action {
    None,
    Quit,
    /// Start Claude in the pane; `focus` moves the keyboard to it.
    StartPane {
        path: PathBuf,
        session: Session,
        focus: bool,
    },
    /// Open Claude in a new Ghostty window.
    OpenWindow(PathBuf, Session),
}

/// Starts a session's process: Claude in a PTY, or a fake in tests.
type Spawner = Box<
    dyn Fn(
        SessionId,
        &Path,
        &Session,
        (u16, u16),
        Sender<AppEvent>,
        Option<&HookTarget>,
    ) -> anyhow::Result<PaneSession>,
>;

fn spawn_claude(
    id: SessionId,
    path: &Path,
    session: &Session,
    size: (u16, u16),
    tx: Sender<AppEvent>,
    hooks: Option<&HookTarget>,
) -> anyhow::Result<PaneSession> {
    let cmd = claude::pane_command(path, session, hooks)?;
    PaneSession::spawn(id, path.to_path_buf(), cmd, size, tx)
}

/// Keys that can answer or cancel a question Claude asks: they end a
/// "needs you" from a hook once the screen stops showing the question.
/// Moving through a menu (arrows, Tab, pages) doesn't.
fn counts_as_answer(key: &KeyEvent) -> bool {
    let mods = key.modifiers;
    match key.code {
        KeyCode::Esc | KeyCode::Enter => true,
        KeyCode::Char('c' | 'C') if mods.contains(KeyModifiers::CONTROL) => true,
        KeyCode::Char('0'..='9') => !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT),
        _ => false,
    }
}

struct CreateResult {
    /// The repository it was created in.
    root: PathBuf,
    /// What git complained of, though it made the worktree.
    warning: Option<String>,
    prompt: String,
    result: anyhow::Result<PathBuf>,
    /// The repos as read after a successful creation.
    loaded: Option<Loaded>,
}

pub struct App {
    pub repos: Vec<Repo>,
    pub rows: Vec<Row>,
    pub list: ListState,
    /// The panel the sidebar shows. The other keeps its selection.
    pub panel: Panel,
    /// The PRs/MRs panel's rows and selection.
    pub pr_rows: Vec<PrRow>,
    pub pr_list: ListState,
    /// What was read of each repo's PRs/MRs, by repository root. The last
    /// read stays until the next arrives.
    pub prs: HashMap<PathBuf, RepoPrs>,
    pub mode: Mode,
    pub status: Status,
    pub busy: Option<String>,
    /// Enter opens a Ghostty window instead of the pane.
    pub open_in_window: bool,
    pub focus: Focus,
    pub focus_key: FocusKey,
    /// Claude sessions by worktree path. They keep running while another
    /// worktree is selected.
    pub sessions: HashMap<PathBuf, PaneSession>,
    /// The spinner's clock.
    pub started: Instant,
    /// OSC 52 clipboard writes (base64) from the shown session or a mouse
    /// selection, for main to emit.
    pub clipboard_out: Vec<Vec<u8>>,
    /// The pane's inner size (rows, cols) when it has room; set by main
    /// before each draw. Kept at its last value while the PRs/MRs panel is
    /// shown.
    pub pane_size: Option<(u16, u16)>,
    /// Where the pane's terminal is on screen when it has room, for the
    /// mouse; set by main before each draw.
    pub pane_rect: Option<Rect>,
    /// Where the sidebar is on screen, for clicks; set by main
    /// (`set_sidebar_rect`).
    pub sidebar_rect: Option<Rect>,
    /// Where the rail is on screen when it has room, for clicks; set by
    /// main. The rail never takes keyboard focus.
    pub rail_rect: Option<Rect>,
    /// Whether the terminal draws text at twice the size (the kitty text
    /// sizing protocol), which the rail's icons are then; set by main.
    pub scaled_text: bool,
    /// Where the PRs/MRs details are on screen while that panel is shown,
    /// for the wheel; set by main.
    pub details_rect: Option<Rect>,
    /// How far the PRs/MRs details are scrolled, and the row (as
    /// `pr_selection` names it) they were scrolled on: another row's start
    /// at the top, and the scroll is dropped once the selection leaves the
    /// row, so coming back to it starts at the top too.
    pr_scroll: (u16, Option<(PathBuf, Option<u64>)>),
    /// How the PRs/MRs details page and scroll; set by the UI as it draws
    /// them.
    pub pr_details_view: DetailsView,
    /// Text selected in the pane with the mouse.
    pub selection: Option<Selection>,
    /// How far down the help is scrolled, in rows.
    pub help_scroll: u16,
    /// The help's rows on screen and how far it can scroll; set by ui as
    /// it draws the help.
    pub help_view: (u16, u16),
    /// The session told of a mouse button press that hasn't been released
    /// yet: the rest of that press (drags, the release) goes to it too,
    /// wherever the mouse goes.
    mouse_held: Option<SessionId>,
    details: HashMap<PathBuf, Details>,
    pending: Option<Receiver<CreateResult>>,
    /// Where the worktree being created goes, once its name is known:
    /// git lists it before it's ready, and it stays out of the sidebar
    /// until then.
    creating_at: Arc<Mutex<Option<PathBuf>>>,
    /// Where the user was when the pending creation was submitted; `None`
    /// once they have typed into a Claude since.
    create_origin: Option<CreateOrigin>,
    /// An ⌥ command or popup took the keyboard from the pane: give it back
    /// once it's done (see `ensure_focus_valid`).
    return_to_pane: bool,
    next_session_id: SessionId,
    /// An unsent prompt (cancelled, or whose creation failed), restored on
    /// the next `n`.
    draft: String,
    /// A turn just ended; `report` re-reads git once it's done with `s`.
    reload_after_turn: bool,
    /// When the open confirmation popup opened, and how long it ignores
    /// its confirming keys (`CONFIRM_GUARD`; zero in tests).
    confirm_opened: Instant,
    /// The open popup's worktree changed since it opened.
    pub popup_changed: bool,
    /// The remove popup's error is our own explanation of a refused `y`
    /// ("It's locked: press f…"), made from what it showed.
    pub popup_explained: bool,
    /// When the open popup opened, and whether a git read begun since
    /// has landed.
    popup_opened: Instant,
    popup_read: bool,
    confirm_guard: Duration,
    /// The open confirmation popup just ignored this key as too soon; it
    /// says so, so the key press isn't silently lost.
    pub too_soon: Option<char>,
    /// `request_reload` re-reads the repos from git. Off in tests, whose
    /// repos exist only in memory.
    reload: bool,
    /// A background reload is running; `reload_again` asks for another
    /// once it's in, as something may have changed after it started.
    reloading: bool,
    reload_again: bool,
    /// When the repos shown were read (or last changed here). Reloads that
    /// started earlier are stale and dropped.
    loaded_at: Option<Instant>,
    /// The repos whose PRs/MRs are being read in the running round;
    /// `pr_read_again` asks for another round once it's in.
    pr_pending: HashSet<PathBuf>,
    pr_read_again: bool,
    /// How many of the running round's repositories failed to be read.
    pr_failed: usize,
    /// `r` on the PRs/MRs panel asked for the running round (or the one
    /// asked for meanwhile): the status says `READING_PRS` until it's in,
    /// then that they're read.
    pr_announced: bool,
    /// What Enter on a PR/MR runs with its URL: `open`, a fake in tests.
    opener: PathBuf,
    /// The `gh` and `glab` that read PRs/MRs (`MEAT_PROXY_GH`,
    /// `MEAT_PROXY_GLAB`); fakes in tests.
    gh: PathBuf,
    glab: PathBuf,
    /// Where background threads (reloads, sessions) send their events.
    pub events: Sender<AppEvent>,
    spawner: Spawner,
    /// This program and the hook socket, when sessions get hooks.
    hooks: Option<(PathBuf, PathBuf)>,
    /// Desktop notifications waiting to go to the outer terminal.
    pub notifier: Notifier,
    /// The outer terminal's window has focus (true unless it reports
    /// otherwise).
    pub window_focused: bool,
}

impl App {
    pub fn new(extra: Vec<PathBuf>) -> Self {
        let mut roots: Vec<PathBuf> = config::load_repos();
        let mut error = None;
        for p in extra {
            match repo_root(&p) {
                Ok(root) if !roots.contains(&root) => roots.push(root),
                Ok(_) => {}
                // On the status bar, without the input above: name it.
                Err(e) if p != Path::new(".") => error = Some(format!("{e}: {}", tilde(&p))),
                Err(_) => {}
            }
        }
        let _ = config::save_repos(&roots);
        let mut app = Self::with_repos(roots.into_iter().map(Repo::load).collect());
        app.reload = true;
        app.confirm_guard = CONFIRM_GUARD;
        let (method, warning) = notify::method_from_env();
        app.notifier.method = method;
        if let Some(w) = warning {
            app.info(w);
        }
        match config::focus_key_from_env() {
            Ok((key, warning)) => {
                app.focus_key = key;
                if let Some(w) = warning {
                    app.info(w);
                }
            }
            Err(e) => app.error(e),
        }
        if let Some(e) = error {
            app.error(e);
        }
        app
    }

    pub(crate) fn with_repos(repos: Vec<Repo>) -> Self {
        let mut app = App {
            repos,
            rows: vec![],
            list: ListState::default(),
            panel: Panel::Worktrees,
            pr_rows: vec![],
            pr_list: ListState::default(),
            prs: HashMap::new(),
            mode: Mode::Normal,
            status: Status {
                text: String::new(),
                is_error: false,
                at: Instant::now(),
                about: None,
                on_1: None,
                only_on: None,
            },
            busy: None,
            open_in_window: std::env::var("MEAT_PROXY_LAUNCH").is_ok_and(|v| v == "ghostty"),
            focus: Focus::Sidebar,
            focus_key: FocusKey::DEFAULT,
            sessions: HashMap::new(),
            started: Instant::now(),
            clipboard_out: vec![],
            pane_size: None,
            pane_rect: None,
            sidebar_rect: None,
            rail_rect: None,
            scaled_text: false,
            details_rect: None,
            pr_scroll: (0, None),
            pr_details_view: DetailsView::default(),
            selection: None,
            mouse_held: None,
            help_scroll: 0,
            help_view: (0, 0),
            details: HashMap::new(),
            pending: None,
            creating_at: Arc::default(),
            create_origin: None,
            return_to_pane: false,
            next_session_id: 1,
            draft: String::new(),
            reload_after_turn: false,
            confirm_opened: Instant::now(),
            popup_changed: false,
            popup_explained: false,
            popup_opened: Instant::now(),
            popup_read: false,
            confirm_guard: Duration::ZERO,
            too_soon: None,
            reload: false,
            reloading: false,
            reload_again: false,
            loaded_at: Some(Instant::now()),
            pr_pending: HashSet::new(),
            pr_failed: 0,
            pr_announced: false,
            pr_read_again: false,
            opener: "open".into(),
            gh: binary("MEAT_PROXY_GH", "gh"),
            glab: binary("MEAT_PROXY_GLAB", "glab"),
            events: mpsc::channel().0,
            spawner: Box::new(spawn_claude),
            hooks: None,
            notifier: Notifier::new(Method::Off),
            window_focused: true,
        };
        app.rebuild_rows();
        app.list.select((!app.rows.is_empty()).then_some(0));
        app.pr_list.select((!app.pr_rows.is_empty()).then_some(0));
        app
    }

    /// Start pane sessions with hooks that run `exe --hook` and report
    /// to `sock`.
    pub fn set_hooks(&mut self, exe: PathBuf, sock: PathBuf) {
        self.hooks = Some((exe, sock));
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.status = Status {
            text: text.into(),
            is_error: false,
            at: Instant::now(),
            about: None,
            on_1: None,
            only_on: None,
        };
    }

    /// Say `text`, an instruction for the shown panel's rows only, so it
    /// goes once the other panel shows.
    fn instruct(&mut self, text: impl Into<String>) {
        self.info(text);
        self.status.only_on = Some(self.panel);
    }

    /// Say `text`, which tells you to press `1`, and once you have, `then`
    /// (nothing if empty).
    pub(crate) fn info_press_1(&mut self, text: impl Into<String>, then: impl Into<String>) {
        self.info(text);
        self.status.on_1 = Some(then.into());
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.status = Status {
            text: text.into(),
            is_error: true,
            at: Instant::now(),
            about: None,
            on_1: None,
            only_on: None,
        };
    }

    /// A message about how the session at `path` ended, which restarting
    /// it clears.
    fn session_info(&mut self, path: &Path, text: impl Into<String>) {
        self.info(text);
        self.status.about = Some(path.to_path_buf());
    }

    /// An error about the session at `path`, cleared when it's restarted.
    fn session_error(&mut self, path: &Path, text: impl Into<String>) {
        self.error(text);
        self.status.about = Some(path.to_path_buf());
    }

    /// Rebuild both panels' rows after a change that keeps repo indices
    /// (a reload, an added repo, a dropped worktree). A change that moves or
    /// removes repos takes `pr_selection` first and calls
    /// `rebuild_rows_keeping`, as the old indices are meaningless after it.
    pub(crate) fn rebuild_rows(&mut self) {
        let selected = self.pr_selection();
        self.rebuild_rows_keeping(selected);
    }

    /// Rebuild both panels' rows, keeping the PRs/MRs selection on
    /// `selected`, which `pr_selection` gave before the repos changed.
    fn rebuild_rows_keeping(&mut self, selected: Option<(PathBuf, Option<u64>)>) {
        self.rows.clear();
        for (ri, repo) in self.repos.iter().enumerate() {
            self.rows.push(Row::Repo(ri));
            for wi in 0..repo.worktrees.len() {
                self.rows.push(Row::Worktree(ri, wi));
            }
        }
        if let Some(i) = self.list.selected()
            && i >= self.rows.len()
        {
            self.list.select(self.rows.len().checked_sub(1));
        }
        self.rebuild_pr_rows(selected);
    }

    /// What the PRs/MRs selection is on, by repo root and PR/MR number
    /// (`None` for a header), to find it again after the rows change.
    fn pr_selection(&self) -> Option<(PathBuf, Option<u64>)> {
        match self.selected_pr_row()? {
            PrRow::Repo(r) | PrRow::Note(r) => Some((self.repos.get(r)?.root.clone(), None)),
            PrRow::Pr(r, p) => {
                let root = self.repos.get(r)?.root.clone();
                Some((root, Some(self.pr(r, p)?.number)))
            }
        }
    }

    /// Rebuild the PRs/MRs panel's rows: a header per repo, then its note
    /// or its PRs/MRs as last read. The selection (as `pr_selection` gave
    /// it before the change) stays on the same repo or PR/MR when it is
    /// still listed; on a PR/MR that is gone, it moves to the one now in
    /// its place in the same repo, or the last one, or the repo's header.
    fn rebuild_pr_rows(&mut self, selected: Option<(PathBuf, Option<u64>)>) {
        let was = self.selected_pr_row();
        self.pr_rows.clear();
        for (r, repo) in self.repos.iter().enumerate() {
            self.pr_rows.push(PrRow::Repo(r));
            let result = self.prs.get(&repo.root);
            if repo_note(result).is_some() {
                self.pr_rows.push(PrRow::Note(r));
            }
            if let Some(RepoPrs::Prs { prs, .. }) = result {
                self.pr_rows.extend((0..prs.len()).map(|p| PrRow::Pr(r, p)));
            }
        }
        let Some((root, number)) = selected else {
            self.select_pr_row_near(self.pr_list.selected());
            return;
        };
        let at = |row: &PrRow| match *row {
            PrRow::Repo(r) | PrRow::Note(r) => self.repos[r].root == root,
            PrRow::Pr(r, _) => self.repos[r].root == root,
        };
        let same = self.pr_rows.iter().position(|row| match *row {
            PrRow::Repo(_) => number.is_none() && at(row),
            PrRow::Note(_) => false,
            PrRow::Pr(r, p) => at(row) && self.pr(r, p).map(|pr| pr.number) == number,
        });
        let near = || {
            let header = self.pr_rows.iter().position(at)?;
            let prs = self.pr_rows[header..]
                .iter()
                .skip(1)
                .take_while(|row| matches!(row, PrRow::Pr(..)) && at(row))
                .count();
            let p = match was {
                Some(PrRow::Pr(_, p)) if prs > 0 => p.min(prs - 1) + 1,
                _ => 0,
            };
            Some(header + p)
        };
        match same.or_else(near) {
            Some(i) => self.pr_list.select(Some(i)),
            None => self.select_pr_row_near(self.pr_list.selected()),
        }
    }

    /// Select the PRs/MRs row `i`, or where it would land past the end; a
    /// note gives way to its header.
    fn select_pr_row_near(&mut self, i: Option<usize>) {
        let Some(i) = i else {
            return;
        };
        let i = i.min(self.pr_rows.len().saturating_sub(1));
        let i = (0..=i)
            .rev()
            .find(|&i| self.pr_rows.get(i).is_some_and(|r| r.selectable()));
        self.pr_list.select(i);
    }

    /// The `p`th PR/MR read for repo `r`.
    pub fn pr(&self, r: usize, p: usize) -> Option<&PullRequest> {
        match self.prs.get(&self.repos.get(r)?.root)? {
            RepoPrs::Prs { prs, .. } => prs.get(p),
            _ => None,
        }
    }

    /// Re-read every repo's PRs/MRs, each on its own background thread, so
    /// one slow repository holds back no other; each result arrives as an
    /// `AppEvent::Prs` as soon as it is in. At most one round of reads runs
    /// at a time. A round is requested when the PRs/MRs panel is shown, when
    /// a repository is added while it is, and on `r` there, never on a
    /// timer. The reads go over the network, so the main loop only receives
    /// the events.
    pub fn request_pr_read(&mut self) {
        if !self.reload {
            return;
        }
        if self.pr_reading() {
            self.pr_read_again = true;
            return;
        }
        self.pr_failed = 0;
        for repo in &self.repos {
            let root = repo.root.clone();
            self.pr_pending.insert(root.clone());
            let (gh, glab, tx) = (self.gh.clone(), self.glab.clone(), self.events.clone());
            std::thread::spawn(move || {
                let result = forge::read_repo(&root, &gh, &glab, FORGE_DEADLINE);
                let _ = tx.send(AppEvent::Prs(PrsRead { root, result }));
            });
        }
    }

    /// Mark `root`'s PRs/MRs as being read, as a round does, for tests of
    /// how that is shown.
    #[cfg(test)]
    pub(crate) fn mark_pr_read_pending(&mut self, root: &Path) {
        self.pr_pending.insert(root.to_path_buf());
    }

    /// How far the PRs/MRs details are scrolled: 0 for a row other than
    /// the one they were scrolled on.
    pub fn pr_details_scroll(&self) -> u16 {
        let (by, on) = &self.pr_scroll;
        if *on == self.pr_selection() { *by } else { 0 }
    }

    /// Scroll the PRs/MRs details by `lines` (down when positive), within
    /// what they hold as last drawn.
    fn scroll_pr_details(&mut self, lines: i32) {
        let max = self.pr_details_view.max;
        let to = (i32::from(self.pr_details_scroll()) + lines).clamp(0, i32::from(max));
        self.pr_scroll = (u16::try_from(to).unwrap_or(0), self.pr_selection());
    }

    /// A round of PR/MR reads is running.
    pub fn pr_reading(&self) -> bool {
        !self.pr_pending.is_empty()
    }

    /// Repo `r`'s PRs/MRs are being read.
    pub fn pr_read_pending(&self, r: usize) -> bool {
        self.repos
            .get(r)
            .is_some_and(|repo| self.pr_pending.contains(&repo.root))
    }

    /// A background read of one repo's PRs/MRs finished. Rounds run one at
    /// a time, so it is the newest; a repo no longer tracked is ignored.
    /// The last one of a round says so if `r` asked for it, and starts the
    /// round asked for meanwhile.
    pub fn on_prs(&mut self, read: PrsRead) {
        self.pr_pending.remove(&read.root);
        let selected = self.pr_selection();
        if self.repos.iter().any(|r| r.root == read.root) {
            self.pr_failed += usize::from(matches!(read.result, RepoPrs::Failed(_)));
            self.prs.insert(read.root, read.result);
        }
        self.prs
            .retain(|root, _| self.repos.iter().any(|r| &r.root == root));
        self.pr_pending
            .retain(|root| self.repos.iter().any(|r| &r.root == root));
        self.rebuild_pr_rows(selected);
        self.reveal_pr_header();
        if self.pr_reading() {
            return;
        }
        if std::mem::take(&mut self.pr_read_again) {
            self.request_pr_read();
        } else if std::mem::take(&mut self.pr_announced)
            // An error stays until it is dealt with.
            && !(self.status.is_error && !self.status.text.is_empty())
        {
            self.info(match self.pr_failed {
                0 => "PRs/MRs read".to_string(),
                n => format!("PRs/MRs read · {} failed", count(n, "repository")),
            });
        }
    }

    /// The status line's message at `now`, and whether it is an error:
    /// the status for as long as `Status::shown` says, else `READING_PRS`
    /// while a read `r` asked for runs.
    pub fn shown_status(&self, now: Instant) -> Option<(&str, bool)> {
        if self.status.shown(now) {
            Some((&self.status.text, self.status.is_error))
        } else if self.pr_announced && self.pr_reading() {
            Some((READING_PRS, false))
        } else {
            None
        }
    }

    /// Re-read the repos from git on a background thread; the result
    /// arrives as `AppEvent::Reload`. At most one runs at a time.
    pub fn request_reload(&mut self) {
        if !self.reload {
            return;
        }
        if self.reloading {
            self.reload_again = true;
            return;
        }
        self.reloading = true;
        let roots = self.repos.iter().map(|r| r.root.clone()).collect();
        let tx = self.events.clone();
        std::thread::spawn(move || {
            let _ = tx.send(AppEvent::Reload(load_all(roots)));
        });
    }

    /// A background reload finished.
    pub fn on_reload(&mut self, loaded: Loaded) {
        self.reloading = false;
        self.apply_loaded(loaded);
        if self.status.text == "Refreshing…" {
            self.info("Refreshed");
        }
        if std::mem::take(&mut self.reload_again) {
            self.request_reload();
        }
    }

    /// Show freshly read repos, keeping the selection on the same path.
    /// Repos untracked meanwhile stay untracked; ones added meanwhile are
    /// kept as they are.
    fn apply_loaded(&mut self, loaded: Loaded) {
        if self.loaded_at.is_some_and(|t| loaded.at < t) {
            return;
        }
        self.loaded_at = Some(loaded.at);
        let mut selected = self.selected_path();
        let was_selected = selected.clone();
        let shown = self.selected_target().ok().flatten();
        // The worktrees of sessions, the selection and the remove popup as
        // last read: their repo and branch, to follow them if moved.
        let popup: Option<PathBuf> = match &self.mode {
            Mode::ConfirmRemove { path, .. } => Some(path.clone()),
            _ => None,
        };
        let mut watched: Vec<PathBuf> = self.sessions.keys().cloned().collect();
        watched.extend(selected.clone());
        watched.extend(popup.clone());
        watched.sort();
        watched.dedup();
        let homes: Vec<(PathBuf, PathBuf, String)> = watched
            .iter()
            .filter_map(|p| {
                let (r, w) = self.find_worktree(p)?;
                let branch = self.repos[r].worktrees[w].branch.clone()?;
                Some((p.clone(), self.repos[r].root.clone(), branch))
            })
            .collect();
        let repo_row = matches!(self.selected_row(), Some(Row::Repo(_)));
        // What the remove popup offers and lists, to tell if it changes.
        let offer = |app: &App| match &app.mode {
            Mode::ConfirmRemove {
                path,
                removing: false,
                ..
            } => app.find_worktree(path).map(|(r, w)| {
                // What it shows, not its file list: a file renamed
                // reads the same, so it's no news.
                let wt = &app.repos[r].worktrees[w];
                let head = wt.unkept.then(|| wt.head.clone());
                (
                    wt.changes_text(),
                    wt.needs_force(),
                    head,
                    wt.unreadable(),
                    wt.prunable,
                )
            }),
            _ => None,
        };
        let offered = offer(self);
        let creating = self.creating_at.lock().unwrap().clone();
        for mut new in loaded.repos {
            new.worktrees.retain(|w| Some(&w.path) != creating.as_ref());
            if let Some(repo) = self.repos.iter_mut().find(|r| r.root == new.root) {
                *repo = new;
            }
        }
        self.details.clear();
        self.rebuild_rows();
        let moves = self.find_moves(&homes);
        for (from, to) in &moves {
            // The same worktree: the selection and its remove popup follow.
            if selected.as_ref() == Some(from) {
                selected = Some(to.clone());
            }
            if let Mode::ConfirmRemove { path, .. } = &mut self.mode
                && path == from
            {
                // Its name and path read differently now: a change.
                *path = to.clone();
                self.confirm_opened = Instant::now();
                self.popup_changed = true;
                self.too_soon = None;
            }
        }
        // The popup changed under the user (Claude's turn ended, say): a
        // key meant for what it showed before mustn't confirm what it
        // shows now, so the guard starts over, and the popup says why.
        // The read the popup asked for as it opened (or one begun before
        // it) only catches up on a stale cache: that's where the popup
        // starts, so the guard starts over but it's no change to report.
        if let (Some(before), Some(now)) = (&offered, offer(self)) {
            let catching_up = loaded.at < self.popup_opened || !self.popup_read;
            if loaded.at >= self.popup_opened {
                self.popup_read = true;
            }
            if *before != now {
                self.confirm_opened = Instant::now();
                // A real change gets its own note, which says why a key
                // was held back; catching up keeps the too-soon note, as
                // that key is still the one it's about.
                // The keys it offers depend on these: a held key they no
                // longer mean the same by mustn't be invited again.
                let same_keys = (before.1, before.3, before.4) == (now.1, now.3, now.4);
                // Our explanation of a refused y was about what it showed
                // then: it no longer holds.
                if std::mem::take(&mut self.popup_explained)
                    && let Mode::ConfirmRemove { error, .. } = &mut self.mode
                {
                    *error = None;
                }
                if !catching_up {
                    self.popup_changed = true;
                    self.too_soon = None;
                } else if !same_keys {
                    self.too_soon = None;
                }
            }
        }
        // The Claude being shown went with its worktree: as after removing
        // it here, the keyboard doesn't go on to whichever is shown next.
        // Always, whatever is shown.
        let (orphans, stopped, note) = self.stop_orphans(&moves, selected.as_ref());
        // Moves of worktrees without a session (the selection's, the
        // popup's) are news too.
        let mut parts: Vec<String> = moves
            .iter()
            .filter(|(from, _)| !orphans.contains(from))
            .map(|(from, to)| moved_note(from, to))
            .collect();
        // So is the selected worktree going (its row just vanishes);
        // one with a session, or the popup's, is told of below.
        if let Some(p) = &was_selected
            && self.find_worktree(p).is_none()
            && !moves.iter().any(|(from, _)| from == p)
            && !orphans.contains(p)
            && popup.as_ref() != Some(p)
            && creating.as_ref() != Some(p)
            // Unknown, not gone, while a repository can't be read.
            && self.repos.iter().all(|r| r.error.is_none())
        {
            parts.push(format!("{} was removed outside meat-proxy", path_name(p)));
        }
        parts.extend(note);
        let note = (!parts.is_empty()).then(|| parts.join("; "));
        if shown.is_some_and(|p| orphans.contains(&p)) {
            self.return_to_pane = false;
            self.set_focus(Focus::Sidebar);
        }
        if let Some(p) = selected {
            self.select_path_as(&p, repo_row);
        }
        // The worktree being confirmed may have gone meanwhile.
        // (Unless git is removing it: that reports back itself.)
        if let Mode::ConfirmRemove {
            path,
            removing: false,
            ..
        } = &self.mode
            && self.find_worktree(path).is_none()
        {
            // One message with both facts, in place of the orphan one,
            // unless that one names others too: then both.
            let path = path.clone();
            let others = orphans.iter().any(|p| *p != path);
            let mut text = removed_meanwhile(&path, stopped.contains(&path));
            self.mode = Mode::Normal;
            if others && let Some(note) = &note {
                text = if orphans.contains(&path) {
                    note.clone()
                } else {
                    format!("{text}; {note}")
                };
            }
            self.info(text);
        } else if let Some(note) = note {
            self.info(note);
        }
        self.ensure_focus_valid();
    }

    /// Worktrees with sessions that were moved outside (`git worktree
    /// move`), found by their branch in the same repo, as (from, to).
    /// `homes` are the sessions' (path, repo, branch) as last read. Their
    /// Claude can't follow (it keeps its folder's path), so they're
    /// stopped as orphans, but said to be moved rather than removed.
    fn find_moves(&self, homes: &[(PathBuf, PathBuf, String)]) -> Vec<(PathBuf, PathBuf)> {
        homes
            .iter()
            .filter(|(from, ..)| self.find_worktree(from).is_none())
            .filter_map(|(from, root, branch)| {
                let repo = self.repos.iter().find(|r| &r.root == root)?;
                let to = repo
                    .worktrees
                    .iter()
                    .find(|w| w.branch.as_ref() == Some(branch))?;
                Some((from.clone(), to.path.clone()))
            })
            .collect()
    }

    /// Stop the sessions of worktrees that git no longer lists (removed
    /// outside meat-proxy), which no row could reach any more. Not while
    /// a repository can't be read: its worktrees are unknown, not gone.
    /// Those in `moves` were moved rather than removed. Returns them all,
    /// stopped now or not, those stopped now, and what to say of them.
    fn stop_orphans(
        &mut self,
        moves: &[(PathBuf, PathBuf)],
        selected: Option<&PathBuf>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>, Option<String>) {
        if self.repos.iter().any(|r| r.error.is_some()) {
            return (vec![], vec![], None);
        }
        let mut orphans: Vec<PathBuf> = self
            .sessions
            .keys()
            .filter(|p| self.find_worktree(p).is_none())
            .cloned()
            .collect();
        orphans.sort();
        // One already stopping was stopped here (by a removal), which said so.
        let news: Vec<PathBuf> = orphans
            .iter()
            .filter(|p| !matches!(self.sessions[*p].state, State::Stopping))
            .cloned()
            .collect();
        let exited = news
            .iter()
            .filter(|p| matches!(self.sessions[*p].state, State::Exited(_)))
            .count();
        let stopped: Vec<PathBuf> = orphans
            .iter()
            .filter(|p| self.stop_session(p))
            .cloned()
            .collect();
        // Every one goes, Claude running or not (an exited one is just
        // dropped): say so for each, and how many were stopped.
        let moved_to = |p: &PathBuf| moves.iter().find(|(f, _)| f == p).map(|(_, t)| t);
        let mut parts: Vec<String> = news
            .iter()
            .filter_map(|p| moved_to(p).map(|t| moved_note(p, t)))
            .collect();
        let removed: Vec<String> = news
            .iter()
            .filter(|p| moved_to(p).is_none())
            .map(|p| path_name(p))
            .collect();
        match removed.as_slice() {
            [] => {}
            [one] => parts.push(format!("{one} was removed outside meat-proxy")),
            many => parts.push(format!(
                "{} were removed outside meat-proxy",
                many.join(", ")
            )),
        }
        let mut note = parts.join("; ");
        match stopped.len() {
            0 => {}
            1 => note.push_str(" · Claude stopped"),
            n => note.push_str(&format!(" · {} stopped", count(n, "Claude session"))),
        }
        // Its pane, with what Claude last printed, goes too.
        match exited {
            0 => {}
            // "its" only when one worktree is named.
            1 if news.len() == 1 => note.push_str(" · its exited Claude closed"),
            1 => note.push_str(" · 1 exited Claude closed"),
            n => note.push_str(&format!(" · {n} exited Claude sessions closed")),
        }
        // Claude keeps the folder's old path, so it can't go along.
        // ⏎ starts a new one only where the selection followed it.
        let moved: Vec<&PathBuf> = stopped.iter().filter_map(moved_to).collect();
        if !moved.is_empty() {
            note.push_str(if moved.iter().any(|t| Some(*t) == selected) {
                " (Claude can't follow a move; ⏎ starts a new one)"
            } else {
                " (Claude can't follow a move)"
            });
        }
        (orphans, stopped, (!note.is_empty()).then_some(note))
    }

    /// The (repo, worktree) indices of the worktree at `path`.
    pub fn find_worktree(&self, path: &Path) -> Option<(usize, usize)> {
        self.repos.iter().enumerate().find_map(|(r, repo)| {
            let w = repo.worktrees.iter().position(|w| w.path == path)?;
            Some((r, w))
        })
    }

    fn find_repo(&self, root: &Path) -> Option<usize> {
        self.repos.iter().position(|r| r.root == root)
    }

    /// The path whose session the right side shows: the selected worktree,
    /// or for a repository row its main worktree (so both rows share one
    /// session).
    pub fn selected_target(&self) -> Result<Option<PathBuf>, String> {
        Ok(match self.selected_row() {
            None => None,
            Some(Row::Worktree(r, w)) => {
                let wt = &self.repos[r].worktrees[w];
                // A session started before the folder went stays reachable.
                if wt.prunable && !self.sessions.contains_key(&wt.path) {
                    return Err("Its folder is missing · press d to clean it up".into());
                }
                Some(wt.path.clone())
            }
            Some(Row::Repo(r)) => Some(self.repo_target(r)),
        })
    }

    fn repo_target(&self, r: usize) -> PathBuf {
        let repo = &self.repos[r];
        repo.worktrees
            .iter()
            .find(|w| w.is_main)
            .map_or_else(|| repo.root.clone(), |w| w.path.clone())
    }

    /// The session the right side shows: none on the PRs/MRs panel, which
    /// has no pane.
    pub fn shown_session(&self) -> Option<&PaneSession> {
        if self.panel == Panel::Prs {
            return None;
        }
        self.sessions.get(&self.selected_target().ok().flatten()?)
    }

    pub fn shown_session_mut(&mut self) -> Option<&mut PaneSession> {
        if self.panel == Panel::Prs {
            return None;
        }
        let path = self.selected_target().ok().flatten()?;
        self.sessions.get_mut(&path)
    }

    /// Every focus change goes through here: it tells Claude (if it asked
    /// for focus reports), clears the attention badge on entry, and
    /// refreshes git counts (in the background) on the way out.
    pub fn set_focus(&mut self, focus: Focus) {
        if self.focus == focus {
            return;
        }
        self.focus = focus;
        if let Some(s) = self.shown_session_mut() {
            if s.lock().callbacks().focus_reporting {
                let report = if focus == Focus::Pane {
                    "\x1b[I"
                } else {
                    "\x1b[O"
                };
                s.send(report.as_bytes().to_vec());
            }
            if focus == Focus::Pane {
                s.attention = false;
                s.unseen = false;
                let id = s.id;
                self.notifier.cancel(id);
            }
        }
        if focus == Focus::Sidebar {
            self.request_reload();
        }
    }

    /// Return focus to the sidebar if the pane can't have it (no session
    /// shown, or a popup is open). A popup or ⌥ command that took it from
    /// the pane gives it back when done, if a session is shown then.
    pub fn ensure_focus_valid(&mut self) {
        let popup = !matches!(self.mode, Mode::Normal);
        if self.focus == Focus::Pane && (popup || self.shown_session().is_none()) {
            self.return_to_pane = popup;
            self.set_focus(Focus::Sidebar);
        } else if self.return_to_pane && !popup {
            self.return_to_pane = false;
            if self.shown_session().is_some() {
                self.set_focus(Focus::Pane);
            }
        }
    }

    /// The spinner frame, from the clock so it turns at a steady speed
    /// however many events arrive.
    pub fn spinner_frame(&self) -> usize {
        (self.started.elapsed().as_millis() / 100) as usize
    }

    /// Something on screen moves: a creation, a session printing, or a
    /// PR/MR read's spinner.
    pub fn animating(&self) -> bool {
        self.busy.is_some()
            || (self.panel == Panel::Prs && self.pr_reading())
            || matches!(self.mode, Mode::ConfirmRemove { removing: true, .. })
            || self.sessions.values().any(PaneSession::working)
    }

    /// The shown session is mid-frame (synchronized output) and began it
    /// less than `cap` ago, so drawing now would show a half-drawn frame.
    pub fn sync_gated(&self, cap: Duration) -> bool {
        self.shown_session()
            .and_then(|s| s.lock().callbacks().sync_since)
            .is_some_and(|t| t.elapsed() < cap)
    }

    pub fn selected_row(&self) -> Option<Row> {
        self.list.selected().and_then(|i| self.rows.get(i).copied())
    }

    /// Open the selected PR/MR in the browser with macOS `open`, the only
    /// action on a PR/MR: checking one out or creating a worktree from it is
    /// not done. A repo header has nothing to open: it says so. `open_url`
    /// reports what goes wrong.
    fn open_selected_pr(&mut self) {
        let Some(PrRow::Pr(r, p)) = self.selected_pr_row() else {
            if self.repos.is_empty() {
                self.info(NO_REPOS);
            } else if self.selected_pr_row().is_some() {
                self.instruct("Select a PR/MR to open it");
            }
            return;
        };
        let Some(pr) = self.pr(r, p) else {
            return;
        };
        let (url, name) = (pr.url.clone(), format!("{}{}", pr.forge.sign(), pr.number));
        match open_url(&self.opener, &url, self.events.clone()) {
            Ok(()) => self.info(format!("Opened {name} in the browser")),
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    pub fn selected_pr_row(&self) -> Option<PrRow> {
        self.pr_list
            .selected()
            .and_then(|i| self.pr_rows.get(i).copied())
    }

    /// Show `panel` in the sidebar. The pane's selection and the text
    /// selected in it belong to the Worktrees panel's session. Switching
    /// to the PRs/MRs panel, which hides the session, moves focus to the
    /// sidebar first, so Claude is told it lost focus; `ensure_focus_valid`
    /// runs too late for that.
    fn set_panel(&mut self, panel: Panel) {
        if self.panel == panel {
            return;
        }
        if panel == Panel::Prs {
            self.set_focus(Focus::Sidebar);
        }
        self.panel = panel;
        self.selection = None;
        // A message that tells you to press `1` has been followed: what's
        // left of it stays. One for the other panel's rows no longer applies.
        if panel == Panel::Worktrees && self.status.says_press_1(Instant::now()) {
            let then = self.status.on_1.take().unwrap_or_default();
            self.info(then);
        } else if self.status.only_on.is_some_and(|p| p != panel) {
            self.info("");
        }
        if panel == Panel::Prs {
            self.reveal_pr_header();
            self.request_pr_read();
        }
    }

    fn selected_repo(&self) -> Option<usize> {
        match self.selected_row()? {
            Row::Repo(r) | Row::Worktree(r, _) => Some(r),
        }
    }

    fn selected_path(&self) -> Option<PathBuf> {
        match self.selected_row()? {
            Row::Repo(r) => Some(self.repos[r].root.clone()),
            Row::Worktree(r, w) => Some(self.repos[r].worktrees[w].path.clone()),
        }
    }

    /// Select the worktree row for `path`, else a repository row.
    fn select_path(&mut self, path: &Path) {
        self.select_path_as(path, false);
    }

    /// Select the row for `path`, preferring a repository row if
    /// `repo_row` (a repo's root and its main worktree share a path).
    fn select_path_as(&mut self, path: &Path, repo_row: bool) {
        let matches = |row: &Row, want_repo: bool| match *row {
            Row::Worktree(r, w) => !want_repo && self.repos[r].worktrees[w].path == path,
            Row::Repo(r) => want_repo && self.repos[r].root == path,
        };
        let idx = (self.rows.iter().position(|row| matches(row, repo_row)))
            .or_else(|| self.rows.iter().position(|row| matches(row, !repo_row)));
        if let Some(i) = idx {
            self.list.select(Some(i));
        }
    }

    /// Show `prompt` as the worktree at `path`'s prompt.
    #[cfg(test)]
    pub fn set_prompt(&mut self, path: &Path, prompt: &str) {
        self.details.insert(
            path.to_path_buf(),
            Details {
                last_commit: None,
                prompt: Some(prompt.into()),
            },
        );
    }

    /// Details for the selected worktree, computing them on first access.
    pub fn details(&mut self, repo: usize, wt: usize) -> &Details {
        let root = self.repos[repo].root.clone();
        let w = &self.repos[repo].worktrees[wt];
        self.details
            .entry(w.path.clone())
            .or_insert_with(|| Details {
                last_commit: git::last_commit(&w.path),
                prompt: w
                    .branch
                    .as_deref()
                    .and_then(|b| git::branch_description(&root, b)),
            })
    }

    /// Move the shown panel's selection by `delta` rows, wrapping around.
    fn move_selection(&mut self, delta: isize) {
        let (len, list) = self.shown_list();
        if len == 0 {
            return;
        }
        let cur = list.selected().unwrap_or(0) as isize;
        let next = (1..=len as isize)
            .map(|step| (cur + delta * step).rem_euclid(len as isize) as usize)
            .find(|&i| self.selectable(i));
        self.shown_list().1.select(next);
    }

    /// Move the PRs/MRs selection `delta` rows that can hold it (down when
    /// positive), stopping at either end rather than wrapping: the wheel
    /// over the list. The list follows the selection.
    fn wheel_pr_selection(&mut self, delta: isize) {
        let Some(mut at) = self.pr_list.selected() else {
            return;
        };
        let selectable = |i: &usize| self.pr_rows.get(*i).is_some_and(|r| r.selectable());
        for _ in 0..delta.unsigned_abs() {
            let next = if delta > 0 {
                (at + 1..self.pr_rows.len()).find(selectable)
            } else {
                (0..at).rev().find(selectable)
            };
            match next {
                Some(i) => at = i,
                None => break,
            }
        }
        self.pr_list.select(Some(at));
    }

    /// Set where the sidebar is on screen, before a frame. When its height
    /// changes (a resize), a selected header's rows are brought into view
    /// again, as after a jump to it.
    pub fn set_sidebar_rect(&mut self, rect: Rect) {
        let resized = self.sidebar_rect.is_some_and(|r| r.height != rect.height);
        self.sidebar_rect = Some(rect);
        if resized {
            self.reveal_pr_header();
        }
    }

    /// Scroll the PRs/MRs list so that a selected header shows as many of
    /// its rows (its PRs/MRs or its note) under it as fit, after a jump to
    /// it: `2`, `J`/`K`, `g`/`G`, an added repo, a read, a resize. Moving
    /// row by row (or with the wheel) scrolls only as far as the
    /// selection.
    fn reveal_pr_header(&mut self) {
        let Some(i) = self.pr_list.selected().filter(|_| self.panel == Panel::Prs) else {
            return;
        };
        let Some(&PrRow::Repo(r)) = self.pr_rows.get(i) else {
            return;
        };
        let visible = self
            .sidebar_rect
            .map_or(0, |a| usize::from(a.height.saturating_sub(2)));
        let rows = self.pr_rows[i + 1..]
            .iter()
            .take_while(|row| matches!(row, PrRow::Note(x) | PrRow::Pr(x, _) if *x == r))
            .count();
        let end = i + 1 + rows;
        let offset = self.pr_list.offset();
        if i < offset || (visible > 0 && end > offset + visible) {
            *self.pr_list.offset_mut() = end.saturating_sub(visible).min(i);
        }
    }

    /// The shown panel's row `i` can hold the selection.
    fn selectable(&self, i: usize) -> bool {
        self.panel == Panel::Worktrees || self.pr_rows.get(i).is_some_and(|r| r.selectable())
    }

    /// The shown panel's row count and selection.
    fn shown_list(&mut self) -> (usize, &mut ListState) {
        match self.panel {
            Panel::Worktrees => (self.rows.len(), &mut self.list),
            Panel::Prs => (self.pr_rows.len(), &mut self.pr_list),
        }
    }

    /// Select the first (`false`) or last (`true`) row of the shown panel.
    fn select_end(&mut self, last: bool) {
        let (len, _) = self.shown_list();
        let i = if last {
            (0..len).rev().find(|&i| self.selectable(i))
        } else {
            (len > 0).then_some(0)
        };
        self.shown_list().1.select(i);
        self.reveal_pr_header();
    }

    /// Move to the next (`delta` 1) or previous (-1) worktree row,
    /// passing over repository rows and wrapping around.
    fn move_to_worktree(&mut self, delta: isize) {
        let len = self.rows.len() as isize;
        let cur = self.list.selected().unwrap_or(0) as isize;
        let next = (1..=len)
            .map(|step| (cur + delta * step).rem_euclid(len) as usize)
            .find(|&i| matches!(self.rows[i], Row::Worktree(..)));
        if let Some(i) = next {
            self.list.select(Some(i));
        }
    }

    /// Jump to the next/previous repository header.
    fn jump_repo(&mut self, forward: bool) {
        let headers: Vec<usize> = match self.panel {
            Panel::Worktrees => (self.rows.iter().enumerate())
                .filter(|(_, r)| matches!(r, Row::Repo(_)))
                .map(|(i, _)| i)
                .collect(),
            Panel::Prs => (self.pr_rows.iter().enumerate())
                .filter(|(_, r)| matches!(r, PrRow::Repo(_)))
                .map(|(i, _)| i)
                .collect(),
        };
        let (_, list) = self.shown_list();
        let cur = list.selected().unwrap_or(0);
        let next = if forward {
            headers.iter().find(|&&i| i > cur).or(headers.first())
        } else {
            headers.iter().rev().find(|&&i| i < cur).or(headers.last())
        };
        if let Some(&i) = next {
            list.select(Some(i));
        }
        self.reveal_pr_header();
    }

    /// Enter on `path`: focus its running session, or start one (in the
    /// pane, or a Ghostty window in window mode). An exited session
    /// restarts in the pane even in window mode, as it's on screen.
    fn launch(&mut self, path: PathBuf, session: Session) -> Action {
        let state = self.sessions.get(&path).map(|s| &s.state);
        match state {
            Some(State::Running) => {
                self.set_focus(Focus::Pane);
                Action::None
            }
            Some(State::Stopping) => {
                self.info("Still stopping Claude…");
                Action::None
            }
            None if self.open_in_window => Action::OpenWindow(path, session),
            _ => Action::StartPane {
                path,
                session,
                focus: true,
            },
        }
    }

    /// Handle one event, then apply the action it led to, before the next
    /// event: keys typed right after an Enter that starts Claude go to
    /// Claude. True to quit.
    pub fn handle(&mut self, ev: AppEvent) -> anyhow::Result<bool> {
        let action = match ev {
            AppEvent::Term(Event::Key(key))
                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
            {
                self.on_key(key)
            }
            AppEvent::Term(Event::Paste(text)) => {
                self.on_paste(&text);
                Action::None
            }
            // Resizes need nothing: the next frame uses the new size.
            AppEvent::Term(Event::Mouse(m)) => {
                self.on_mouse(m);
                Action::None
            }
            AppEvent::Term(Event::FocusGained) => {
                self.on_window_focus(true);
                Action::None
            }
            AppEvent::Term(Event::FocusLost) => {
                self.on_window_focus(false);
                Action::None
            }
            AppEvent::Term(_) => Action::None,
            AppEvent::Pty(ev) => {
                self.on_pty(ev);
                Action::None
            }
            AppEvent::Hook(ev) => {
                self.on_hook(ev);
                Action::None
            }
            AppEvent::Reload(loaded) => {
                self.on_reload(loaded);
                Action::None
            }
            AppEvent::Prs(read) => {
                self.on_prs(read);
                Action::None
            }
            AppEvent::Removed { path, result } => {
                self.after_remove(&path, result);
                Action::None
            }
            AppEvent::Opened(failure) => {
                if let Some(line) = failure {
                    self.error(line);
                }
                Action::None
            }
            AppEvent::InputError(e) => anyhow::bail!("terminal input failed: {e}"),
        };
        let quit = self.apply(action);
        // The PRs/MRs details' scroll goes with the row it was made on.
        if self.pr_scroll.1.is_some() && self.pr_scroll.1 != self.pr_selection() {
            self.pr_scroll = (0, None);
        }
        Ok(quit)
    }

    /// Carry out an action. True to quit.
    pub fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::None => {}
            Action::Quit => return true,
            Action::StartPane {
                path,
                session,
                focus,
            } => self.start_pane(path, session, focus),
            Action::OpenWindow(path, session) => {
                let name = path_name(&path);
                let also = self.sessions.get(&path).is_some_and(|s| s.is_running());
                match claude::open_ghostty_window(&path, &session) {
                    Ok(()) if also => self.info(format!(
                        "Opened Ghostty window · {name} · a pane session is also running here"
                    )),
                    Ok(()) => self.info(format!("Opened Ghostty window · {name}")),
                    Err(e) => self.error(format!("{e:#} · {name}")),
                }
            }
        }
        false
    }

    /// Start Claude in the pane for `path` (for `Action::StartPane`).
    /// Without `focus` it starts in the background with the attention
    /// badge.
    pub fn start_pane(&mut self, path: PathBuf, session: Session, focus: bool) {
        let name = path_name(&path);
        // With the PRs/MRs panel shown the user has moved on: no pane to
        // focus, and the session starts with its badge.
        let focus = focus && self.panel == Panel::Worktrees;
        if self
            .sessions
            .get(&path)
            .is_some_and(|s| !matches!(s.state, State::Exited(_)))
        {
            return;
        }
        let size = self.pane_size.unwrap_or((24, 80));
        let id = self.next_session_id;
        self.next_session_id += 1;
        let target = self.hooks.as_ref().map(|(exe, sock)| HookTarget {
            exe: exe.clone(),
            sock: sock.clone(),
            id,
        });
        let spawned = (self.spawner)(
            id,
            &path,
            &session,
            size,
            self.events.clone(),
            target.as_ref(),
        );
        match spawned {
            Ok(mut s) => {
                // How the last one ended is no longer news.
                if self.status.about.as_deref() == Some(path.as_path()) {
                    self.info("");
                }
                s.attention = !focus;
                // Replaces an exited session in the same slot.
                self.sessions.insert(path.clone(), s);
                if focus {
                    if self.selected_target().ok().flatten().as_ref() != Some(&path) {
                        self.select_path(&path);
                    }
                    self.set_focus(Focus::Pane);
                }
            }
            Err(e) => self.error(format!("{e:#} · {name}")),
        }
        // The new session may not be the one shown (no row has its path),
        // or a popup may be open.
        self.ensure_focus_valid();
    }

    /// Output or exit from a session's threads.
    pub fn on_pty(&mut self, ev: PtyEvent) {
        let shown = self.shown_session().map(|s| s.id);
        let focused = self.focus == Focus::Pane;
        let window_focused = self.window_focused;
        match ev {
            PtyEvent::Output(id) => {
                let Some(s) = self.sessions.values_mut().find(|s| s.id == id) else {
                    return;
                };
                // Before locking: output parsed after this sends a new event.
                s.clear_wake();
                s.observe(Instant::now());
                let (bell, clipboard) = {
                    let mut p = s.lock();
                    let hooks = p.callbacks_mut();
                    (std::mem::take(&mut hooks.bell), hooks.clipboard.take())
                };
                let is_shown = shown == Some(id);
                // Claude rings when it finishes a turn too: a finished
                // turn not yet looked at says more than the bell (and one
                // that settles later clears it, see `PaneSession::settle`).
                let watched = is_shown && focused && window_focused;
                let rang =
                    (bell && !watched && !(s.unseen && !s.working())).then(|| path_name(&s.path));
                if rang.is_some() {
                    s.attention = true;
                    // With hooks a bell never notifies: they say more.
                    if !s.hooks_live() && !is_visible(window_focused, shown, id) {
                        let now = Instant::now();
                        let note = Self::note(&self.repos, s, notify::Kind::NeedsYou, None);
                        self.notifier.push(note, now + SETTLE + notify::HOLD);
                    }
                }
                if let Some(data) = clipboard
                    && is_shown
                {
                    self.clipboard_out.push(data);
                }
                if let Some(name) = rang {
                    self.info(format!("Claude in {name} needs you"));
                }
                self.settle_sessions(Instant::now());
            }
            PtyEvent::Exited(id, info) => {
                let Some(path) = self
                    .sessions
                    .iter()
                    .find(|(_, s)| s.id == id)
                    .map(|(p, _)| p.clone())
                else {
                    return;
                };
                let name = path_name(&path);
                let was = self.focus;
                let s = self.sessions.get_mut(&path).expect("found above");
                s.state = State::Exited(info.clone());
                s.activity = Activity::Idle;
                // Nothing left to stop: its exit message says what happened.
                if matches!(&self.mode, Mode::ConfirmStop { path: p } if *p == path) {
                    self.mode = Mode::Normal;
                }
                let s = self.sessions.get_mut(&path).expect("found above");
                if s.close_on_exit {
                    self.sessions.remove(&path);
                    // A removed worktree's message already says so.
                    if self.find_worktree(&path).is_some() {
                        self.session_info(&path, format!("Stopped Claude in {name}"));
                    }
                } else if info.success {
                    self.session_info(&path, format!("Claude in {name} exited"));
                    if shown == Some(id) && focused {
                        self.set_focus(Focus::Sidebar);
                    }
                } else {
                    self.session_error(&path, format!("Claude in {name} {}", info.describe()));
                }
                self.ensure_focus_valid();
                // Moving focus to the sidebar has already reloaded.
                if self.focus == was {
                    self.request_reload();
                }
            }
        }
    }

    /// Settle each session's activity from its screen as of `now`, and
    /// report what changed. Called on output and from `poll`, as a turn's
    /// end may print nothing more.
    pub fn settle_sessions(&mut self, now: Instant) {
        let changes: Vec<(SessionId, Change)> = self
            .sessions
            .values_mut()
            .filter_map(|s| Some((s.id, s.settle(now)?)))
            .collect();
        for (id, change) in changes {
            self.report(id, change, None, now);
        }
    }

    /// A Claude Code hook reported on a session. Unknown sessions (an
    /// exited process's late hooks) are ignored.
    pub fn on_hook(&mut self, ev: HookEvent) {
        let now = Instant::now();
        let Some(s) = self.sessions.values_mut().find(|s| s.id == ev.session) else {
            return;
        };
        if let Some(change) = s.on_hook(ev.kind, &ev.detail, now) {
            let tool = (change == Change::Waiting && !ev.detail.is_empty()).then_some(ev.detail);
            self.report(ev.session, change, tool, now);
        }
    }

    /// The user can see this session: it's shown and the window has focus.
    fn visible(&self, id: SessionId) -> bool {
        is_visible(self.window_focused, self.shown_session().map(|s| s.id), id)
    }

    /// Tell the user about a session's change, when they aren't watching
    /// it (every turn that ends on an error goes on the status line), and
    /// queue a desktop notification when they can't see it. `tool` is the
    /// tool a permission request is for.
    fn report(&mut self, id: SessionId, change: Change, tool: Option<String>, now: Instant) {
        let visible = self.visible(id);
        let watched = visible && self.focus == Focus::Pane;
        let Some(s) = self.sessions.values_mut().find(|s| s.id == id) else {
            return;
        };
        let name = path_name(&s.path);
        let mut note = None;
        match change {
            Change::Started => self.notifier.cancel(id),
            Change::Finished(outcome) => {
                s.unseen = !watched;
                // Its turn likely changed files or commits: re-read git so
                // the +N, icons and details catch up.
                self.reload_after_turn = true;
                let kind = match outcome {
                    Outcome::Done => notify::Kind::Done,
                    Outcome::Error => notify::Kind::Error,
                };
                if !visible {
                    let detail = s.last_error.clone().filter(|_| outcome == Outcome::Error);
                    let n = Self::note(&self.repos, s, kind, detail);
                    self.notifier.push(n, now);
                }
                note = match outcome {
                    Outcome::Error => Some((format!("Claude in {name} hit an error"), true)),
                    Outcome::Done if !watched => Some((format!("Claude in {name} is done"), false)),
                    Outcome::Done => None,
                };
            }
            Change::Waiting => {
                if !watched {
                    s.attention = true;
                    note = Some((format!("Claude in {name} needs you"), false));
                }
                if !visible {
                    let n = Self::note(&self.repos, s, notify::Kind::NeedsYou, tool);
                    self.notifier.push(n, now + notify::HOLD);
                }
            }
        }
        if std::mem::take(&mut self.reload_after_turn) {
            self.request_reload();
        }
        match note {
            Some((text, true)) => self.error(text),
            Some((text, false)) => self.info(text),
            None => {}
        }
    }

    /// A notification about session `s`.
    fn note(repos: &[Repo], s: &PaneSession, kind: notify::Kind, detail: Option<String>) -> Note {
        let repo = repos
            .iter()
            .find(|r| r.root == s.path || r.worktrees.iter().any(|w| w.path == s.path))
            .map(Repo::name);
        Note {
            session: s.id,
            kind,
            name: path_name(&s.path),
            repo,
            detail,
        }
    }

    /// The notifications due by `now` that still hold, as bytes for the
    /// outer terminal, one sequence each.
    pub fn take_notification(&mut self, now: Instant) -> Option<Vec<u8>> {
        let shown = self.shown_session().map(|s| s.id);
        let window_focused = self.window_focused;
        let sessions = &self.sessions;
        let notes = self.notifier.take(now, |n| {
            let Some(s) = sessions.values().find(|s| s.id == n.session) else {
                return Verdict::Drop;
            };
            if !s.is_running() || is_visible(window_focused, shown, s.id) {
                return Verdict::Drop;
            }
            let outcome = match n.kind {
                notify::Kind::NeedsYou => {
                    return if s.activity == Activity::Waiting || s.attention {
                        Verdict::Send
                    } else {
                        Verdict::Drop
                    };
                }
                notify::Kind::Done => Outcome::Done,
                notify::Kind::Error => Outcome::Error,
            };
            if s.activity != Activity::Idle || s.last_turn != Some(outcome) {
                Verdict::Drop
            } else if !s.hooks_confirmed() {
                // A hook's "done" waits until the screen agrees.
                Verdict::Wait
            } else {
                Verdict::Send
            }
        });
        let method = self.notifier.method;
        let bytes: Vec<u8> = notes
            .iter()
            .filter_map(|n| notify::encode(method, n))
            .flatten()
            .collect();
        (!bytes.is_empty()).then_some(bytes)
    }

    /// The outer terminal's window gained or lost focus. The shown Claude
    /// hears of it if the pane has the keyboard; on gain, it counts as
    /// looked at.
    pub fn on_window_focus(&mut self, focused: bool) {
        self.window_focused = focused;
        if self.focus != Focus::Pane {
            return;
        }
        let Some(s) = self.shown_session_mut() else {
            return;
        };
        if s.lock().callbacks().focus_reporting {
            let report = if focused { "\x1b[I" } else { "\x1b[O" };
            s.send(report.as_bytes().to_vec());
        }
        if focused {
            s.attention = false;
            s.unseen = false;
            let id = s.id;
            self.notifier.cancel(id);
        }
    }

    /// The mouse: over the pane it is Claude's if Claude reads the mouse
    /// (its fullscreen renderer scrolls, selects and copies by itself).
    /// Otherwise the wheel scrolls the pane's history and a drag in the
    /// pane selects text and copies it on release. A click on a sidebar
    /// row selects it. Under a popup only a release counts, so a drag
    /// that a popup interrupted still ends.
    fn on_mouse(&mut self, m: MouseEvent) {
        if self.forward_mouse(&m) {
            self.ensure_focus_valid();
            return;
        }
        if m.kind == MouseEventKind::Up(MouseButton::Left) {
            self.finish_selection();
            return;
        }
        if matches!(self.mode, Mode::Help) {
            let (_, max) = self.help_view;
            match m.kind {
                MouseEventKind::ScrollUp => self.help_scroll = self.help_scroll.saturating_sub(3),
                MouseEventKind::ScrollDown => self.help_scroll = (self.help_scroll + 3).min(max),
                _ => {}
            }
        }
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
        let at = ratatui::layout::Position {
            x: m.column,
            y: m.row,
        };
        let over_pane = self.pane_rect.is_some_and(|r| r.contains(at));
        let over_sidebar = self.sidebar_rect.is_some_and(|r| r.contains(at));
        let over_rail = self.rail_rect.is_some_and(|r| r.contains(at));
        let over_details =
            self.panel == Panel::Prs && self.details_rect.is_some_and(|r| r.contains(at));
        match m.kind {
            // Before the click-to-pane rule: mouse input works with either
            // focus, and a rail click from the pane must reach `set_panel`.
            MouseEventKind::Down(MouseButton::Left) if over_rail => self.click_rail(m.row),
            MouseEventKind::ScrollUp if over_pane => self.scroll_shown(3),
            MouseEventKind::ScrollDown if over_pane => self.scroll_shown(-3),
            MouseEventKind::ScrollUp if over_details => self.scroll_pr_details(-3),
            MouseEventKind::ScrollDown if over_details => self.scroll_pr_details(3),
            // The Worktrees list keeps the wheel to itself (it does
            // nothing there); PR/MR lists are long.
            MouseEventKind::ScrollUp if over_sidebar && self.panel == Panel::Prs => {
                self.wheel_pr_selection(-3)
            }
            MouseEventKind::ScrollDown if over_sidebar && self.panel == Panel::Prs => {
                self.wheel_pr_selection(3)
            }
            MouseEventKind::Down(MouseButton::Left) if over_pane => {
                self.selection = None;
                if let Some((session, pos)) = self.pane_position(m.column, m.row) {
                    self.selection = Some(Selection {
                        session,
                        anchor: pos,
                        head: pos,
                        dragging: true,
                    });
                    self.set_focus(Focus::Pane);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if over_sidebar => {
                self.selection = None;
                self.click_sidebar(m.row);
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_selection(m.column, m.row),
            _ => {}
        }
        self.ensure_focus_valid();
    }

    /// Where a key scrolls the help to, if the help doesn't fit and the key
    /// is one that scrolls it (↑ ↓ j k, PgUp PgDn space, Home End g G).
    fn help_scroll_key(&self, key: &KeyEvent) -> Option<u16> {
        let (rows, max) = self.help_view;
        if max == 0
            || key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
        {
            return None;
        }
        let at = self.help_scroll;
        let page = rows.saturating_sub(1).max(1);
        let to = match key.code {
            KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => at + 1,
            KeyCode::PageUp => at.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') => at + page,
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => max,
            _ => return None,
        };
        Some(to.min(max))
    }

    /// Pass `m` to the Claude it belongs to: the one shown, if it reads the
    /// mouse and `m` is over the pane, or the one holding a button. A press
    /// also gives it the keyboard. True if `m` was Claude's.
    fn forward_mouse(&mut self, m: &MouseEvent) -> bool {
        let Some(r) = self.pane_rect.filter(|r| r.width > 0 && r.height > 0) else {
            return false;
        };
        let at = ratatui::layout::Position {
            x: m.column,
            y: m.row,
        };
        let claude_over_pane = || {
            let s = self.shown_session()?;
            let over = matches!(self.mode, Mode::Normal) && r.contains(at);
            (over && s.reads_mouse()).then_some(s.id)
        };
        let Some(id) = self.mouse_held.or_else(claude_over_pane) else {
            return false;
        };
        let Some(s) = self.sessions.values_mut().find(|s| s.id == id) else {
            self.mouse_held = None;
            return false;
        };
        let col = m.column.saturating_sub(r.x).min(r.width - 1);
        let row = m.row.saturating_sub(r.y).min(r.height - 1);
        s.send_mouse(m, col, row);
        match m.kind {
            MouseEventKind::Down(button) => {
                if button == MouseButton::Left {
                    // A click can answer a question.
                    s.note_input(Instant::now());
                }
                self.mouse_held = Some(id);
                self.selection = None;
                self.set_focus(Focus::Pane);
            }
            MouseEventKind::Up(_) => self.mouse_held = None,
            _ => {}
        }
        true
    }

    /// Scroll the shown session back (positive) or forward (negative).
    fn scroll_shown(&mut self, lines: isize) {
        if let Some(s) = self.shown_session_mut() {
            s.scroll(lines);
        }
    }

    /// The shown session and the (line, column) of a screen cell in its
    /// pane, clamped into the pane. An exited session's banner covers the
    /// last row, so that row's hidden text can't be selected.
    fn pane_position(&self, x: u16, y: u16) -> Option<(SessionId, (i64, u16))> {
        let r = self.pane_rect?;
        let s = self.shown_session()?;
        let exited = matches!(s.state, State::Exited(_));
        let rows = r.height.saturating_sub(u16::from(exited));
        if r.width == 0 || rows == 0 {
            return None;
        }
        let col = x.saturating_sub(r.x).min(r.width - 1);
        let row = y.saturating_sub(r.y).min(rows - 1);
        let scrolled = s.lock().screen().scrollback() as i64;
        Some((s.id, (i64::from(row) - scrolled, col)))
    }

    /// Extend the selection to the cell under the mouse, while its session
    /// is shown. Dragging past the top or bottom edge scrolls.
    fn drag_selection(&mut self, x: u16, y: u16) {
        let Some(sel) = self.selection.filter(|s| s.dragging) else {
            return;
        };
        let (Some(r), Some(s)) = (self.pane_rect, self.shown_session_mut()) else {
            return;
        };
        if s.id != sel.session {
            return;
        }
        if y < r.y {
            s.scroll(1);
        } else if y >= r.bottom() {
            s.scroll(-1);
        }
        if let Some((_, head)) = self.pane_position(x, y)
            && let Some(sel) = &mut self.selection
        {
            sel.head = head;
        }
    }

    /// The button is up: copy what was selected, or forget a plain click
    /// (or a selection whose session has gone).
    fn finish_selection(&mut self) {
        let Some(sel) = self.selection.as_mut().filter(|s| s.dragging) else {
            return;
        };
        sel.dragging = false;
        let sel = *sel;
        if sel.anchor == sel.head {
            self.selection = None;
            return;
        }
        let Some(s) = self.sessions.values().find(|s| s.id == sel.session) else {
            self.selection = None;
            return;
        };
        let (start, end) = sel.ordered();
        let text = s.text_between(start, end);
        if text.trim().is_empty() {
            // Nothing to copy: no highlight left as if there were.
            self.selection = None;
            return;
        }
        let chars = text.graphemes(true).count();
        self.clipboard_out
            .push(base64(text.as_bytes()).into_bytes());
        self.info(format!("Copied {}", count(chars, "character")));
    }

    /// Show the panel whose rail icon is at row `y`, if any.
    fn click_rail(&mut self, y: u16) {
        let Some(r) = self.rail_rect else {
            return;
        };
        let panel = crate::ui::rail_icons(r)
            .into_iter()
            .find(|(_, icon)| (icon.y..icon.bottom()).contains(&y));
        if let Some((panel, _)) = panel {
            self.set_panel(panel);
        }
    }

    /// The line under repo `r`'s header in the PRs/MRs panel, when it has
    /// one: what stands in for rows.
    pub fn pr_note(&self, r: usize) -> Option<String> {
        repo_note(self.prs.get(&self.repos.get(r)?.root))
    }

    /// Select the sidebar row under the mouse, and give the sidebar the
    /// keys.
    fn click_sidebar(&mut self, y: u16) {
        let Some(r) = self.sidebar_rect else {
            return;
        };
        // Between the top and bottom borders.
        let Some(line) = y
            .checked_sub(r.y.saturating_add(1))
            .filter(|&line| line < r.height.saturating_sub(2))
        else {
            return;
        };
        let (len, list) = self.shown_list();
        let index = Some(list.offset() + usize::from(line))
            .filter(|&i| i < len)
            // A note is its header's (the row above).
            .map(|i| if self.selectable(i) { i } else { i - 1 });
        if let Some(index) = index {
            // Focus first: the session that had it is told it lost it,
            // not the one the new selection shows.
            self.set_focus(Focus::Sidebar);
            self.shown_list().1.select(Some(index));
        }
    }

    /// ⇧PgUp ⇧PgDn ⇧Home ⇧End (and, in the sidebar, PgUp PgDn) scroll the
    /// shown session. True if `key` was one of them. When Claude scrolls
    /// its own view they become its keys: PgUp, PgDn, ⌃Home and ⌃End.
    fn scroll_key(&mut self, key: &KeyEvent, plain_too: bool) -> bool {
        if !is_scroll_key(key, plain_too) {
            return false;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // A page keeps a line of the last one in view.
        let page = self
            .pane_size
            .map_or(10, |(rows, _)| (rows.max(2) - 1) as isize);
        let Some(s) = self.shown_session_mut() else {
            return false;
        };
        if s.scrolls_itself() {
            let ctrl = KeyModifiers::CONTROL;
            let (code, mods) = match key.code {
                KeyCode::PageUp | KeyCode::PageDown => (key.code, KeyModifiers::NONE),
                KeyCode::Home | KeyCode::End if shift => (key.code, ctrl),
                _ => return false,
            };
            let app_cursor = s.lock().screen().application_cursor();
            if let Some(bytes) = keys::encode(&KeyEvent::new(code, mods), app_cursor) {
                s.send(bytes);
            }
            return true;
        }
        match key.code {
            KeyCode::PageUp => s.scroll(page),
            KeyCode::PageDown => s.scroll(-page),
            KeyCode::Home if shift => s.scroll(isize::MAX),
            KeyCode::End if shift => s.scroll_to_bottom(),
            _ => return false,
        }
        true
    }

    /// Poll the background worktree-creation job. A new worktree always
    /// gets a Claude session in the pane, even in window mode or while a
    /// popup is open. It takes focus only if the user is still where they
    /// were when they submitted (no popup, same focus and selection, and
    /// nothing typed into a Claude since); otherwise it starts in the
    /// background.
    pub fn poll(&mut self) -> Action {
        self.settle_sessions(Instant::now());
        let Some(rx) = &self.pending else {
            return Action::None;
        };
        let Ok(done) = rx.try_recv() else {
            return Action::None;
        };
        self.pending = None;
        self.busy = None;
        *self.creating_at.lock().unwrap() = None;
        let origin = self.create_origin.take();
        match done.result {
            Ok(path) => {
                let unmoved = origin.is_some_and(|o| {
                    matches!(self.mode, Mode::Normal)
                        && self.focus == o.focus
                        && self.selected_target().ok().flatten() == o.target
                });
                if let Some(loaded) = done.loaded {
                    self.apply_loaded(loaded);
                }
                self.draft.clear();
                let name = path_name(&path);
                if self.find_worktree(&path).is_none() {
                    let Some(r) = self.find_repo(&done.root) else {
                        // Untracked meanwhile: a Claude there would run
                        // where no row could reach it.
                        self.info(format!(
                            "Created {name}, but its repository is no longer tracked · Claude not started"
                        ));
                        return Action::None;
                    };
                    // A newer read hid it while it was being created.
                    self.repos[r] = Repo::load(done.root);
                    self.rebuild_rows();
                }
                let session = Session::New(done.prompt);
                if unmoved {
                    // Leave the pane it was submitted from (if any) the way
                    // the focus key would, before the new one takes over.
                    self.set_focus(Focus::Sidebar);
                    self.select_path(&path);
                }
                let done_msg = if unmoved {
                    format!("Created {name}")
                } else {
                    format!("Claude started in {name}")
                };
                // Claude takes the keyboard only where its pane shows.
                let prs = self.panel == Panel::Prs;
                match done.warning {
                    // Not about the session, which starting it would clear.
                    Some(warning) => self.error(format!(
                        "{done_msg}, but git (or its hook) failed: {warning}"
                    )),
                    None if unmoved && prs => {
                        self.info_press_1(format!("{done_msg} · Claude started: press 1"), "")
                    }
                    None if unmoved => self.info(done_msg),
                    None if prs => self.info_press_1(
                        format!("{done_msg} · press 1, select it and press ⏎"),
                        format!("{done_msg} · select it and press ⏎"),
                    ),
                    None => self.info(format!("{done_msg} · select it and press ⏎")),
                }
                Action::StartPane {
                    path,
                    session,
                    focus: unmoved,
                }
            }
            Err(e) => {
                self.error(format!("Couldn't create worktree: {e:#}"));
                self.draft = done.prompt;
                Action::None
            }
        }
    }

    fn is_creating(&self) -> bool {
        self.pending.is_some()
    }

    fn start_create(&mut self, repo: usize, prompt: String) {
        let root = self.repos[repo].root.clone();
        let roots: Vec<PathBuf> = self.repos.iter().map(|r| r.root.clone()).collect();
        let reload = self.reload;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.mark_create_origin();
        let name = self.repos[repo].name();
        self.busy = Some(format!("Naming and creating a worktree in {name}"));
        self.info("");
        let creating_at = self.creating_at.clone();
        std::thread::spawn(move || {
            let announce = |path: PathBuf| *creating_at.lock().unwrap() = Some(path);
            let (result, warning) = match create_worktree(&root, &prompt, announce) {
                Ok((path, warning)) => (Ok(path), warning),
                Err(e) => (Err(e), None),
            };
            // Read git here too, so the new row is there when it's shown.
            let loaded = (reload && result.is_ok()).then(|| load_all(roots));
            let _ = tx.send(CreateResult {
                root,
                warning,
                prompt,
                result,
                loaded,
            });
        });
    }

    fn mark_create_origin(&mut self) {
        self.create_origin = Some(CreateOrigin {
            target: self.selected_target().ok().flatten(),
            focus: self.focus,
        });
    }

    /// Open the new-worktree prompt in the selected repo, with the draft.
    fn open_new_worktree(&mut self) {
        if self.is_creating() {
            self.info("Still creating the previous worktree…");
        } else if let Some(repo) = self.selected_repo() {
            // A note about an earlier draft is stale once it's open.
            self.info("");
            self.mode = Mode::NewWorktree {
                repo,
                input: TextInput::new(std::mem::take(&mut self.draft)),
                error: None,
            };
        } else {
            self.info(NO_REPOS);
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let action = if self.focus == Focus::Pane && matches!(self.mode, Mode::Normal) {
            self.on_key_pane(key)
        } else {
            self.on_key_sidebar(key)
        };
        self.ensure_focus_valid();
        action
    }

    /// Keys while the pane has focus: all go to Claude except the focus
    /// key, the ⌥ commands and Ctrl-Z (which would suspend it with nothing
    /// to resume it).
    fn on_key_pane(&mut self, key: KeyEvent) -> Action {
        if self.focus_key.matches(&key) {
            self.set_focus(Focus::Sidebar);
            return Action::None;
        }
        if alt_command(&key).is_some() {
            // Run it as the sidebar would, then come back (unless it was
            // ⌥H, or what's selected then has no Claude). The ⌥ is kept:
            // ⌥J/⌥K don't do quite what J/K do.
            self.set_focus(Focus::Sidebar);
            self.return_to_pane = true;
            return self.on_key_normal(key);
        }
        if self.scroll_key(&key, false) {
            return Action::None;
        }
        // Busy with this Claude: a creation finishing now mustn't take
        // the keyboard away.
        self.create_origin = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(path) = self.selected_target().ok().flatten() else {
            return Action::None;
        };
        let Some(s) = self.sessions.get_mut(&path) else {
            return Action::None;
        };
        match &s.state {
            State::Running => {
                if ctrl && matches!(key.code, KeyCode::Char('z' | 'Z')) {
                    self.info("⌃Z is disabled inside the pane");
                    return Action::None;
                }
                let app_cursor = s.lock().screen().application_cursor();
                if let Some(bytes) = keys::encode(&key, app_cursor) {
                    s.send(bytes);
                    if counts_as_answer(&key) {
                        s.note_input(Instant::now());
                    }
                    // Typing brings the view back to the live screen.
                    s.scroll_to_bottom();
                    self.selection = None;
                }
            }
            State::Stopping => {}
            State::Exited(_) => match key.code {
                KeyCode::Enter => return self.launch(path, Session::Resume),
                KeyCode::Char('x') => {
                    self.sessions.remove(&path);
                    self.info(format!("Closed Claude in {}", path_name(&path)));
                }
                KeyCode::Esc => self.set_focus(Focus::Sidebar),
                KeyCode::Char('c') if ctrl => self.set_focus(Focus::Sidebar),
                _ => {}
            },
        }
        Action::None
    }

    /// Quit now if nothing would be lost, else ask.
    fn quit_request(&mut self) -> Action {
        if self.quit_stakes().is_none() {
            return Action::Quit;
        }
        self.confirm(Mode::ConfirmQuit);
        Action::None
    }

    /// What quitting would stop or lose.
    pub fn quit_stakes(&self) -> Stakes {
        Stakes {
            running: self
                .sessions
                .values()
                .filter(|s| !matches!(s.state, State::Exited(_)))
                .count(),
            creating: self.is_creating(),
            draft: !self.draft.is_empty(),
        }
    }

    /// Open a confirmation popup.
    fn confirm(&mut self, mode: Mode) {
        self.mode = mode;
        self.confirm_opened = Instant::now();
        self.too_soon = None;
        self.popup_changed = false;
        self.popup_explained = false;
        self.popup_opened = self.confirm_opened;
        self.popup_read = false;
        // A note from before ("Didn't remove X") is stale under it.
        self.info("");
    }

    /// What `key` does in the open confirmation popup, whose own keys are
    /// `confirm`: they count only once the guard time is over, and any
    /// other key cancels (so Enter, the reflex key, never confirms). With
    /// ⌃ or ⌥ held they cancel too: ⌥F and ⌥Y are Claude's word-forward
    /// and yank, pressed by habit while a popup opened from the pane.
    fn answer(&self, key: &KeyEvent, confirm: &str) -> Answer {
        match key.code {
            KeyCode::Char(c)
                if confirm.contains(c) && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                if self.confirm_opened.elapsed() < self.confirm_guard {
                    Answer::TooSoon(c)
                } else {
                    Answer::Confirm(c)
                }
            }
            _ => Answer::Cancel,
        }
    }

    /// Hang up the session in `path` and drop it once it has exited (an
    /// exited one goes at once). True if one was running.
    fn stop_session(&mut self, path: &Path) -> bool {
        let Some(s) = self.sessions.get_mut(path) else {
            return false;
        };
        match s.state {
            State::Running => {
                s.hangup();
                s.close_on_exit = true;
                true
            }
            State::Stopping => {
                s.close_on_exit = true;
                false
            }
            State::Exited(_) => {
                self.sessions.remove(path);
                false
            }
        }
    }

    fn on_key_sidebar(&mut self, mut key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if matches!(self.mode, Mode::Normal) {
                return self.quit_request();
            }
            // In a popup or input it backs out, as esc does: never a quit
            // (nor a way past the quit popup) by reflex.
            key = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        }
        if key.code == KeyCode::Esc && self.status.is_error {
            self.info("");
        }
        if let Mode::NewWorktree { error, .. } | Mode::AddRepo { error, .. } = &mut self.mode {
            *error = None;
        }
        if let Mode::AddRepo { matches, .. } = &mut self.mode {
            matches.clear();
        }
        let multiline = matches!(self.mode, Mode::NewWorktree { .. });
        // Only the latest key's cue shows (see `Answer::TooSoon`).
        self.too_soon = None;
        match &mut self.mode {
            Mode::Normal => return self.on_key_normal(key),
            Mode::Help => {
                if let Some(to) = self.help_scroll_key(&key) {
                    self.help_scroll = to;
                    return Action::None;
                }
                self.mode = Mode::Normal;
                // An ⌥ command closes help and still runs, as it would
                // have without it (⌥? just closes it).
                if alt_command(&key).is_some_and(|c| c.code != KeyCode::Char('?')) {
                    return self.on_key_normal(key);
                }
            }
            Mode::ConfirmQuit => match self.answer(&key, "yq") {
                Answer::Confirm(_) => return Action::Quit,
                Answer::TooSoon(c) => self.too_soon = Some(c),
                Answer::Cancel => {
                    self.mode = Mode::Normal;
                    self.info("Didn't quit");
                }
            },
            Mode::ConfirmStop { path } => {
                let path = path.clone();
                let name = path_name(&path);
                match self.answer(&key, "y") {
                    Answer::TooSoon(c) => {
                        self.too_soon = Some(c);
                        return Action::None;
                    }
                    Answer::Cancel => {
                        self.mode = Mode::Normal;
                        self.info(format!("Didn't stop Claude in {name}"));
                        return Action::None;
                    }
                    Answer::Confirm(_) => self.mode = Mode::Normal,
                }
                // It may have exited while we asked.
                let msg = match self.sessions.get(&path).map(|s| &s.state) {
                    Some(State::Running) => "Stopping Claude…",
                    Some(State::Stopping) => "Still stopping Claude…",
                    Some(State::Exited(_)) => "Claude had exited · closed",
                    None => "Claude had already stopped",
                };
                self.stop_session(&path);
                self.info(msg);
            }
            // Git is at work; its answer closes or updates the popup.
            Mode::ConfirmRemove { removing: true, .. } => {}
            Mode::ConfirmRemove { path, error, .. } => {
                let path = path.clone();
                let failed = error.is_some();
                let Some((r, w)) = self.find_worktree(&path) else {
                    self.mode = Mode::Normal;
                    let stopped = self.stop_session(&path);
                    self.info(removed_meanwhile(&path, stopped));
                    return Action::None;
                };
                // When removing loses work, or the worktree is locked, only
                // `f` is offered; otherwise `f` is a fallback after a
                // failed `y`.
                let wt = &self.repos[r].worktrees[w];
                // Unless git can't list its changes: f couldn't say
                // what it loses, so only y (which git guards) is offered.
                let force = wt.needs_force() && !wt.unreadable();
                let keys = if wt.unreadable() {
                    "y"
                } else if force || failed {
                    "yf"
                } else {
                    "y"
                };
                match self.answer(&key, keys) {
                    // `y` is the reflex key: explain rather than cancel. It
                    // removes nothing here, so it needn't wait out the guard.
                    Answer::Confirm('y') | Answer::TooSoon('y') if force => {
                        let error = Some(if wt.at_risk() {
                            let doing = if wt.prunable {
                                "Cleaning it up"
                            } else {
                                "Removing it"
                            };
                            format!("{doing} loses work: press f if you mean to.")
                        } else {
                            format!("It's locked: press f to {} anyway.", wt.remove_it())
                        });
                        self.mode = Mode::ConfirmRemove {
                            path,
                            error,
                            removing: false,
                        };
                        self.popup_explained = true;
                    }
                    Answer::TooSoon(c) => self.too_soon = Some(c),
                    // f loses what the popup lists, and nothing new.
                    Answer::Confirm('f') => {
                        let losing = wt.losing();
                        self.remove_worktree(&path, Some(losing));
                    }
                    Answer::Confirm(_) => self.remove_worktree(&path, None),
                    Answer::Cancel => {
                        let verb = self.repos[r].worktrees[w].remove_verb();
                        self.mode = Mode::Normal;
                        self.info(format!("Didn't {verb} {}", path_name(&path)));
                    }
                }
            }
            Mode::ConfirmUntrack { root } => {
                let root = root.clone();
                match self.answer(&key, "y") {
                    Answer::TooSoon(c) => self.too_soon = Some(c),
                    Answer::Cancel => {
                        self.mode = Mode::Normal;
                        self.info(format!("Still tracking {}", path_name(&root)));
                    }
                    Answer::Confirm(_) => {
                        self.mode = Mode::Normal;
                        if let Some(r) = self.find_repo(&root) {
                            let mut paths = vec![self.repos[r].root.clone()];
                            paths.extend(self.repos[r].worktrees.iter().map(|w| w.path.clone()));
                            let stopped = paths.iter().filter(|p| self.stop_session(p)).count();
                            let selected = self.pr_selection();
                            let repo = self.repos.remove(r);
                            self.rebuild_rows_keeping(selected);
                            // As after removing a worktree.
                            self.return_to_pane = false;
                            let stopped = match stopped {
                                0 => String::new(),
                                1 => " · Claude stopped".into(),
                                n => format!(" · {n} Claude sessions stopped"),
                            };
                            self.info(format!(
                                "Untracked {} (nothing deleted){stopped}",
                                repo.name()
                            ));
                            self.save();
                        }
                    }
                }
            }
            Mode::NewWorktree { input, .. } | Mode::AddRepo { input, .. } => match key.code {
                KeyCode::Esc => {
                    if let Mode::NewWorktree { input, .. } =
                        std::mem::replace(&mut self.mode, Mode::Normal)
                    {
                        self.draft = input.into_text();
                        // Blanks aren't worth keeping.
                        if self.draft.trim().is_empty() {
                            self.draft.clear();
                        } else {
                            self.info("Prompt kept as a draft for the next n");
                        }
                    }
                }
                // Only the prompt is multi-line. ⇧⏎ needs the kitty keyboard
                // protocol and ⌥⏎ needs Option-as-Alt, so a trailing `\`
                // before ⏎ also makes a newline (as in Claude Code).
                KeyCode::Enter if multiline => {
                    if key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                    {
                        input.insert("\n");
                    } else if input.after('\\') {
                        input.backspace();
                        input.insert("\n");
                    } else {
                        self.submit_input();
                    }
                }
                KeyCode::Enter => self.submit_input(),
                KeyCode::Tab if !multiline => {
                    // What's before the cursor, as a shell does.
                    let (mut completed, found) = config::complete_dir(input.split().0);
                    // Before a `/` already there, step over it rather
                    // than add another.
                    let over = input.split().1.starts_with('/') && completed.ends_with('/');
                    if over {
                        completed.pop();
                    }
                    input.replace_before(&completed);
                    if over {
                        input.right();
                    }
                    if let Mode::AddRepo { matches, .. } = &mut self.mode {
                        *matches = found;
                    }
                }
                KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                    input.delete_word(!multiline)
                }
                KeyCode::Backspace => input.backspace(),
                KeyCode::Delete => input.delete(),
                KeyCode::Left => input.left(),
                KeyCode::Right => input.right(),
                // Off the first or last line: to its start or end.
                KeyCode::Up => {
                    if !input.vertical(true) {
                        input.home();
                    }
                }
                KeyCode::Down => {
                    if !input.vertical(false) {
                        input.end();
                    }
                }
                KeyCode::Home => input.home(),
                KeyCode::End => input.end(),
                KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => input.home(),
                KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => input.end(),
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear()
                }
                KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.delete_word(!multiline)
                }
                // Unbound ⌃/⌥ combos must not type their letter. (macOS
                // Option-composed characters arrive without ALT.)
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.insert(c.encode_utf8(&mut [0; 4]))
                }
                _ => {}
            },
        }
        Action::None
    }

    /// Bracketed paste: insert into the open input (the path input is a
    /// single line), ignore everywhere else so pasted text never runs as keys.
    pub fn on_paste(&mut self, text: &str) {
        if self.focus == Focus::Pane {
            self.create_origin = None;
            if let Some(s) = self.shown_session_mut()
                && s.is_running()
            {
                s.paste(text);
                s.note_input(Instant::now());
                s.scroll_to_bottom();
                self.selection = None;
            }
            return;
        }
        // The box can't show a tab or other control characters (nor a
        // cursor on one): tabs indent with spaces, the rest go.
        let text: String = normalize_newlines(text)
            .replace('\t', "    ")
            .chars()
            .filter(|&c| c == '\n' || !c.is_control())
            .collect();
        match &mut self.mode {
            Mode::NewWorktree { input, error, .. } => {
                input.insert(&text);
                *error = None;
            }
            Mode::AddRepo {
                input,
                error,
                matches,
            } => {
                input.insert(&text.replace('\n', ""));
                *error = None;
                matches.clear();
            }
            _ => {}
        }
    }

    /// Remove the worktree at `path`, with git on a background thread so
    /// the screen stays live; the popup shows progress meanwhile and the
    /// result arrives as `AppEvent::Removed`.
    fn remove_worktree(&mut self, path: &Path, force: Option<git::Losing>) {
        let Some((r, _)) = self.find_worktree(path) else {
            return;
        };
        let root = self.repos[r].root.clone();
        let path = path.to_path_buf();
        self.mode = Mode::ConfirmRemove {
            path: path.clone(),
            error: None,
            removing: true,
        };
        let tx = self.events.clone();
        std::thread::spawn(move || {
            let result = git::remove_worktree(&root, &path, force);
            // The folder meat-proxy makes its worktrees in goes with the
            // last one (`remove_dir` leaves one that isn't empty).
            let ours = config::worktree_path(&root, "x");
            if result.is_ok()
                && let Some(parent) = path.parent()
                && ours.parent().is_some_and(|ours| same_dir(ours, parent))
            {
                let _ = std::fs::remove_dir(parent);
            }
            let _ = tx.send(AppEvent::Removed { path, result });
        });
    }

    /// Drop the row of a worktree git no longer lists, ahead of the
    /// background re-read, keeping the selection in the same repository.
    fn drop_row(&mut self, path: &Path) {
        if let Some((r, w)) = self.find_worktree(path) {
            let selected = self.selected_path().as_deref() == Some(path);
            self.repos[r].worktrees.remove(w);
            self.rebuild_rows();
            // The next worktree, or the one before it if this was the last.
            if selected && let Some(i) = self.list.selected() {
                let next = matches!(self.rows.get(i), Some(Row::Worktree(nr, _)) if *nr == r);
                if !next {
                    self.list.select(Some(i - 1));
                }
            }
        }
        self.details.remove(path);
    }

    /// Git has answered a removal. A session there is stopped once git no
    /// longer lists the worktree (removed, half-done, or gone already).
    /// On a refusal the popup (if still open) shows the reason, so the
    /// user can force it with `f`.
    fn after_remove(&mut self, path: &Path, result: anyhow::Result<()>) {
        // Any error it shows now is git's answer, not our explanation.
        self.popup_explained = false;
        let waiting = matches!(&self.mode, Mode::ConfirmRemove { path: p, .. } if p == path);
        let name = path_name(path);
        match result {
            Ok(()) => {
                if waiting {
                    self.mode = Mode::Normal;
                }
                let (done, kept) = match self.find_worktree(path) {
                    Some((r, w)) => {
                        let wt = &self.repos[r].worktrees[w];
                        (
                            if wt.prunable { "Cleaned up" } else { "Removed" },
                            if wt.branch.is_some() {
                                " · branch kept"
                            } else {
                                ""
                            },
                        )
                    }
                    None => ("Removed", " · branch kept"),
                };
                let stopped = if self.stop_session(path) {
                    " · Claude stopped"
                } else {
                    ""
                };
                self.info(format!("{done} {name}{kept}{stopped}"));
                self.drop_row(path);
                self.loaded_at = Some(Instant::now());
                self.request_reload();
                // The Claude it was opened from is gone: the keyboard
                // stays here rather than go to whichever is shown now.
                self.return_to_pane = false;
                self.ensure_focus_valid();
            }
            // Not git's refusal: it's gone from git's list, so the popup
            // closes and the next read drops its row.
            Err(e) if e.is::<git::Gone>() || e.is::<git::HalfDone>() => {
                // Its Claude goes as with a removal, here rather than as
                // an orphan on the next read (which would say the removal
                // happened outside), and so does its row.
                let stopped = self.stop_session(path);
                self.drop_row(path);
                self.request_reload();
                if waiting {
                    self.mode = Mode::Normal;
                }
                match e.downcast_ref::<git::HalfDone>() {
                    Some(h) => {
                        let h = h.0.replace(&*path.to_string_lossy(), &name);
                        let s = if stopped {
                            " and stopped its Claude"
                        } else {
                            ""
                        };
                        self.error(format!(
                            "Removed {name} from git{s}, but its folder is left: {h}"
                        ));
                    }
                    None => self.info(removed_meanwhile(path, stopped)),
                }
                self.return_to_pane = false;
                self.ensure_focus_valid();
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let unkept = e.downcast_ref::<git::Unkept>().map(|u| u.0.clone());
                // Whether the popup already warned of a HEAD on no branch.
                let warned = self
                    .find_worktree(path)
                    .is_some_and(|(r, w)| self.repos[r].worktrees[w].unkept);
                if let Some(head) = &unkept
                    && let Some((r, w)) = self.find_worktree(path)
                {
                    // Committed since the last read: the popup says so now.
                    let wt = &mut self.repos[r].worktrees[w];
                    wt.unkept = true;
                    wt.head = head.clone();
                }
                // Whatever git refused for (changes, commits, a lock) may
                // be newer than the last read: read it again, so the
                // popup's warnings, its f and the details catch up.
                self.details.remove(path);
                self.request_reload();
                let error = if unkept.is_some() && warned {
                    "Its HEAD on no branch moved since this opened.".into()
                } else if unkept.is_some() {
                    "It has new commits on no branch.".into()
                } else if e.downcast_ref::<git::NewChanges>().is_some()
                    || msg.contains("contains modified or untracked files")
                {
                    "It has new uncommitted changes.".into()
                } else {
                    msg.replace(&*path.to_string_lossy(), &name)
                };
                if waiting {
                    self.mode = Mode::ConfirmRemove {
                        path: path.to_path_buf(),
                        error: Some(error),
                        removing: false,
                    };
                } else {
                    self.error(format!("Couldn't remove {name}: {error}"));
                }
            }
        }
    }

    fn submit_input(&mut self) {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::NewWorktree { repo, input, .. } => {
                let prompt = input.text().trim().to_string();
                if prompt.is_empty() {
                    self.mode = Mode::NewWorktree {
                        repo,
                        input,
                        error: Some("Type what Claude should work on".into()),
                    };
                } else {
                    // Back to the pane first if it came from there, so that
                    // is where the user was.
                    self.ensure_focus_valid();
                    self.start_create(repo, prompt);
                }
            }
            Mode::AddRepo { input, .. } => {
                // Keep the dialog open on error so the path can be fixed.
                if let Err(e) = self.add_repo(input.text().trim()) {
                    self.mode = Mode::AddRepo {
                        input,
                        error: Some(e),
                        matches: vec![],
                    };
                }
            }
            other => self.mode = other,
        }
    }

    fn add_repo(&mut self, input: &str) -> Result<(), String> {
        let root = repo_root(&expand_tilde(input))?;
        if let Some(repo) = self.repos.iter().find(|r| r.root == root) {
            self.info(format!("{} is already tracked", repo.name()));
        } else {
            let repo = Repo::load(root.clone());
            self.info(format!("Added {}", repo.name()));
            self.repos.push(repo);
            self.rebuild_rows();
            self.save();
            // So its header doesn't stay "reading…" on the panel it shows on.
            if self.panel == Panel::Prs {
                self.request_pr_read();
            }
        }
        self.select_path_as(&root, true);
        self.select_pr_repo(&root);
        Ok(())
    }

    /// Select `root`'s header in the PRs/MRs panel.
    fn select_pr_repo(&mut self, root: &Path) {
        if let Some(i) = self.find_repo(root) {
            self.pr_list
                .select(self.pr_rows.iter().position(|r| *r == PrRow::Repo(i)));
            self.reveal_pr_header();
        }
    }

    fn save(&mut self) {
        let roots: Vec<PathBuf> = self.repos.iter().map(|r| r.root.clone()).collect();
        if let Err(e) = config::save_repos(&roots) {
            self.error(format!("Couldn't save the repository list: {e}"));
        }
    }

    fn on_key_normal(&mut self, key: KeyEvent) -> Action {
        // Any key dismisses a stale error.
        if self.status.is_error {
            self.info("");
        }
        let prs = self.panel == Panel::Prs;
        if self.focus_key.matches(&key) {
            if prs {
                // The PRs/MRs panel has no pane to focus.
                self.info_press_1(format!("{} {WORKTREES_KEY}", self.focus_key.label()), "");
            } else if self.shown_session().is_some() {
                self.set_focus(Focus::Pane);
            } else if self.repos.is_empty() {
                self.info(NO_REPOS);
            } else if let Err(why) = self.selected_target() {
                self.error(why);
            } else {
                self.instruct(if self.open_in_window {
                    "No Claude session here · ⏎ opens one in a Ghostty window"
                } else {
                    "No Claude session here · ⏎ starts one"
                });
            }
            return Action::None;
        }
        // The scrolling keys belong to the Claude session; the PRs/MRs
        // panel hides it, and they scroll its details instead.
        if self.scroll_key(&key, true) {
            return Action::None;
        }
        if prs && is_scroll_key(&key, true) {
            let view = self.pr_details_view;
            match key.code {
                KeyCode::PageUp => self.scroll_pr_details(-i32::from(view.page_up)),
                KeyCode::PageDown => self.scroll_pr_details(i32::from(view.page_down)),
                KeyCode::Home => self.scroll_pr_details(i32::MIN / 2),
                _ => self.scroll_pr_details(i32::MAX / 2),
            }
            return Action::None;
        }
        let alt = alt_command(&key);
        // ⌥J and ⌥K skip repository rows to reach worktrees, which only
        // the Worktrees panel has.
        let by_worktree = alt.is_some() && !prs;
        let key = alt.unwrap_or(key);
        // Only keys that mean something for the PR/MR list act there. The
        // ones that act on worktrees say where they do.
        if prs {
            match key.code {
                KeyCode::Char(c @ ('w' | 'n' | 'x' | 'd' | 'o')) => {
                    self.info_press_1(format!("{c} {WORKTREES_KEY}"), "");
                    return Action::None;
                }
                KeyCode::Char('h') => return Action::None,
                _ => {}
            }
        }
        // As on the Worktrees panel, ⏎ l → all open the selection.
        if prs
            && matches!(
                key.code,
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l')
            )
        {
            self.open_selected_pr();
            return Action::None;
        }
        match key.code {
            // No ⌥ form from the pane: ⌥P is Claude's, and the PRs/MRs
            // panel has no pane to be in.
            KeyCode::Char('1') => self.set_panel(Panel::Worktrees),
            KeyCode::Char('2') => self.set_panel(Panel::Prs),
            KeyCode::Char('q') => return self.quit_request(),
            // ⌥J ⌥K go from worktree to worktree: a repository row would
            // leave the pane showing the same session, as if nothing moved.
            KeyCode::Char('j') if by_worktree => self.move_to_worktree(1),
            KeyCode::Char('k') if by_worktree => self.move_to_worktree(-1),
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('J') | KeyCode::Tab => self.jump_repo(true),
            KeyCode::Char('K') | KeyCode::BackTab => self.jump_repo(false),
            KeyCode::Char('g') | KeyCode::Home => self.select_end(false),
            KeyCode::Char('G') | KeyCode::End => self.select_end(true),
            KeyCode::Char('?') => {
                self.help_scroll = 0;
                self.mode = Mode::Help;
            }
            KeyCode::Char('r') => {
                if prs && self.repos.is_empty() {
                    self.info(NO_REPOS);
                } else if self.reload {
                    // On the PRs/MRs panel the PR/MR read is the slow part
                    // and the one shown: it alone is announced.
                    self.info(if prs { READING_PRS } else { "Refreshing…" });
                    self.request_reload();
                    if prs {
                        self.pr_announced = true;
                        self.request_pr_read();
                    }
                }
            }
            KeyCode::Char('a') => {
                self.mode = Mode::AddRepo {
                    input: TextInput::default(),
                    error: None,
                    matches: vec![],
                }
            }
            KeyCode::Char('w') => {
                self.open_in_window = !self.open_in_window;
                self.info(if self.open_in_window {
                    "⏎ now opens Claude in a new Ghostty window"
                } else {
                    "⏎ now opens Claude in the pane"
                });
            }
            KeyCode::Char('n') => self.open_new_worktree(),
            // From the pane, ⌥H stays here.
            KeyCode::Char('h') => self.return_to_pane = false,
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('o') | KeyCode::Char('l') => {
                let path = match self.selected_target() {
                    Ok(Some(path)) => path,
                    Ok(None) => {
                        if self.repos.is_empty() {
                            self.info(NO_REPOS);
                        }
                        return Action::None;
                    }
                    Err(e) => {
                        self.error(e);
                        return Action::None;
                    }
                };
                if key.code == KeyCode::Char('o') {
                    return Action::OpenWindow(path, Session::Resume);
                }
                return self.launch(path, Session::Resume);
            }
            KeyCode::Char('x') => {
                let Ok(Some(path)) = self.selected_target() else {
                    if self.repos.is_empty() {
                        self.info(NO_REPOS);
                    } else {
                        self.instruct("No Claude session here");
                    }
                    return Action::None;
                };
                match self.sessions.get(&path).map(|s| &s.state) {
                    Some(State::Running) => self.confirm(Mode::ConfirmStop { path }),
                    Some(State::Stopping) => self.info("Still stopping Claude…"),
                    Some(State::Exited(_)) => {
                        self.sessions.remove(&path);
                        self.info(format!("Closed Claude in {}", path_name(&path)));
                    }
                    None => self.instruct("No Claude session here"),
                }
            }
            KeyCode::Char('d') => match self.selected_row() {
                Some(Row::Worktree(r, w)) if self.repos[r].worktrees[w].is_main => {
                    self.instruct("Can't remove the main worktree · untrack its repository instead")
                }
                Some(Row::Worktree(r, w)) => {
                    self.confirm(Mode::ConfirmRemove {
                        path: self.repos[r].worktrees[w].path.clone(),
                        error: None,
                        removing: false,
                    });
                    // What it would lose may have changed since the last
                    // read (its Claude committing, say): read git again
                    // while the popup guards its keys.
                    self.request_reload();
                }
                Some(Row::Repo(r)) => self.confirm(Mode::ConfirmUntrack {
                    root: self.repos[r].root.clone(),
                }),
                None => {}
            },
            _ => {}
        }
        Action::None
    }
}

/// The scrolling keys, the one set `scroll_key` acts on: ⇧PgUp ⇧PgDn ⇧Home
/// ⇧End, and PgUp PgDn too when `plain_too`.
fn is_scroll_key(key: &KeyEvent, plain_too: bool) -> bool {
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::PageUp | KeyCode::PageDown => shift || plain_too,
        KeyCode::Home | KeyCode::End => shift,
        _ => false,
    }
}

/// Session `id` can be seen: it's the `shown` one and the window has focus.
fn is_visible(window_focused: bool, shown: Option<SessionId>, id: SessionId) -> bool {
    window_focused && shown == Some(id)
}

/// How the PRs/MRs details, as drawn, scroll: a page down and up (they
/// differ where a scroll note covers a heading), and how far at most.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetailsView {
    pub page_down: u16,
    pub page_up: u16,
    pub max: u16,
}

/// What quitting would stop or lose (see `App::quit_stakes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stakes {
    /// Claude sessions running.
    pub running: usize,
    /// A worktree is being created.
    pub creating: bool,
    /// A prompt is kept as a draft, which lives in memory only.
    pub draft: bool,
}

impl Stakes {
    /// Nothing would be lost.
    pub fn is_none(self) -> bool {
        self.running == 0 && !self.creating && !self.draft
    }
}

/// `n` and `noun`, plural when `n` isn't 1: "1 file", "3 files",
/// "2 repositories" (a `y` after a consonant), "2 days".
pub fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        return format!("1 {noun}");
    }
    match noun.strip_suffix('y') {
        Some(stem) if !stem.ends_with(['a', 'e', 'i', 'o', 'u']) => format!("{n} {stem}ies"),
        _ => format!("{n} {noun}s"),
    }
}

/// The last component of `path`, for status messages.
pub fn path_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Turn `\r\n` and lone `\r` (as sent by terminals) into `\n`.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// `git::repo_root` with a plain-language error for paths that aren't
/// repos. It doesn't repeat the path, which the add-repository input shows
/// right above it.
fn repo_root(path: &Path) -> Result<PathBuf, String> {
    // Asked without a trailing slash, so a file reads as one.
    let bare = Path::new(path.to_str().map_or(path.as_os_str(), |p| {
        std::ffi::OsStr::new(p.trim_end_matches('/'))
    }));
    match std::fs::metadata(path) {
        Ok(m) if !m.is_dir() => return Err("Not a folder".into()),
        Ok(_) => {}
        Err(_) if bare.is_file() => return Err("Not a folder".into()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err("Can't read it: permission denied".into());
        }
        Err(_) => return Err("No such folder".into()),
    }
    // A folder we may not enter: git can't tell if it's a repository.
    if std::fs::read_dir(path).is_err() {
        return Err("Can't read it: permission denied".into());
    }
    git::repo_root(path).map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("not a git repository") || msg.contains("cannot change to") {
            "Not a git repository".into()
        } else {
            msg
        }
    })
}

/// Runs on a background thread: name the task, then `git worktree add`.
fn create_worktree(
    root: &Path,
    prompt: &str,
    announce: impl FnOnce(PathBuf),
) -> anyhow::Result<(PathBuf, Option<String>)> {
    let base = naming::generate(prompt, root);
    create_named(
        root,
        prompt,
        &base,
        |name| config::worktree_path(root, name),
        announce,
    )
}

/// Add a worktree named `base` (or `base-2`, … if taken) at `path_for(name)`.
/// Returns its canonical path, as git lists it: sessions are keyed by the
/// path rows show, and `MEAT_PROXY_WORKTREE_DIR` may be relative or go
/// through a symlink. That path is `announce`d before git starts on it.
/// Also returns what went wrong if git made the worktree but still
/// failed, as when a post-checkout hook fails.
fn create_named(
    root: &Path,
    prompt: &str,
    base: &str,
    path_for: impl Fn(&str) -> PathBuf,
    announce: impl FnOnce(PathBuf),
) -> anyhow::Result<(PathBuf, Option<String>)> {
    let mut name = base.to_string();
    let mut n = 2;
    while git::branch_exists(root, &name) || path_for(&name).exists() {
        name = format!("{base}-{n}");
        n += 1;
    }
    let path = path_for(&name);
    if let Some(parent) = path.parent() {
        use anyhow::Context;
        std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::canonicalize(parent))
            .map(|parent| announce(parent.join(&name)))
            .with_context(|| format!("couldn't make {}", tilde(parent)))?;
    }
    // Neither existed before: if both do now, git made the worktree.
    let warning = match git::add_worktree(root, &name, &path) {
        Ok(()) => None,
        Err(e) if path.exists() && git::branch_exists(root, &name) => Some(format!("{e:#}")),
        Err(e) => {
            // No worktree, but `-b` may have made the branch: it's ours
            // (it didn't exist before), so a retry can have the name.
            if !path.exists() && git::branch_exists(root, &name) {
                let _ = git::delete_branch(root, &name);
            }
            return Err(e);
        }
    };
    git::set_branch_description(root, &name, prompt)?;
    Ok((std::fs::canonicalize(&path)?, warning))
}

/// Standard base64 with padding, for OSC 52.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What to say of a worktree moved outside: by name, or by where it
/// went if its folder kept its name.
fn moved_note(from: &Path, to: &Path) -> String {
    let (old, new) = (path_name(from), path_name(to));
    // Its parent folder tells it apart; the full path would be cut.
    let to = if old == new {
        let parent = to.parent().map(path_name).unwrap_or_default();
        format!("…/{parent}/{new}")
    } else {
        new
    };
    format!("{old} was moved to {to} outside meat-proxy")
}

/// What to say of a worktree git stopped listing behind our back.
fn removed_meanwhile(path: &Path, stopped: bool) -> String {
    let name = path_name(path);
    let stopped = if stopped { " · Claude stopped" } else { "" };
    if path.exists() {
        format!("{name} was removed from git meanwhile; its folder is still there{stopped}")
    } else {
        format!("{name} was removed meanwhile{stopped}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn app() -> App {
        App::with_repos(vec![Repo {
            root: PathBuf::from("/nonexistent/repo"),
            worktrees: vec![],
            error: None,
        }])
    }

    fn input(app: &App) -> &str {
        match &app.mode {
            Mode::NewWorktree { input, .. } | Mode::AddRepo { input, .. } => input.text(),
            _ => panic!("no input open"),
        }
    }

    #[test]
    fn normalizes_pasted_newlines() {
        assert_eq!(normalize_newlines("a\r\nb\rc\nd"), "a\nb\nc\nd");
    }

    #[test]
    fn paste_goes_into_input_only() {
        let mut app = app();
        app.on_paste("d\ny");
        assert!(matches!(app.mode, Mode::Normal));

        app.on_key(key(KeyCode::Char('n')));
        app.on_paste("line one\r\nline two");
        assert_eq!(input(&app), "line one\nline two");

        app.mode = Mode::AddRepo {
            input: TextInput::default(),
            error: None,
            matches: vec![],
        };
        app.on_paste("~/code\n");
        assert_eq!(input(&app), "~/code");
    }

    #[test]
    fn cancelled_prompt_is_kept_as_draft() {
        let mut app = app();
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(input(&app), "", "empty Enter keeps the box open");
        assert!(matches!(app.mode, Mode::NewWorktree { error: Some(_), .. }));

        app.on_key(key(KeyCode::Char('h')));
        app.on_key(key(KeyCode::Char('i')));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));

        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(input(&app), "hi");
        assert!(matches!(app.mode, Mode::NewWorktree { error: None, .. }));
    }

    #[test]
    fn tab_completes_the_repository_path() {
        let tmp = TempDir::new("tab");
        for d in ["web", "work-a", "work-b"] {
            std::fs::create_dir(tmp.path().join(d)).unwrap();
        }
        let at = |rest: &str| format!("{}/{rest}", tmp.path().display());
        let mut app = app();
        app.on_key(key(KeyCode::Char('a')));
        app.on_paste(&at("we"));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(input(&app), at("web/"));

        app.on_key(ctrl('u'));
        app.on_paste(&at("wo"));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(input(&app), at("work-"), "as far as they agree");
        app.on_key(key(KeyCode::Tab));
        assert_eq!(input(&app), at("work-"));
        let shown = screen(&mut app);
        assert!(shown.contains("work-a  work-b"), "the choices: {shown}");
        app.on_key(key(KeyCode::Char('b')));
        assert!(
            !screen(&mut app).contains("work-a  work-b"),
            "gone on typing"
        );

        // Before the cursor, keeping what's after it, without a second /.
        app.on_key(ctrl('u'));
        app.on_paste(&at("we/tail"));
        for _ in 0..5 {
            app.on_key(key(KeyCode::Left));
        }
        app.on_key(key(KeyCode::Tab));
        assert_eq!(input(&app), at("web/tail"));
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(
            input(&app),
            at("web/xtail"),
            "the cursor stepped over the /"
        );

        // Pasted tabs and control characters don't hide in the box.
        app.on_key(ctrl('u'));
        app.on_paste("~/a\tb\x07c");
        assert_eq!(input(&app), "~/a    bc");

        // The prompt takes no Tab.
        app.mode = Mode::Normal;
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(input(&app), "");
    }

    #[test]
    fn prompt_is_edited_at_the_cursor() {
        let mut app = app();
        app.on_key(key(KeyCode::Char('n')));
        app.on_paste("fix bug\nthen ship");
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Home));
        for _ in 0..4 {
            app.on_key(key(KeyCode::Right));
        }
        burst_keys(&mut app, "the ");
        app.on_key(key(KeyCode::End));
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(input(&app), "fix the bugs\nthen shi");
        let shown = screen(&mut app);
        assert!(shown.contains("fix the bugs"), "{shown}");

        // Cancelled and reopened: the draft is kept, the cursor at its end.
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Char('p')));
        assert_eq!(input(&app), "fix the bugs\nthen ship");
    }

    fn burst_keys(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn newlines_only_in_prompt() {
        let mut app = app();
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Char('a')));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        app.on_key(key(KeyCode::Char('b')));
        app.on_key(key(KeyCode::Char('\\')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(input(&app), "a\n\nb\n");

        app.mode = Mode::AddRepo {
            input: TextInput::new("/nonexistent/x"),
            error: None,
            matches: vec![],
        };
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(input(&app), "/nonexistent/x", "path input stays one line");
        assert!(matches!(
            &app.mode,
            Mode::AddRepo { error: Some(e), .. } if e == "No such folder"
        ));
    }

    #[test]
    fn add_repository_says_what_is_wrong_with_the_path() {
        let tmp = TempDir::new("addpath");
        let file = tmp.path().join("f");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(repo_root(&file), Err("Not a folder".into()));
        let slashed = PathBuf::from(format!("{}/", file.display()));
        assert_eq!(repo_root(&slashed), Err("Not a folder".into()));
        let shut = tmp.path().join("shut");
        std::fs::create_dir(&shut).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = repo_root(&shut);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result, Err("Can't read it: permission denied".into()));
    }

    #[test]
    fn modifier_combos_do_not_type() {
        let mut app = app();
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Char('é')));
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        app.on_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT));
        assert_eq!(input(&app), "éX");
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(input(&app), "");
    }

    #[test]
    fn y_on_dirty_worktree_explains() {
        let mut app = app();
        app.repos[0].worktrees.push(git::Worktree {
            path: PathBuf::from("/nonexistent/repo.worktrees/x"),
            branch: Some("x".into()),
            head: String::new(),
            is_main: false,
            locked: false,
            prunable: false,
            changed: Some(2),
            changes: vec![],
            unkept: false,
        });
        app.mode = Mode::ConfirmRemove {
            path: PathBuf::from("/nonexistent/repo.worktrees/x"),
            error: None,
            removing: false,
        };
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(
            app.mode,
            Mode::ConfirmRemove { error: Some(_), .. }
        ));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "Didn't remove x");
    }

    // --- Claude pane ---

    use crate::pane::ExitInfo;

    const ROOT: &str = "/nonexistent/repo";

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn worktree(path: &str, is_main: bool) -> git::Worktree {
        git::Worktree {
            path: PathBuf::from(path),
            branch: Some(path.rsplit('/').next().unwrap().into()),
            head: String::new(),
            is_main,
            locked: false,
            prunable: false,
            changed: Some(0),
            changes: vec![],
            unkept: false,
        }
    }

    /// Rows: 0 repo, 1 main (path == root), 2 `a`, 3 `b`.
    fn pane_app() -> App {
        let mut app = App::with_repos(vec![Repo {
            root: PathBuf::from(ROOT),
            worktrees: vec![
                worktree(ROOT, true),
                worktree("/nonexistent/repo.worktrees/a", false),
                worktree("/nonexistent/repo.worktrees/b", false),
            ],
            error: None,
        }]);
        app.open_in_window = false;
        app
    }

    fn wt_a() -> PathBuf {
        PathBuf::from("/nonexistent/repo.worktrees/a")
    }

    fn add_fake(app: &mut App, path: &Path) -> (SessionId, Receiver<Vec<u8>>) {
        let id = app.next_session_id;
        app.next_session_id += 1;
        let (s, rx) = PaneSession::fake(id, path.to_path_buf());
        app.sessions.insert(path.to_path_buf(), s);
        (id, rx)
    }

    /// App with a running fake session in `a`, selected and focused.
    fn focused_app() -> (App, SessionId, Receiver<Vec<u8>>) {
        let mut app = pane_app();
        let (id, rx) = add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        app.set_focus(Focus::Pane);
        assert_eq!(app.focus, Focus::Pane);
        (app, id, rx)
    }

    fn sent(rx: &Receiver<Vec<u8>>) -> Vec<u8> {
        rx.try_iter().flatten().collect()
    }

    fn exit(code: u32, signal: Option<&str>) -> ExitInfo {
        ExitInfo {
            code,
            signal: signal.map(String::from),
            success: code == 0 && signal.is_none(),
        }
    }

    #[test]
    fn pane_ctrl_c_forwarded_not_quit() {
        let (mut app, _, rx) = focused_app();
        assert!(matches!(app.on_key(ctrl('c')), Action::None));
        assert_eq!(sent(&rx), [0x03]);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.focus, Focus::Pane);
    }

    #[test]
    fn pane_letters_forwarded_not_navigation() {
        let (mut app, _, rx) = focused_app();
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(sent(&rx), b"jq");
        assert_eq!(app.list.selected(), Some(2));
    }

    #[test]
    fn focus_key_toggles_both_encodings() {
        let (mut app, _, _rx) = focused_app();
        for k in [ctrl('\\'), ctrl('4')] {
            app.on_key(k);
            assert_eq!(app.focus, Focus::Sidebar);
            app.on_key(k);
            assert_eq!(app.focus, Focus::Pane);
        }
        app.on_key(ctrl('\\'));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.list.selected(), Some(3), "sidebar navigates");
        assert!(app.shown_session().is_none());
        assert!(app.sessions.contains_key(&wt_a()), "session kept");
        app.on_key(key(KeyCode::Char('k')));
        assert!(app.shown_session().is_some());
    }

    #[test]
    fn focus_key_without_session_is_noop_with_hint() {
        let mut app = pane_app();
        app.list.select(Some(2));
        app.on_key(ctrl('\\'));
        assert_eq!(app.focus, Focus::Sidebar);
        assert!(app.status.text.contains("No Claude session here"));
    }

    #[test]
    fn focus_reports_sent_when_enabled() {
        let (mut app, _, rx) = focused_app();
        app.on_key(ctrl('\\'));
        app.on_key(ctrl('\\'));
        assert!(sent(&rx).is_empty(), "no reports unless asked");
        app.shown_session().unwrap().lock().process(b"\x1b[?1004h");
        app.on_key(ctrl('\\'));
        assert_eq!(sent(&rx), b"\x1b[O");
        app.on_key(ctrl('\\'));
        assert_eq!(sent(&rx), b"\x1b[I");
    }

    #[test]
    fn ctrl_z_swallowed() {
        let (mut app, _, rx) = focused_app();
        app.on_key(ctrl('z'));
        assert!(sent(&rx).is_empty());
        assert!(app.status.text.contains("⌃Z"));
    }

    #[test]
    fn enter_on_running_session_focuses_no_spawn() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        assert!(matches!(app.on_key(key(KeyCode::Enter)), Action::None));
        assert_eq!(app.focus, Focus::Pane);
    }

    #[test]
    fn enter_on_exited_session_restarts() {
        let (mut app, id, _rx) = focused_app();
        app.on_pty(PtyEvent::Exited(id, exit(1, None)));
        assert_eq!(
            app.focus,
            Focus::Pane,
            "failed exit keeps the banner focused"
        );
        assert!(matches!(
            app.on_key(key(KeyCode::Enter)),
            Action::StartPane {
                session: Session::Resume,
                focus: true,
                ..
            }
        ));
        // Also from the sidebar, even in window mode.
        app.on_key(ctrl('\\'));
        app.open_in_window = true;
        assert!(matches!(
            app.on_key(key(KeyCode::Enter)),
            Action::StartPane { .. }
        ));
    }

    #[test]
    fn repo_row_and_main_worktree_share_session() {
        let mut app = pane_app();
        add_fake(&mut app, Path::new(ROOT));
        app.list.select(Some(0));
        let on_repo = app.shown_session().map(|s| s.id);
        app.list.select(Some(1));
        assert_eq!(app.shown_session().map(|s| s.id), on_repo);
        assert!(on_repo.is_some());
    }

    #[test]
    fn quit_without_sessions_is_immediate() {
        let mut app = pane_app();
        assert!(matches!(app.on_key(ctrl('c')), Action::Quit));
        assert!(matches!(app.on_key(key(KeyCode::Char('q'))), Action::Quit));
    }

    #[test]
    fn quit_with_running_asks() {
        for confirm in [key(KeyCode::Char('y')), key(KeyCode::Char('q'))] {
            let mut app = pane_app();
            add_fake(&mut app, &wt_a());
            assert!(matches!(app.on_key(key(KeyCode::Char('q'))), Action::None));
            assert!(matches!(app.mode, Mode::ConfirmQuit));
            assert_eq!(app.quit_stakes().running, 1);
            assert!(matches!(app.on_key(confirm), Action::Quit));
        }
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.on_key(ctrl('c'));
        assert!(matches!(app.on_key(key(KeyCode::Char('n'))), Action::None));
        assert!(matches!(app.mode, Mode::Normal));
        // ⌃C, the reflex key to interrupt Claude, cancels it.
        app.on_key(ctrl('c'));
        assert!(matches!(app.mode, Mode::ConfirmQuit));
        assert!(matches!(app.on_key(ctrl('c')), Action::None));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn ctrl_c_backs_out_of_the_prompt_keeping_a_draft() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Char('h')));
        app.on_key(key(KeyCode::Char('i')));
        // ⌃C backs out of the prompt, as esc does, even with nothing
        // running (where a quit wouldn't ask).
        app.sessions.clear();
        assert!(matches!(app.on_key(ctrl('c')), Action::None));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.draft, "hi");
        assert_eq!(app.status.text, "Prompt kept as a draft for the next n");
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(input(&app), "hi");
        // Emptied and cancelled: nothing is kept, nor said to be.
        assert_eq!(app.status.text, "");
        app.on_key(ctrl('u'));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.status.text, "");
        assert_eq!(app.draft, "");
    }

    #[test]
    fn quitting_asks_before_losing_a_draft() {
        let mut app = app();
        app.on_key(key(KeyCode::Char('n')));
        app.on_key(key(KeyCode::Char('x')));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.draft, "x");
        assert!(matches!(app.on_key(key(KeyCode::Char('q'))), Action::None));
        assert!(matches!(app.mode, Mode::ConfirmQuit));
        assert!(app.quit_stakes().draft);
        assert!(!app.quit_stakes().is_none());
        // Without one, it quits at once.
        app.on_key(key(KeyCode::Esc));
        app.draft.clear();
        assert!(matches!(app.on_key(key(KeyCode::Char('q'))), Action::Quit));
    }

    #[test]
    fn enter_on_an_empty_prs_panel_says_to_add_a_repository() {
        let mut app = App::with_repos(vec![]);
        app.set_panel(Panel::Prs);
        for code in [KeyCode::Enter, KeyCode::Char('l'), KeyCode::Right] {
            app.info("");
            app.on_key(key(code));
            assert_eq!(app.status.text, NO_REPOS, "{code:?}");
        }
    }

    #[test]
    fn paste_to_pane_bracketed_and_safe() {
        let (mut app, _, rx) = focused_app();
        app.shown_session().unwrap().lock().process(b"\x1b[?2004h");
        app.on_paste("a\x1b[201~");
        assert_eq!(sent(&rx), b"\x1b[200~a[201~\x1b[201~");
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn exit_clean_returns_focus() {
        let (mut app, id, _rx) = focused_app();
        app.on_pty(PtyEvent::Exited(id, exit(0, None)));
        assert_eq!(app.focus, Focus::Sidebar);
        assert!(!app.status.is_error);
        assert!(app.status.text.contains("exited"));

        let (mut app, id, _rx) = focused_app();
        app.on_pty(PtyEvent::Exited(id, exit(1, None)));
        assert_eq!(app.focus, Focus::Pane);
        assert!(app.status.is_error);

        let (mut app, id, _rx) = focused_app();
        app.on_pty(PtyEvent::Exited(id, exit(1, Some("Hangup"))));
        assert!(app.status.text.contains("stopped (Hangup)"));
    }

    #[test]
    fn exited_pane_keys() {
        let (mut app, id, rx) = focused_app();
        app.on_pty(PtyEvent::Exited(id, exit(1, None)));
        app.on_key(key(KeyCode::Char('j')));
        assert!(sent(&rx).is_empty(), "nothing sent to an exited session");
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.focus, Focus::Sidebar);
        app.on_key(ctrl('\\'));
        assert_eq!(app.focus, Focus::Pane, "an exited session can be focused");
        app.on_key(key(KeyCode::Char('x')));
        assert!(app.sessions.is_empty());
        assert_eq!(app.focus, Focus::Sidebar);
    }

    #[test]
    fn stop_confirm_then_remove_on_exit() {
        let mut app = pane_app();
        let (id, _rx) = add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('x')));
        assert!(matches!(app.mode, Mode::ConfirmStop { .. }));
        app.on_key(key(KeyCode::Char('y')));
        let s = &app.sessions[&wt_a()];
        assert_eq!(s.state, State::Stopping);
        assert!(s.close_on_exit);
        app.on_pty(PtyEvent::Exited(id, exit(1, Some("Hangup"))));
        assert!(app.sessions.is_empty());
        assert!(app.shown_session().is_none());
    }

    #[test]
    fn removing_from_the_pane_leaves_the_keyboard_in_the_sidebar() {
        let (mut app, _, _rx_a) = focused_app();
        let (_, rx_b) = add_fake(&mut app, Path::new("/nonexistent/repo.worktrees/b"));
        app.on_key(alt('d'));
        app.on_key(key(KeyCode::Char('y')));
        app.after_remove(&wt_a(), Ok(()));
        assert!(app.shown_session().is_some(), "b is shown now");
        assert_eq!(app.focus, Focus::Sidebar, "but wasn't chosen");
        app.on_key(key(KeyCode::Char('k')));
        assert!(rx_b.try_recv().is_err(), "nothing typed into b");

        // Untracking, likewise.
        let (mut app, _, _rx) = focused_app();
        app.list.select(Some(0));
        add_fake(&mut app, Path::new(ROOT));
        app.set_focus(Focus::Pane);
        app.on_key(alt('d'));
        app.on_key(key(KeyCode::Char('y')));
        assert!(app.repos.is_empty());
        assert_eq!(app.focus, Focus::Sidebar);
    }

    #[test]
    fn focus_key_on_a_missing_folder_says_so() {
        let mut app = pane_app();
        app.repos[0].worktrees[1].prunable = true;
        app.list.select(Some(2));
        app.on_key(ctrl('\\'));
        assert_eq!(
            app.status.text,
            "Its folder is missing · press d to clean it up"
        );
    }

    #[test]
    fn stop_popup_closes_when_claude_exits_by_itself() {
        let mut app = pane_app();
        let (id, _rx) = add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('x')));
        assert!(matches!(app.mode, Mode::ConfirmStop { .. }));
        app.on_pty(PtyEvent::Exited(id, exit(0, None)));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "Claude in a exited");
    }

    #[test]
    fn option_keys_never_confirm() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        app.set_focus(Focus::Pane);
        // ⌥X then Claude's yank, ⌥Y.
        app.on_key(alt('x'));
        assert!(matches!(app.mode, Mode::ConfirmStop { .. }));
        app.on_key(alt('y'));
        assert!(matches!(app.mode, Mode::Normal), "cancelled");
        assert_eq!(app.sessions[&wt_a()].state, State::Running);
        // A plain y still confirms.
        app.on_key(alt('x'));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.sessions[&wt_a()].state, State::Stopping);
    }

    #[test]
    fn remove_failure_keeps_session() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.mode = Mode::ConfirmRemove {
            path: wt_a(),
            error: None,
            removing: true,
        };
        app.after_remove(&wt_a(), Err(anyhow::anyhow!("locked")));
        assert_eq!(app.sessions[&wt_a()].state, State::Running);
        assert!(matches!(
            app.mode,
            Mode::ConfirmRemove { error: Some(_), .. }
        ));
        app.after_remove(&wt_a(), Ok(()));
        let s = &app.sessions[&wt_a()];
        assert_eq!(s.state, State::Stopping);
        assert!(s.close_on_exit);
        assert!(app.status.text.contains("Claude stopped"));
    }

    #[test]
    fn removal_message_outlasts_its_session_stopping() {
        let mut app = pane_app();
        let (id, _rx) = add_fake(&mut app, &wt_a());
        app.after_remove(&wt_a(), Ok(()));
        app.on_pty(PtyEvent::Exited(id, exit(1, Some("Hangup"))));
        assert!(app.sessions.is_empty());
        assert_eq!(app.status.text, "Removed a · branch kept · Claude stopped");
    }

    #[test]
    fn half_done_and_gone_messages_outlast_their_session_stopping() {
        for (result, text) in [
            (
                git::HalfDone("failed".into()).into(),
                "Removed a from git and stopped its Claude, but its folder is left: failed",
            ),
            (git::Gone.into(), "a was removed meanwhile · Claude stopped"),
        ] {
            let mut app = pane_app();
            let (id, _rx) = add_fake(&mut app, &wt_a());
            app.after_remove(&wt_a(), Err(result));
            app.on_pty(PtyEvent::Exited(id, exit(1, Some("Hangup"))));
            assert_eq!(app.status.text, text);
        }
    }

    #[test]
    fn a_worktree_moved_outside_stops_its_claude_and_says_moved() {
        let tmp = TempDir::new("moved");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        let (mut app, rx) = git_app(&root);
        add_fake(&mut app, &a);
        app.list.select(Some(2));
        let moved = tmp.path().join("wts/a-moved");
        run_git(
            &root,
            &[
                "worktree",
                "move",
                a.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        );
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        // Claude keeps its folder's old path, so it can't follow.
        assert_eq!(app.sessions[&a].state, State::Stopping);
        assert!(!app.sessions.contains_key(&moved));
        assert_eq!(
            app.selected_path(),
            Some(moved.clone()),
            "the selection follows"
        );
        assert_eq!(
            app.status.text,
            "a was moved to a-moved outside meat-proxy · Claude stopped \
             (Claude can't follow a move; ⏎ starts a new one)"
        );
    }

    #[test]
    fn a_remove_popup_follows_its_worktree_moved_outside() {
        let tmp = TempDir::new("popmoved");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        let (mut app, rx) = git_app(&root);
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        let moved = tmp.path().join("wts/a-moved");
        let (from, to) = (a.to_str().unwrap(), moved.to_str().unwrap());
        run_git(&root, &["worktree", "move", from, to]);
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert!(matches!(&app.mode, Mode::ConfirmRemove { path, .. } if *path == moved));
        assert_eq!(app.status.text, "a was moved to a-moved outside meat-proxy");
        let s = screen(&mut app);
        assert!(s.contains("Remove worktree a-moved?"), "{s}");
        assert!(s.contains("changed since it opened"), "{s}");
    }

    #[test]
    fn the_selected_worktree_going_outside_is_told() {
        let tmp = TempDir::new("selgone");
        let root = repo_with_worktrees(tmp.path(), &["a", "b"]);
        let (mut app, rx) = git_app(&root);
        app.list.select(Some(2));
        let a = tmp.path().join("wts/a");
        run_git(&root, &["worktree", "remove", a.to_str().unwrap()]);
        // Moved to a folder of the same name: say where.
        let b = tmp.path().join("wts/b");
        std::fs::create_dir(tmp.path().join("elsewhere")).unwrap();
        let b2 = tmp.path().join("elsewhere/b");
        run_git(
            &root,
            &[
                "worktree",
                "move",
                b.to_str().unwrap(),
                b2.to_str().unwrap(),
            ],
        );
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert_eq!(app.status.text, "a was removed outside meat-proxy");
        app.list.select(Some(2));
        assert_eq!(app.selected_path(), Some(b2.clone()));
        let (from, to) = (b2.to_str().unwrap(), b.to_str().unwrap());
        run_git(&root, &["worktree", "move", from, to]);
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert_eq!(app.status.text, "b was moved to …/wts/b outside meat-proxy");
    }

    #[test]
    fn an_exited_session_removed_outside_is_announced() {
        let mut app = pane_app();
        let (id, _rx) = add_fake(&mut app, &wt_a());
        app.on_pty(PtyEvent::Exited(id, exit(3, None)));
        let a = app.repos[0]
            .worktrees
            .iter()
            .position(|w| w.path == wt_a())
            .unwrap();
        app.repos[0].worktrees.remove(a);
        let (_, _, note) = app.stop_orphans(&[], None);
        assert_eq!(
            note.as_deref(),
            Some("a was removed outside meat-proxy · its exited Claude closed")
        );
    }

    #[test]
    fn removing_a_repos_last_worktree_selects_its_neighbour() {
        let mut app = pane_app();
        app.repos.push(Repo {
            root: PathBuf::from("/nonexistent/other"),
            worktrees: vec![worktree("/nonexistent/other", true)],
            error: None,
        });
        app.rebuild_rows();
        // Rows: 0 repo, 1 main, 2 a, 3 b, 4 other, 5 its main.
        let b = PathBuf::from("/nonexistent/repo.worktrees/b");
        app.list.select(Some(3));
        app.after_remove(&b, Ok(()));
        assert_eq!(app.selected_path(), Some(wt_a()), "not the next repository");

        app.list.select(Some(1));
        app.after_remove(&wt_a(), Ok(()));
        assert_eq!(
            app.list.selected(),
            Some(1),
            "an unselected row's removal moves nothing"
        );
    }

    fn finish_creation(app: &mut App, path: &str) {
        let (tx, rx) = mpsc::channel();
        tx.send(CreateResult {
            root: PathBuf::from(ROOT),
            warning: None,
            prompt: "do it".into(),
            result: Ok(PathBuf::from(path)),
            loaded: None,
        })
        .unwrap();
        app.pending = Some(rx);
        // What git did meanwhile.
        app.repos[0].worktrees.push(worktree(path, false));
        app.rebuild_rows();
    }

    #[test]
    fn creation_in_an_untracked_repo_starts_no_claude() {
        const NEW: &str = "/nonexistent/repo.worktrees/new";
        let mut app = pane_app();
        app.mark_create_origin();
        finish_creation(&mut app, NEW);
        // Untracked while git was at work.
        app.repos.clear();
        app.rebuild_rows();
        assert!(matches!(app.poll(), Action::None));
        assert_eq!(
            app.status.text,
            "Created new, but its repository is no longer tracked · Claude not started"
        );
    }

    #[test]
    fn creation_does_not_steal_focus() {
        const NEW: &str = "/nonexistent/repo.worktrees/new";
        // Unmoved: focus the new session.
        let mut app = pane_app();
        app.list.select(Some(0));
        app.mark_create_origin();
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: true, .. }));
        assert_eq!(app.selected_target().unwrap().unwrap(), PathBuf::from(NEW));

        // Moved the selection: start in the background.
        let mut app = pane_app();
        app.list.select(Some(0));
        app.mark_create_origin();
        app.list.select(Some(3));
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: false, .. }));
        assert_eq!(app.list.selected(), Some(3));

        // Went to another pane since: same.
        let (mut app, _, _rx) = focused_app();
        app.set_focus(Focus::Sidebar);
        app.mark_create_origin();
        app.set_focus(Focus::Pane);
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: false, .. }));
        assert_eq!(app.focus, Focus::Pane);
        assert_eq!(app.list.selected(), Some(2));
    }

    #[test]
    fn creation_on_the_prs_panel_says_claude_started_and_where() {
        const NEW: &str = "/nonexistent/repo.worktrees/new";
        // Moved to the PRs/MRs panel while git worked: Claude starts with
        // no pane to show it, so the message says where it is.
        let mut app = pane_app();
        app.list.select(Some(0));
        app.mark_create_origin();
        app.panel = Panel::Prs;
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { .. }));
        assert_eq!(app.status.text, "Created new · Claude started: press 1");
        // Followed: it goes.
        app.set_panel(Panel::Worktrees);
        assert_eq!(app.status.text, "");

        // With the selection moved too.
        let mut app = pane_app();
        app.list.select(Some(0));
        app.mark_create_origin();
        app.list.select(Some(3));
        app.panel = Panel::Prs;
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: false, .. }));
        assert_eq!(
            app.status.text,
            "Claude started in new · press 1, select it and press ⏎"
        );
        // Followed: what's left to do stays.
        app.set_panel(Panel::Worktrees);
        assert_eq!(
            app.status.text,
            "Claude started in new · select it and press ⏎"
        );
        assert!(app.shown_status(Instant::now()).is_some());
    }

    fn type_prompt(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    fn alt(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    #[test]
    fn alt_commands_map_to_sidebar_keys() {
        let a = KeyModifiers::ALT;
        let sh = KeyModifiers::SHIFT;
        let cmd = |code, mods| alt_command(&KeyEvent::new(code, mods)).map(|k| k.code);
        assert_eq!(cmd(KeyCode::Char('n'), a), Some(KeyCode::Char('n')));
        // Legacy (ESC J) and kitty (⌥⇧ + base key) spellings.
        assert_eq!(cmd(KeyCode::Char('J'), a | sh), Some(KeyCode::Char('J')));
        assert_eq!(cmd(KeyCode::Char('j'), a | sh), Some(KeyCode::Char('J')));
        assert_eq!(cmd(KeyCode::Char('?'), a), Some(KeyCode::Char('?')));
        assert_eq!(cmd(KeyCode::Char('/'), a | sh), Some(KeyCode::Char('?')));
        assert_eq!(cmd(KeyCode::Char('n'), KeyModifiers::NONE), None);
        assert_eq!(cmd(KeyCode::Char('n'), a | KeyModifiers::CONTROL), None);
        assert_eq!(cmd(KeyCode::Enter, a), None, "⌥⏎ is Claude's newline");
        // Claude Code 2.1.333's ⌥ keys, but for ⌥D (delete word forward).
        for c in "bfyoptw".chars() {
            assert_eq!(cmd(KeyCode::Char(c), a), None, "⌥{c} is Claude's");
        }
    }

    #[test]
    fn alt_n_in_pane_opens_prompt_and_esc_returns() {
        let (mut app, _, rx) = focused_app();
        app.on_key(alt('n'));
        assert!(matches!(app.mode, Mode::NewWorktree { repo: 0, .. }));
        assert_eq!(app.focus, Focus::Sidebar, "the prompt has the keyboard");
        type_prompt(&mut app, "hi");
        assert_eq!(input(&app), "hi", "typed into the prompt");
        assert!(
            rx.try_recv().is_err(),
            "⌥N and the prompt never reach Claude"
        );

        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.focus, Focus::Pane, "back to the pane");
        assert_eq!(app.list.selected(), Some(2));
        app.on_key(key(KeyCode::Char('x')));
        app.on_key(ctrl('n'));
        assert_eq!(sent(&rx), b"x\x0e", "⌃N is Claude's");

        // The draft comes back, also from an exited session.
        app.sessions.get_mut(&wt_a()).unwrap().state = State::Exited(exit(0, None));
        app.on_key(alt('n'));
        assert_eq!(input(&app), "hi");
    }

    #[test]
    fn alt_keys_in_sidebar_act_like_plain_ones() {
        let mut app = pane_app();
        app.list.select(Some(3));
        app.on_key(alt('n'));
        assert!(matches!(app.mode, Mode::NewWorktree { .. }));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.focus, Focus::Sidebar);
        app.on_key(KeyEvent::new(
            KeyCode::Char('/'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert!(matches!(app.mode, Mode::Help));
    }

    #[test]
    fn alt_command_in_help_closes_it_and_runs() {
        let (mut app, _, rx_a) = focused_app();
        let (_, rx_b) = add_fake(&mut app, Path::new("/nonexistent/repo.worktrees/b"));
        let help = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT | KeyModifiers::SHIFT);
        app.on_key(help);
        assert!(matches!(app.mode, Mode::Help));
        // ⌥J isn't swallowed: help closes and b's Claude gets the keyboard.
        app.on_key(alt('j'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.list.selected(), Some(3));
        assert_eq!(app.focus, Focus::Pane);
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(sent(&rx_b), b"1");

        // ⌥? (or ?) toggles it closed rather than opening it again.
        app.on_key(help);
        app.on_key(help);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.focus, Focus::Pane);

        // ⌥N goes straight on to the prompt.
        app.on_key(help);
        app.on_key(alt('n'));
        assert!(matches!(app.mode, Mode::NewWorktree { .. }));
        app.on_key(key(KeyCode::Esc));

        // A plain key only closes it: q doesn't quit, nothing reaches
        // Claude.
        app.on_key(help);
        assert!(matches!(app.on_key(key(KeyCode::Char('q'))), Action::None));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(rx_a.try_recv().is_err() && rx_b.try_recv().is_err());
    }

    #[test]
    fn alt_j_k_switch_sessions_without_leaving_the_pane() {
        let (mut app, _, rx_a) = focused_app();
        let (_, rx_b) = add_fake(&mut app, Path::new("/nonexistent/repo.worktrees/b"));
        app.on_key(alt('j'));
        assert_eq!(app.list.selected(), Some(3));
        assert_eq!(app.focus, Focus::Pane, "b's Claude has the keyboard");
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(sent(&rx_b), b"1");

        app.on_key(alt('k'));
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(sent(&rx_a), b"2");

        // main has no Claude: the sidebar gets the keyboard, and ⌥L starts
        // one there.
        app.on_key(alt('k'));
        assert_eq!(app.list.selected(), Some(1));
        assert_eq!(app.focus, Focus::Sidebar);
        assert!(matches!(
            app.on_key(alt('l')),
            Action::StartPane { focus: true, .. }
        ));

        // Repository rows are passed over, wrapping around: from main,
        // ⌥K goes to the last worktree, not the repository above.
        app.on_key(alt('k'));
        assert_eq!(app.list.selected(), Some(3));
        app.on_key(alt('j'));
        assert_eq!(app.list.selected(), Some(1));

        // Also from main's Claude in the pane.
        let (_, _rx_main) = add_fake(&mut app, Path::new(ROOT));
        app.list.select(Some(1));
        app.set_focus(Focus::Pane);
        app.on_key(alt('k'));
        assert_eq!(
            app.list.selected(),
            Some(3),
            "round to b, not the repository"
        );
        assert_eq!(app.focus, Focus::Pane);
    }

    #[test]
    fn alt_h_and_popups_from_the_pane() {
        let (mut app, _, rx) = focused_app();
        app.on_key(alt('h'));
        assert_eq!(app.focus, Focus::Sidebar, "⌥H stays in the sidebar");
        app.set_focus(Focus::Pane);

        // Help, quit and stop all come back to the pane when cancelled.
        let help = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT | KeyModifiers::SHIFT);
        for (open, popup) in [(help, "help"), (alt('q'), "quit"), (alt('x'), "stop")] {
            app.on_key(open);
            assert!(!matches!(app.mode, Mode::Normal), "{popup}");
            app.on_key(key(KeyCode::Esc));
            assert!(matches!(app.mode, Mode::Normal), "{popup}");
            assert_eq!(app.focus, Focus::Pane, "{popup}");
        }
        app.on_key(alt('d'));
        assert!(matches!(app.mode, Mode::ConfirmRemove { .. }));
        app.on_key(key(KeyCode::Esc));
        assert!(rx.try_recv().is_err(), "nothing reached Claude");

        // ⌥ keys that aren't commands go to Claude.
        app.on_key(alt('o'));
        app.on_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(sent(&rx), b"\x1bo\x1bb");
    }

    #[test]
    fn creation_from_pane_takes_focus_unless_typed_into_claude() {
        const NEW: &str = "/nonexistent/repo.worktrees/new";
        let submit = |app: &mut App| {
            app.on_key(alt('n'));
            type_prompt(app, "do it");
            app.on_key(key(KeyCode::Enter));
            assert!(app.is_creating());
            assert_eq!(app.focus, Focus::Pane, "back to the pane while it's made");
            // The test's stand-in for the background job.
            app.pending = None;
        };

        // Idle meanwhile: the new worktree's Claude takes over.
        let (mut app, _, rx) = focused_app();
        submit(&mut app);
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: true, .. }));
        assert_eq!(app.selected_target().unwrap().unwrap(), PathBuf::from(NEW));
        assert!(rx.try_recv().is_err(), "the old Claude got no keys");

        // Typed into the old Claude meanwhile: it keeps the keyboard.
        let (mut app, _, rx) = focused_app();
        submit(&mut app);
        app.on_key(key(KeyCode::Char('z')));
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: false, .. }));
        assert_eq!(app.list.selected(), Some(2));
        assert_eq!(app.focus, Focus::Pane);
        assert_eq!(sent(&rx), b"z");

        // A paste counts as typing.
        let (mut app, _, _rx) = focused_app();
        submit(&mut app);
        app.on_paste("more");
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: false, .. }));
    }

    #[test]
    fn creation_always_starts_a_pane_session() {
        const NEW: &str = "/nonexistent/repo.worktrees/new";
        // Window mode: still the pane, not a Ghostty window.
        let mut app = pane_app();
        app.open_in_window = true;
        app.list.select(Some(0));
        app.mark_create_origin();
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: true, .. }));

        // A popup is open: start now, in the background, popup untouched.
        let mut app = pane_app();
        app.list.select(Some(0));
        app.mark_create_origin();
        app.mode = Mode::Help;
        finish_creation(&mut app, NEW);
        assert!(matches!(app.poll(), Action::StartPane { focus: false, .. }));
        assert!(matches!(app.mode, Mode::Help));
        assert_eq!(app.focus, Focus::Sidebar);
    }

    #[test]
    fn untrack_leaves_no_pane_to_focus() {
        let (mut app, _, _rx) = focused_app();
        app.on_key(ctrl('\\'));
        app.list.select(Some(0));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.mode, Mode::ConfirmUntrack { .. }));
        app.on_key(key(KeyCode::Char('y')));
        assert!(app.repos.is_empty());
        assert_eq!(app.sessions[&wt_a()].state, State::Stopping);
        assert!(app.shown_session().is_none());
        // The focus key finds nothing to focus, and says what to do.
        app.on_key(ctrl('\\'));
        assert_eq!(app.focus, Focus::Sidebar);
        assert_eq!(app.status.text, NO_REPOS);
        for k in [KeyCode::Enter, KeyCode::Char('l'), KeyCode::Char('x')] {
            app.status.text.clear();
            app.on_key(key(k));
            assert_eq!(app.status.text, NO_REPOS, "{k:?}");
        }
    }

    #[test]
    fn bell_in_background_sets_attention() {
        let (mut app, id, _rx) = focused_app();
        let (other, _rx2) = add_fake(&mut app, Path::new(ROOT));
        app.sessions[&PathBuf::from(ROOT)].lock().process(b"\x07");
        app.on_pty(PtyEvent::Output(other));
        assert!(app.sessions[&PathBuf::from(ROOT)].attention);
        app.shown_session()
            .unwrap()
            .lock()
            .process(b"\x07\x1b]52;c;aGk=\x07");
        app.on_pty(PtyEvent::Output(id));
        assert!(!app.shown_session().unwrap().attention, "focused: no badge");
        assert_eq!(app.clipboard_out, vec![b"aGk=".to_vec()]);
    }

    #[test]
    fn background_turn_end_is_signalled() {
        use crate::pane::SETTLE;
        let (mut app, _id, _rx) = focused_app();
        let (other, _rx2) = add_fake(&mut app, Path::new(ROOT));
        let root = PathBuf::from(ROOT);
        let past = Instant::now() - SETTLE * 2;

        let s = app.sessions.get_mut(&root).unwrap();
        s.lock().process(b"esc to interrupt");
        app.on_pty(PtyEvent::Output(other));
        assert!(app.sessions[&root].working());
        assert!(app.animating());

        let s = app.sessions.get_mut(&root).unwrap();
        s.lock().process(b"\x1b[2K\r> ");
        s.observe(past);
        app.settle_sessions(Instant::now());
        let s = &app.sessions[&root];
        assert!(!s.working());
        assert!(s.unseen, "finished while looking elsewhere");
        assert_eq!(s.last_turn, Some(Outcome::Done));
        assert!(app.status.text.contains("is done"), "{}", app.status.text);

        // A bell for the finished turn doesn't hide the ✓ behind a "!".
        app.sessions[&root].lock().process(b"\x07");
        app.on_pty(PtyEvent::Output(other));
        assert!(!app.sessions[&root].attention);

        // Looking at it clears the badge.
        app.set_focus(Focus::Sidebar);
        app.list.select(Some(0));
        app.set_focus(Focus::Pane);
        assert!(!app.sessions[&root].unseen);
    }

    #[test]
    fn turn_error_is_reported_as_error() {
        use crate::pane::SETTLE;
        let (mut app, id, _rx) = focused_app();
        let s = app.shown_session_mut().unwrap();
        s.lock().process(b"esc to interrupt");
        app.on_pty(PtyEvent::Output(id));
        let s = app.shown_session_mut().unwrap();
        s.lock().process(b"\x1b[2K\rAPI Error: 401\r\n> ");
        s.observe(Instant::now() - SETTLE * 2);
        app.settle_sessions(Instant::now());
        let s = app.shown_session().unwrap();
        assert_eq!(s.last_turn, Some(Outcome::Error));
        assert!(!s.unseen, "watched as it happened");
        assert!(app.status.is_error);
    }

    #[test]
    fn scroll_keys_and_typing() {
        let (mut app, _id, rx) = focused_app();
        app.pane_size = Some((10, 80));
        for i in 0..100 {
            app.shown_session()
                .unwrap()
                .lock()
                .process(format!("line {i}\r\n").as_bytes());
        }
        let scrolled = |app: &App| app.shown_session().unwrap().lock().screen().scrollback();
        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT));
        assert_eq!(scrolled(&app), 9);
        assert!(sent(&rx).is_empty(), "scroll keys stay here");
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::SHIFT));
        assert_eq!(scrolled(&app), 0);
        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(scrolled(&app), 0, "plain PgUp goes to Claude");
        assert_eq!(sent(&rx), b"\x1b[5~");

        app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT));
        assert!(scrolled(&app) > 9);
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(scrolled(&app), 0, "typing returns to the live screen");

        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 60, 10));
        let wheel = |kind, column| {
            AppEvent::Term(Event::Mouse(MouseEvent {
                kind,
                column,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }))
        };
        app.handle(wheel(MouseEventKind::ScrollUp, 40)).unwrap();
        assert_eq!(scrolled(&app), 3);
        app.handle(wheel(MouseEventKind::ScrollUp, 5)).unwrap();
        assert_eq!(scrolled(&app), 3, "not over the pane");
        app.handle(wheel(MouseEventKind::ScrollDown, 40)).unwrap();
        assert_eq!(scrolled(&app), 0);
    }

    #[test]
    fn help_scroll_keys_scroll_only_when_it_overflows() {
        let mut app = pane_app();
        app.on_key(key(KeyCode::Char('?')));
        assert!(matches!(app.mode, Mode::Help));
        app.help_view = (10, 25);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.help_scroll, 2);
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(app.help_scroll, 11);
        app.on_key(key(KeyCode::End));
        assert_eq!(app.help_scroll, 25);
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.help_scroll, 25, "clamped");
        app.handle(mouse(MouseEventKind::ScrollUp, 50, 5)).unwrap();
        assert_eq!(app.help_scroll, 22);
        assert!(matches!(app.mode, Mode::Help));
        app.on_key(key(KeyCode::Char('x')));
        assert!(matches!(app.mode, Mode::Normal), "other keys close it");

        // Reopened, it starts at the top; when it fits, ↓ closes it too.
        app.on_key(key(KeyCode::Char('?')));
        assert_eq!(app.help_scroll, 0);
        app.help_view = (30, 0);
        app.on_key(key(KeyCode::Down));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn fullscreen_claude_gets_the_mouse_and_scroll_keys() {
        let (mut app, _id, rx) = focused_app();
        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 60, 10));
        // Claude's fullscreen renderer: the alternate screen, SGR mouse
        // reports for presses, drags and motion.
        app.shown_session()
            .unwrap()
            .lock()
            .process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");

        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT));
        assert_eq!(sent(&rx), b"\x1b[5~");
        app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT));
        assert_eq!(sent(&rx), b"\x1b[1;5H");
        app.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::SHIFT));
        assert_eq!(sent(&rx), b"\x1b[1;5F");

        app.handle(mouse(MouseEventKind::ScrollUp, 40, 5)).unwrap();
        assert_eq!(sent(&rx), b"\x1b[<64;11;5M", "pane-relative, 1-based");
        app.handle(mouse(MouseEventKind::ScrollUp, 5, 5)).unwrap();
        assert!(sent(&rx).is_empty(), "not over the pane");

        // From the sidebar, PgUp scrolls Claude too, and a press over the
        // pane is Claude's (no selection of our own) and focuses it.
        app.set_focus(Focus::Sidebar);
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(sent(&rx), b"\x1b[6~");
        let left = MouseButton::Left;
        app.handle(mouse(MouseEventKind::Down(left), 31, 2))
            .unwrap();
        assert_eq!(app.focus, Focus::Pane);
        // The drag leaves the pane: Claude still gets it, at the edge.
        app.handle(mouse(MouseEventKind::Drag(left), 0, 2)).unwrap();
        app.handle(mouse(MouseEventKind::Up(left), 0, 2)).unwrap();
        assert_eq!(sent(&rx), b"\x1b[<0;2;2M\x1b[<32;1;2M\x1b[<0;1;2m".to_vec());
        assert!(app.selection.is_none());
        assert!(app.mouse_held.is_none());
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> AppEvent {
        AppEvent::Term(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }))
    }

    #[test]
    fn counts_read_as_plain_words() {
        assert_eq!(count(1, "file"), "1 file");
        assert_eq!(count(0, "file"), "0 files");
        assert_eq!(count(3, "Claude session"), "3 Claude sessions");
        assert_eq!(count(2, "repository"), "2 repositories");
        assert_eq!(count(1, "repository"), "1 repository");
        assert_eq!(count(2, "day"), "2 days");
    }

    #[test]
    fn base64_encodes() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"hi"), "aGk=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"abcd"), "YWJjZA==");
    }

    #[test]
    fn drag_selects_and_copies() {
        let (mut app, id, rx) = focused_app();
        app.set_focus(Focus::Sidebar);
        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 80, 24));
        app.shown_session()
            .unwrap()
            .lock()
            .process(b"hello world\r\nsecond line");
        let left = MouseButton::Left;

        app.handle(mouse(MouseEventKind::Down(left), 36, 1))
            .unwrap();
        assert_eq!(app.focus, Focus::Pane, "a click in the pane focuses it");
        app.handle(mouse(MouseEventKind::Drag(left), 35, 2))
            .unwrap();
        let sel = app.selection.unwrap();
        assert_eq!((sel.session, sel.ordered()), (id, ((0, 6), (1, 5))));
        app.handle(mouse(MouseEventKind::Up(left), 35, 2)).unwrap();
        assert_eq!(
            app.clipboard_out,
            vec![base64(b"world\nsecond").into_bytes()]
        );
        assert!(app.status.text.contains("Copied 12"), "{}", app.status.text);
        assert!(app.selection.is_some(), "stays highlighted");
        assert!(sent(&rx).is_empty(), "the mouse sends nothing to Claude");

        // Typing clears it; a plain click selects nothing.
        app.on_key(key(KeyCode::Char('a')));
        assert!(app.selection.is_none());
        app.handle(mouse(MouseEventKind::Down(left), 40, 3))
            .unwrap();
        app.handle(mouse(MouseEventKind::Up(left), 40, 3)).unwrap();
        assert!(app.selection.is_none());
        assert_eq!(app.clipboard_out.len(), 1);
    }

    #[test]
    fn click_selects_sidebar_row() {
        let (mut app, _id, _rx) = focused_app();
        app.sidebar_rect = Some(ratatui::layout::Rect::new(0, 0, 30, 20));
        let left = MouseButton::Left;
        app.handle(mouse(MouseEventKind::Down(left), 5, 1)).unwrap();
        assert_eq!(app.list.selected(), Some(0));
        assert_eq!(app.focus, Focus::Sidebar);
        app.handle(mouse(MouseEventKind::Down(left), 5, 0)).unwrap();
        assert_eq!(app.list.selected(), Some(0), "the border selects nothing");
        app.handle(mouse(MouseEventKind::Down(left), 5, 15))
            .unwrap();
        assert_eq!(app.list.selected(), Some(0), "below the last row");

        // A sidebar too short to show every row: the bottom border is not
        // the row behind it.
        app.sidebar_rect = Some(ratatui::layout::Rect::new(0, 0, 30, 3));
        app.handle(mouse(MouseEventKind::Down(left), 5, 2)).unwrap();
        assert_eq!(app.list.selected(), Some(0), "the bottom border");
        app.sidebar_rect = Some(ratatui::layout::Rect::new(0, 0, 30, 1));
        app.handle(mouse(MouseEventKind::Down(left), 5, 0)).unwrap();
        assert_eq!(app.list.selected(), Some(0), "no room for rows");
    }

    #[test]
    fn a_sidebar_click_from_the_pane_tells_the_focused_claude() {
        let (mut app, _id, rx) = focused_app();
        app.shown_session().unwrap().lock().process(b"\x1b[?1004h");
        app.sidebar_rect = Some(ratatui::layout::Rect::new(0, 0, 30, 20));
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 1))
            .unwrap();
        assert_eq!(app.focus, Focus::Sidebar);
        assert_eq!(app.list.selected(), Some(0));
        assert_eq!(sent(&rx), b"\x1b[O");
    }

    /// `pane_app` with a second repository, a session in worktree `a`
    /// (selected), and the PRs/MRs panel shown. PRs/MRs rows: 0 `repo`,
    /// 1 `other`, 2 `third`.
    fn prs_app() -> (App, Receiver<Vec<u8>>) {
        let mut app = pane_app();
        for name in ["other", "third"] {
            app.repos.push(Repo {
                root: PathBuf::from(format!("/nonexistent/{name}")),
                worktrees: vec![],
                error: None,
            });
        }
        app.rebuild_rows();
        let (_, rx) = add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('2')));
        (app, rx)
    }

    #[test]
    fn two_shows_the_prs_panel_and_one_brings_back_worktrees() {
        let mut app = pane_app();
        let (_, _rx) = add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        assert_eq!(app.panel, Panel::Worktrees);
        assert!(app.shown_session().is_some());

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.panel, Panel::Prs);
        assert!(app.shown_session().is_none(), "the panel has no pane");
        assert_eq!(app.pr_rows, [PrRow::Repo(0), PrRow::Note(0)]);
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(0)));

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.panel, Panel::Worktrees);
        assert!(app.shown_session().is_some());
    }

    /// `1` returns to Worktrees with the list selection as it was.
    #[test]
    fn one_brings_back_worktrees_with_its_selection_unchanged() {
        let mut app = pane_app();
        let (_, _rx) = add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('2')));
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.list.selected(), Some(2));
    }

    /// A fake opener that appends its arguments to `<dir>/log`, then runs
    /// `after`.
    fn fake_opener_then(dir: &Path, after: &str) -> PathBuf {
        let log = dir.join("log");
        let body = format!("echo \"$*\" >> '{}'\n{after}", log.display());
        fake_script(dir, "opener", &body)
    }

    /// A fake opener that only logs.
    fn fake_opener(dir: &Path) -> PathBuf {
        fake_opener_then(dir, "")
    }

    /// Wait for the next event and hand it to `app`, as the main loop would;
    /// nothing is handled if none arrives in time.
    fn handle_next(app: &mut App, rx: &Receiver<AppEvent>) {
        if let Ok(ev) = rx.recv_timeout(Duration::from_secs(10)) {
            app.handle(ev).unwrap();
        }
    }

    /// `prs_app` with one PR (url `https://x/1`) under the first repo and
    /// the fake opener; the selection is on the repo header.
    fn opener_app(tmp: &TempDir) -> (App, Receiver<AppEvent>) {
        let (mut app, _rx) = prs_app();
        let (tx, events) = mpsc::channel();
        app.events = tx;
        app.opener = fake_opener(tmp.path());
        let mut pr = pull(1, "x");
        pr.url = "https://x/1".into();
        read_all(&mut app, vec![("/nonexistent/repo", listed(vec![pr]))]);
        app.pr_list.select(Some(0));
        (app, events)
    }

    #[test]
    fn enter_l_and_right_open_the_selected_pr_with_the_opener() {
        let tmp = TempDir::new("opener");
        let (mut app, rx) = opener_app(&tmp);
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Pr(0, 0)));
        assert!(matches!(app.on_key(key(KeyCode::Enter)), Action::None));
        handle_next(&mut app, &rx);
        app.on_key(key(KeyCode::Right));
        handle_next(&mut app, &rx);
        app.on_key(key(KeyCode::Char('l')));
        handle_next(&mut app, &rx);
        let log = std::fs::read_to_string(tmp.path().join("log")).unwrap();
        assert_eq!(log, "https://x/1\nhttps://x/1\nhttps://x/1\n");
        assert!(!app.status.is_error);
    }

    #[test]
    fn opening_a_pr_says_so() {
        let tmp = TempDir::new("opener-says");
        let (mut app, rx) = opener_app(&tmp);
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.status.text, "Opened #1 in the browser");
        handle_next(&mut app, &rx);
        assert!(!app.status.is_error);
    }

    #[test]
    fn enter_on_a_repository_header_says_to_select_a_pr() {
        let tmp = TempDir::new("opener-header");
        let (mut app, rx) = opener_app(&tmp);
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Enter));
        handle_next(&mut app, &rx);
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(0)));
        for code in [KeyCode::Enter, KeyCode::Right, KeyCode::Char('l')] {
            app.on_key(key(code));
            assert_eq!(app.status.text, "Select a PR/MR to open it");
        }
        // Only the PR was opened.
        let log = std::fs::read_to_string(tmp.path().join("log")).unwrap();
        assert_eq!(log, "https://x/1\n");
        // It is about the PRs/MRs list: the Worktrees panel drops it, but
        // keeps news of what happened.
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.status.text, "");
        app.on_key(key(KeyCode::Char('2')));
        app.info("Opened #1 in the browser");
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.status.text, "Opened #1 in the browser");
    }

    #[test]
    fn worktree_keys_on_the_prs_panel_say_where_they_act() {
        let (mut app, _rx) = prs_app();
        for c in ['n', 'w', 'd', 'x', 'o'] {
            app.on_key(key(KeyCode::Char(c)));
            assert_eq!(app.status.text, format!("{c} is a Worktrees key: press 1"));
            assert!(matches!(app.mode, Mode::Normal), "{c}");
        }
        // The focus key too, named as it is set.
        app.on_key(ctrl('\\'));
        assert_eq!(app.status.text, "⌃\\ is a Worktrees key: press 1");
        app.focus_key = FocusKey::F(5);
        app.on_key(key(KeyCode::F(5)));
        assert_eq!(app.status.text, "F5 is a Worktrees key: press 1");
        assert_eq!((app.panel, app.focus), (Panel::Prs, Focus::Sidebar));
    }

    #[test]
    fn a_slow_repository_holds_back_no_other() {
        let tmp = TempDir::new("prs-slow");
        let slow = tmp.path().join("slow");
        std::fs::create_dir(&slow).unwrap();
        run_git(&slow, &["init", "-q"]);
        run_git(
            &slow,
            &["remote", "add", "origin", "https://github.com/o/r.git"],
        );
        let plain = repo_with_worktrees(&tmp.path().join("plain"), &[]);
        let (mut app, rx) = git_app(&slow);
        app.repos.push(Repo::load(plain.clone()));
        app.rebuild_rows();
        app.gh = fake_script(tmp.path(), "gh", "sleep 3\necho '[]'");
        app.request_pr_read();
        let started = Instant::now();
        let first = next_prs(&rx);
        assert!(started.elapsed() < Duration::from_secs(2), "held back");
        app.on_prs(first);
        assert_eq!(app.pr_note(1).as_deref(), Some("no GitHub/GitLab remote"));
        assert_eq!(app.pr_note(0).as_deref(), Some("reading…"));
        assert!(app.pr_reading() && app.pr_read_pending(0) && !app.pr_read_pending(1));
        app.on_prs(next_prs(&rx));
        assert_eq!(app.pr_note(0).as_deref(), Some("no open PRs"));
        assert!(!app.pr_reading());
    }

    #[test]
    fn enter_on_a_repo_header_runs_no_opener() {
        let tmp = TempDir::new("opener-header");
        let (mut app, _rx) = opener_app(&tmp);
        app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Right));
        assert!(!tmp.path().join("log").exists());
    }

    #[test]
    fn an_opener_exiting_non_zero_gives_its_stderr_as_one_status_line() {
        let tmp = TempDir::new("opener-fails");
        let (mut app, rx) = opener_app(&tmp);
        app.opener = fake_opener_then(tmp.path(), "echo 'no handler for https' >&2\nexit 1");
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Enter));
        handle_next(&mut app, &rx);
        assert!(app.status.is_error);
        assert_eq!(app.status.text, "no handler for https");
    }

    #[test]
    fn a_silent_failing_opener_gives_its_exit_code() {
        let tmp = TempDir::new("opener-silent");
        let (mut app, rx) = opener_app(&tmp);
        app.opener = fake_opener_then(tmp.path(), "exit 3");
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Enter));
        handle_next(&mut app, &rx);
        assert_eq!(app.status.text, "opener exited with code 3");
    }

    #[test]
    fn an_opener_that_cannot_start_gives_one_status_line() {
        let tmp = TempDir::new("opener-missing");
        let (mut app, _rx) = opener_app(&tmp);
        app.opener = tmp.path().join("no-such-opener");
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Enter));
        assert!(app.status.is_error);
        assert!(
            app.status.text.contains("failed to run"),
            "{}",
            app.status.text
        );
        assert!(!app.status.text.contains('\n'));
    }

    #[test]
    fn untracking_a_repo_keeps_the_prs_selection_on_the_same_pr() {
        let (mut app, _rx) = prs_app();
        let roots: Vec<PathBuf> = app.repos.iter().map(|r| r.root.clone()).collect();
        let reads = roots
            .iter()
            .enumerate()
            .map(|(i, root)| {
                (
                    root.to_str().unwrap(),
                    listed(vec![pull(i as u64 * 10 + 1, "x")]),
                )
            })
            .collect();
        read_all(&mut app, reads);
        app.pr_list.select(Some(3));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Pr(1, 0)));
        app.mode = Mode::ConfirmUntrack {
            root: roots[0].clone(),
        };
        app.confirm_guard = Duration::ZERO;
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.repos.len(), 2);
        assert_eq!(app.selected_pr_row(), Some(PrRow::Pr(0, 0)));
        assert_eq!(app.pr(0, 0).map(|p| p.number), Some(11));
    }

    #[test]
    fn the_prs_panel_moves_its_own_selection() {
        let (mut app, _rx) = prs_app();
        // Each header has a "reading…" note under it, which is passed over.
        let at = |app: &App| app.selected_pr_row();
        assert_eq!(at(&app), Some(PrRow::Repo(0)));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(at(&app), Some(PrRow::Repo(1)));
        app.on_key(key(KeyCode::Down));
        assert_eq!(at(&app), Some(PrRow::Repo(2)));
        app.on_key(key(KeyCode::Down));
        assert_eq!(at(&app), Some(PrRow::Repo(0)), "wraps");
        app.on_key(key(KeyCode::Char('k')));
        assert_eq!(at(&app), Some(PrRow::Repo(2)));
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(at(&app), Some(PrRow::Repo(0)));
        app.on_key(key(KeyCode::End));
        assert_eq!(at(&app), Some(PrRow::Repo(2)));
        app.on_key(key(KeyCode::Home));
        assert_eq!(at(&app), Some(PrRow::Repo(0)));
        app.on_key(key(KeyCode::Char('J')));
        assert_eq!(at(&app), Some(PrRow::Repo(1)));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(at(&app), Some(PrRow::Repo(2)));
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(at(&app), Some(PrRow::Repo(1)));
        app.on_key(key(KeyCode::Char('K')));
        assert_eq!(at(&app), Some(PrRow::Repo(0)));
        // An ⌥ chord acts as its plain key, not as ⌥J's skip to worktrees.
        app.on_key(alt('j'));
        assert_eq!(at(&app), Some(PrRow::Repo(1)));
        assert_eq!(app.list.selected(), Some(2), "the worktrees stay put");
    }

    #[test]
    fn the_prs_panel_ignores_keys_for_worktrees_and_the_hidden_session() {
        let (mut app, rx) = prs_app();
        app.focus_key = FocusKey::DEFAULT;
        let window = app.open_in_window;
        let focus_key = KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL);
        let keys = [
            key(KeyCode::Char('w')),
            key(KeyCode::Char('n')),
            key(KeyCode::Char('d')),
            key(KeyCode::Char('x')),
            key(KeyCode::Char('o')),
            key(KeyCode::Char('h')),
            focus_key,
            key(KeyCode::PageUp),
            key(KeyCode::PageDown),
            KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::End, KeyModifiers::SHIFT),
            alt('n'),
            alt('x'),
            alt('d'),
        ];
        app.on_key(key(KeyCode::Char('j')));
        for k in keys {
            assert!(matches!(app.on_key(k), Action::None), "{k:?}");
            assert!(matches!(app.mode, Mode::Normal), "{k:?}");
            assert_eq!(app.panel, Panel::Prs, "{k:?}");
            assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(1)), "{k:?}");
            assert_eq!(app.list.selected(), Some(2), "{k:?}");
            assert_eq!(app.focus, Focus::Sidebar, "{k:?}");
            assert_eq!(app.open_in_window, window, "{k:?}");
        }
        assert!(sent(&rx).is_empty(), "nothing reaches the session");
        assert_eq!(app.sessions.len(), 1);
    }

    #[test]
    fn the_prs_panel_keeps_help_quit_add_and_refresh() {
        let (mut app, _rx) = prs_app();
        app.reload = true;
        app.events = mpsc::channel().0;
        assert_ne!(app.status.text, READING_PRS);
        app.on_key(key(KeyCode::Char('r')));
        assert_eq!(app.status.text, READING_PRS);
        app.on_key(key(KeyCode::Char('?')));
        assert!(matches!(app.mode, Mode::Help));
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('a')));
        assert!(matches!(app.mode, Mode::AddRepo { .. }));
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('q')));
        assert!(matches!(app.mode, Mode::ConfirmQuit), "a session runs");
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.panel, Panel::Prs);
    }

    #[test]
    fn a_new_repository_is_selected_in_the_prs_panel() {
        let tmp = TempDir::new("addprs");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let (mut app, _rx) = prs_app();
        app.on_key(key(KeyCode::Char('a')));
        app.on_paste(root.to_str().unwrap());
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.panel, Panel::Prs);
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(3)));
    }

    #[test]
    fn a_rail_click_switches_the_panel_and_takes_the_keys_from_the_pane() {
        let (mut app, id, rx) = focused_app();
        app.rail_rect = Some(ratatui::layout::Rect::new(0, 0, 7, 20));
        app.pane_rect = Some(ratatui::layout::Rect::new(50, 1, 40, 10));
        let left = MouseButton::Left;
        let click = |app: &mut App, y| {
            app.handle(mouse(MouseEventKind::Down(left), 1, y)).unwrap();
        };

        // The border, the row between the icons and the space under them
        // are no icons.
        click(&mut app, 0);
        click(&mut app, 3);
        click(&mut app, 6);
        click(&mut app, 19);
        assert_eq!(app.panel, Panel::Worktrees);
        assert_eq!(app.focus, Focus::Pane);

        // The first icon, either of its rows, with the panel already shown,
        // changes nothing.
        click(&mut app, 1);
        click(&mut app, 2);
        assert_eq!(app.panel, Panel::Worktrees);
        assert_eq!(app.focus, Focus::Pane);

        app.shown_session().unwrap().lock().process(b"\x1b[?1004h");
        click(&mut app, 5);
        assert_eq!(sent(&rx), b"\x1b[O", "Claude is told it lost focus");
        assert_eq!(app.panel, Panel::Prs);
        assert_eq!(app.focus, Focus::Sidebar, "no pane to type into");
        assert!(app.shown_session().is_none());
        app.on_key(key(KeyCode::Char('z')));
        assert!(sent(&rx).is_empty());

        click(&mut app, 2);
        assert_eq!(app.panel, Panel::Worktrees);
        assert_eq!(app.list.selected(), Some(2));
        assert_eq!(app.shown_session().map(|s| s.id), Some(id));
    }

    #[test]
    fn a_click_on_a_header_or_its_note_selects_the_header() {
        let (mut app, _rx) = prs_app();
        app.sidebar_rect = Some(ratatui::layout::Rect::new(4, 0, 30, 20));
        let left = MouseButton::Left;
        // Each header has a second row, its "reading…" note.
        app.handle(mouse(MouseEventKind::Down(left), 8, 5)).unwrap();
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(2)));
        assert_eq!(app.list.selected(), Some(2), "the other panel's untouched");
        app.handle(mouse(MouseEventKind::Down(left), 8, 3)).unwrap();
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(1)));
        app.handle(mouse(MouseEventKind::Down(left), 8, 4)).unwrap();
        assert_eq!(
            app.selected_pr_row(),
            Some(PrRow::Repo(1)),
            "the note is its header's"
        );
        app.handle(mouse(MouseEventKind::Down(left), 8, 10))
            .unwrap();
        assert_eq!(
            app.selected_pr_row(),
            Some(PrRow::Repo(1)),
            "below the last row"
        );
    }

    #[test]
    fn coming_back_to_a_scrolled_pr_starts_its_details_at_the_top() {
        let (mut app, _rx) = prs_app();
        read_all(
            &mut app,
            vec![(
                "/nonexistent/repo",
                listed(vec![pull(1, "x"), pull(2, "y")]),
            )],
        );
        app.pr_list.select(Some(1));
        // As drawn: a page of 5 lines, 20 more to scroll.
        app.pr_details_view = DetailsView {
            page_down: 5,
            page_up: 5,
            max: 20,
        };
        let press = |app: &mut App, code| {
            app.handle(AppEvent::Term(Event::Key(key(code)))).unwrap();
        };
        press(&mut app, KeyCode::PageDown);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.pr_details_scroll(), 10);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.pr_details_scroll(), 0);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.pr_details_scroll(), 0, "back on #1, at its top");
        // A re-read that keeps the selection on its PR keeps the scroll.
        press(&mut app, KeyCode::PageDown);
        app.handle(AppEvent::Prs(PrsRead {
            root: PathBuf::from("/nonexistent/repo"),
            result: listed(vec![pull(3, "z"), pull(1, "x"), pull(2, "y")]),
        }))
        .unwrap();
        assert_eq!(app.pr_details_scroll(), 5);
    }

    #[test]
    fn the_press_1_hint_goes_once_the_worktrees_panel_shows() {
        let (mut app, _rx) = prs_app();
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(app.status.text, "n is a Worktrees key: press 1");
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.status.text, "");
        // Another message stays.
        app.on_key(key(KeyCode::Char('2')));
        app.info("Added echo");
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.status.text, "Added echo");
    }

    #[test]
    fn a_jump_to_a_header_brings_its_prs_into_view() {
        let (mut app, _rx) = prs_app();
        // Six rows show.
        app.sidebar_rect = Some(ratatui::layout::Rect::new(4, 0, 30, 8));
        let many = |n: u64| listed((1..=n).map(|i| pull(i, "x")).collect());
        read_all(
            &mut app,
            vec![
                ("/nonexistent/repo", many(8)),
                ("/nonexistent/other", RepoPrs::NoForge),
                ("/nonexistent/third", many(3)),
            ],
        );
        // Rows: repo 0 and its PRs 1-8, other 9 and its note 10, third 11
        // and its PRs 12-14.
        let shown = |app: &App| app.pr_list.offset()..app.pr_list.offset() + 6;
        app.pr_list.select(Some(0));
        app.on_key(key(KeyCode::Char('J')));
        app.on_key(key(KeyCode::Char('J')));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(2)));
        assert_eq!(shown(&app), 9..15, "third and all three PRs");
        // Back up to a header with more than fit: it goes to the top.
        app.on_key(key(KeyCode::Char('K')));
        app.on_key(key(KeyCode::Char('K')));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(0)));
        assert_eq!(shown(&app), 0..6);
        // Row by row, the list scrolls only as far as the selection.
        // (Ten of them, past other's note.)
        for _ in 0..10 {
            app.on_key(key(KeyCode::Char('j')));
        }
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(2)));
        assert_eq!(app.pr_list.offset(), 0, "untouched until drawn");

        // The repo selected on the Worktrees panel, shown by `2`.
        app.on_key(key(KeyCode::Char('1')));
        *app.pr_list.offset_mut() = 0;
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(shown(&app), 9..15);
        // And on a read that fills a header's list.
        *app.pr_list.offset_mut() = 6;
        read_all(&mut app, vec![("/nonexistent/third", many(4))]);
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(2)));
        assert_eq!(shown(&app), 10..16);
    }

    #[test]
    fn a_resize_brings_a_selected_headers_prs_into_view() {
        let (mut app, _rx) = prs_app();
        let side = |h| ratatui::layout::Rect::new(4, 0, 30, h);
        app.set_sidebar_rect(side(20));
        let many = |n: u64| listed((1..=n).map(|i| pull(i, "x")).collect());
        read_all(
            &mut app,
            vec![
                ("/nonexistent/repo", many(8)),
                ("/nonexistent/other", RepoPrs::NoForge),
                ("/nonexistent/third", many(3)),
            ],
        );
        // Rows as in `a_jump_to_a_header_brings_its_prs_into_view`; all
        // 15 show, `third` (row 11) selected.
        app.pr_list.select(Some(11));
        *app.pr_list.offset_mut() = 0;
        // The same height again changes nothing.
        app.set_sidebar_rect(side(20));
        assert_eq!(app.pr_list.offset(), 0);
        // Six rows show now: `third` and its three PRs among them, not
        // `third` alone on the last row.
        app.set_sidebar_rect(side(8));
        assert_eq!(app.pr_list.offset(), 9);
        // A PR selected is left to the list, which keeps it in view.
        app.pr_list.select(Some(1));
        app.set_sidebar_rect(side(20));
        app.set_sidebar_rect(side(5));
        assert_eq!(app.pr_list.offset(), 9);
    }

    #[test]
    fn the_wheel_over_the_prs_list_moves_its_selection_and_stops_at_the_ends() {
        let (mut app, _rx) = prs_app();
        app.sidebar_rect = Some(ratatui::layout::Rect::new(4, 0, 30, 6));
        read_all(
            &mut app,
            vec![
                (
                    "/nonexistent/repo",
                    listed((1..=5).map(|n| pull(n, "x")).collect()),
                ),
                ("/nonexistent/other", RepoPrs::NoForge),
                ("/nonexistent/third", listed(vec![pull(9, "y")])),
            ],
        );
        // Rows: repo 0, its PRs 1-5, other 6 and its note 7, third 8, its
        // PR 9. Four of them show.
        app.pr_list.select(Some(0));
        let wheel = |app: &mut App, kind| {
            app.handle(mouse(kind, 8, 3)).unwrap();
            app.pr_list.selected()
        };
        assert_eq!(wheel(&mut app, MouseEventKind::ScrollDown), Some(3));
        assert_eq!(wheel(&mut app, MouseEventKind::ScrollDown), Some(6));
        // Past the note, which is its header's.
        assert_eq!(wheel(&mut app, MouseEventKind::ScrollDown), Some(9));
        assert_eq!(
            wheel(&mut app, MouseEventKind::ScrollDown),
            Some(9),
            "no wrap"
        );
        assert_eq!(wheel(&mut app, MouseEventKind::ScrollUp), Some(5));
        assert_eq!(wheel(&mut app, MouseEventKind::ScrollUp), Some(2));
        assert_eq!(
            wheel(&mut app, MouseEventKind::ScrollUp),
            Some(0),
            "no wrap"
        );
        // Over the details it scrolls them, not the list.
        app.details_rect = Some(ratatui::layout::Rect::new(34, 0, 40, 6));
        app.handle(mouse(MouseEventKind::ScrollDown, 40, 3))
            .unwrap();
        assert_eq!(app.pr_list.selected(), Some(0));

        // The Worktrees list keeps the wheel to itself, as before.
        app.on_key(key(KeyCode::Char('1')));
        let before = app.list.selected();
        app.handle(mouse(MouseEventKind::ScrollDown, 8, 3)).unwrap();
        assert_eq!(app.list.selected(), before);
    }

    #[test]
    fn a_click_on_a_pr_row_below_a_header_with_a_note_selects_it() {
        let (mut app, _rx) = prs_app();
        app.sidebar_rect = Some(ratatui::layout::Rect::new(4, 0, 30, 20));
        read_all(
            &mut app,
            vec![
                ("/nonexistent/repo", RepoPrs::NoForge),
                ("/nonexistent/other", listed(vec![pull(7, "x")])),
            ],
        );
        // Lines: repo and its note (0-1), other (2), its PR (3), third (4-5).
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), 8, 4))
            .unwrap();
        assert_eq!(app.selected_pr_row(), Some(PrRow::Pr(1, 0)));
    }

    #[test]
    fn release_under_a_popup_ends_the_drag() {
        let (mut app, _id, _rx) = focused_app();
        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 80, 24));
        app.shown_session().unwrap().lock().process(b"hello world");
        let left = MouseButton::Left;
        app.handle(mouse(MouseEventKind::Down(left), 30, 1))
            .unwrap();
        app.handle(mouse(MouseEventKind::Drag(left), 34, 1))
            .unwrap();
        app.mode = Mode::Help;
        app.handle(mouse(MouseEventKind::Drag(left), 40, 1))
            .unwrap();
        app.handle(mouse(MouseEventKind::Up(left), 40, 1)).unwrap();
        let sel = app.selection.unwrap();
        assert!(!sel.dragging);
        assert_eq!(sel.head, (0, 4), "drags under the popup are ignored");
        assert_eq!(app.clipboard_out, vec![base64(b"hello").into_bytes()]);
    }

    #[test]
    fn exited_banner_row_is_not_selectable() {
        let (mut app, id, _rx) = focused_app();
        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 80, 24));
        assert_eq!(app.pane_position(200, 200), Some((id, (23, 79))));
        assert_eq!(app.pane_position(0, 0), Some((id, (0, 0))));
        app.shown_session_mut().unwrap().state = State::Exited(exit(0, None));
        assert_eq!(app.pane_position(200, 200), Some((id, (22, 79))));

        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 80, 1));
        assert_eq!(app.pane_position(40, 1), None, "only the banner");
        app.pane_rect = Some(ratatui::layout::Rect::new(30, 1, 0, 0));
        assert_eq!(app.pane_position(30, 1), None);
    }

    #[test]
    fn bell_as_a_background_turn_ends_gives_way_to_done() {
        use crate::pane::SETTLE;
        let (mut app, _id, _rx) = focused_app();
        let (other, _rx2) = add_fake(&mut app, Path::new(ROOT));
        let root = PathBuf::from(ROOT);
        let s = app.sessions.get_mut(&root).unwrap();
        s.lock().process(b"esc to interrupt");
        app.on_pty(PtyEvent::Output(other));

        // The bell comes with the frame that ends the turn, before it
        // has settled.
        let s = app.sessions.get_mut(&root).unwrap();
        s.lock().process(b"\x1b[2K\r> \x07");
        app.on_pty(PtyEvent::Output(other));
        assert!(app.sessions[&root].attention);
        app.settle_sessions(Instant::now() + SETTLE);
        let s = &app.sessions[&root];
        assert!(s.unseen && !s.attention, "✓ rather than !");
    }

    // --- Hooks and notifications ---

    use crate::hook::HookKind;
    use crate::pane::{ASK_GRACE, HOOK_GRACE};

    fn hook(app: &mut App, session: SessionId, kind: HookKind, detail: &str) {
        app.on_hook(HookEvent {
            session,
            kind,
            detail: detail.into(),
        });
    }

    /// Show `bytes` on a cleared screen of the session at `path`, observed
    /// at `at`.
    fn show_at(app: &mut App, path: &Path, bytes: &[u8], at: Instant) {
        let s = app.sessions.get_mut(path).unwrap();
        s.lock().process(b"\x1b[H\x1b[2J");
        s.lock().process(bytes);
        s.observe(at);
    }

    /// `focused_app` (pane on `a`) plus a background session at ROOT whose
    /// hooks are live, mid-turn with a busy screen; OSC 777 notifications.
    fn background_turn() -> (App, SessionId, PathBuf, Instant) {
        let (mut app, _id, _rx) = focused_app();
        app.notifier.method = Method::Osc777;
        let root = PathBuf::from(ROOT);
        let (other, _rx2) = add_fake(&mut app, &root);
        hook(&mut app, other, HookKind::SessionStart, "");
        hook(&mut app, other, HookKind::Prompt, "");
        let t = Instant::now();
        show_at(&mut app, &root, b"esc to interrupt", t);
        app.settle_sessions(t);
        assert!(app.sessions[&root].working());
        (app, other, root, t)
    }

    fn text(bytes: Option<Vec<u8>>) -> String {
        String::from_utf8(bytes.unwrap_or_default()).unwrap()
    }

    #[test]
    fn hook_done_notifies_after_screen_agrees() {
        let (mut app, other, root, _) = background_turn();
        hook(&mut app, other, HookKind::Stop, "");
        assert!(app.status.text.contains("is done"), "{}", app.status.text);
        assert!(app.sessions[&root].unseen);
        assert_eq!(app.take_notification(Instant::now()), None, "screen busy");

        let t = Instant::now();
        show_at(&mut app, &root, b"> ", t);
        app.settle_sessions(t + SETTLE);
        let sent = text(app.take_notification(t + SETTLE));
        assert_eq!(sent, "\x1b]777;notify;Claude · repo;Finished its turn\x07");
        assert_eq!(app.take_notification(t + SETTLE * 2), None, "once");
    }

    #[test]
    fn a_finished_turn_re_reads_git() {
        let (mut app, other, _, _) = background_turn();
        app.reload = true;
        assert!(!app.reloading);
        hook(&mut app, other, HookKind::Stop, "");
        assert!(app.reloading, "the +N and icons catch up with the turn");
    }

    #[test]
    fn unconfirmed_stop_sends_nothing() {
        let (mut app, other, root, _) = background_turn();
        let t = Instant::now();
        show_at(&mut app, &root, b"> ", t);
        hook(&mut app, other, HookKind::Stop, "");
        assert_eq!(app.take_notification(t), None);
        // Claude carries on.
        let t1 = t + SETTLE / 4;
        show_at(&mut app, &root, b"esc to interrupt", t1);
        app.settle_sessions(t1 + SETTLE);
        assert!(app.sessions[&root].working());
        for at in [t1 + SETTLE, t + HOOK_GRACE, t + HOOK_GRACE * 2] {
            app.settle_sessions(at);
            assert_eq!(app.take_notification(at), None);
        }
    }

    #[test]
    fn ask_with_busy_screen_no_needs_you() {
        let (mut app, other, root, _) = background_turn();
        hook(&mut app, other, HookKind::Ask, "Bash");
        let t = Instant::now();
        assert!(app.sessions[&root].attention);
        // The spinner stops for a moment, then comes back well after.
        show_at(&mut app, &root, b"> ", t + Duration::from_millis(10));
        let busy = t + ASK_GRACE + Duration::from_millis(1);
        show_at(&mut app, &root, b"esc to interrupt", busy);
        app.settle_sessions(busy);
        assert_eq!(app.take_notification(t + notify::HOLD), None);
        assert!(!app.sessions[&root].attention);
        assert!(app.sessions[&root].working());

        // Unchallenged, it's sent after HOLD, naming the tool.
        hook(&mut app, other, HookKind::Ask, "Bash");
        let t = Instant::now();
        assert_eq!(app.take_notification(t), None, "held");
        let sent = text(app.take_notification(t + notify::HOLD));
        assert_eq!(
            sent,
            "\x1b]777;notify;Claude · repo;Needs you: permission for Bash\x07"
        );
    }

    #[test]
    fn arrow_keys_during_ask_keep_waiting() {
        let (mut app, id, _rx) = focused_app();
        hook(&mut app, id, HookKind::SessionStart, "");
        hook(&mut app, id, HookKind::Ask, "");
        let t = Instant::now();
        assert_eq!(app.shown_session().unwrap().activity, Activity::Waiting);
        app.on_key(key(KeyCode::Down));
        app.settle_sessions(t + SETTLE * 2);
        assert_eq!(app.shown_session().unwrap().activity, Activity::Waiting);
        app.on_key(key(KeyCode::Esc));
        let t = Instant::now();
        app.settle_sessions(t + SETTLE);
        assert_eq!(app.shown_session().unwrap().activity, Activity::Idle);
    }

    #[test]
    fn counts_as_answer_keys() {
        for k in [
            key(KeyCode::Esc),
            key(KeyCode::Enter),
            key(KeyCode::Char('1')),
            ctrl('c'),
        ] {
            assert!(counts_as_answer(&k), "{k:?}");
        }
        for k in [
            key(KeyCode::Down),
            key(KeyCode::Tab),
            key(KeyCode::PageUp),
            key(KeyCode::Char('y')),
            alt('1'),
            ctrl('1'),
        ] {
            assert!(!counts_as_answer(&k), "{k:?}");
        }
    }

    #[test]
    fn shown_session_not_notified_while_window_focused() {
        let (mut app, id, _rx) = focused_app();
        app.notifier.method = Method::Osc777;
        let path = wt_a();
        let turn = |app: &mut App| {
            hook(app, id, HookKind::Prompt, "");
            let t = Instant::now();
            show_at(app, &path, b"esc to interrupt", t);
            app.settle_sessions(t + SETTLE);
            show_at(app, &path, b"> ", t + SETTLE);
            hook(app, id, HookKind::Stop, "");
            let t = Instant::now().max(t + SETTLE);
            app.settle_sessions(t + SETTLE);
            app.take_notification(t + SETTLE)
        };
        hook(&mut app, id, HookKind::SessionStart, "");
        assert_eq!(turn(&mut app), None, "watched");

        app.handle(AppEvent::Term(Event::FocusLost)).unwrap();
        assert!(!app.window_focused);
        let sent = text(turn(&mut app));
        assert_eq!(
            sent,
            "\x1b]777;notify;Claude · a;Finished its turn · repo\x07"
        );
        assert!(app.shown_session().unwrap().unseen);
    }

    #[test]
    fn window_focus_forwarded_only_from_pane() {
        let (mut app, _id, rx) = focused_app();
        app.shown_session().unwrap().lock().process(b"\x1b[?1004h");
        app.handle(AppEvent::Term(Event::FocusLost)).unwrap();
        assert_eq!(sent(&rx), b"\x1b[O");
        app.handle(AppEvent::Term(Event::FocusGained)).unwrap();
        assert_eq!(sent(&rx), b"\x1b[I");

        app.set_focus(Focus::Sidebar);
        sent(&rx);
        app.handle(AppEvent::Term(Event::FocusLost)).unwrap();
        app.handle(AppEvent::Term(Event::FocusGained)).unwrap();
        assert_eq!(sent(&rx), b"");
    }

    #[test]
    fn focus_gained_clears_badge_and_pending() {
        let (mut app, id, _rx) = focused_app();
        app.notifier.method = Method::Osc777;
        app.handle(AppEvent::Term(Event::FocusLost)).unwrap();
        hook(&mut app, id, HookKind::SessionStart, "");
        hook(&mut app, id, HookKind::Prompt, "");
        hook(&mut app, id, HookKind::Stop, "");
        let s = app.shown_session().unwrap();
        assert!(s.unseen);
        assert!(app.notifier.next_deadline().is_some());
        app.shown_session_mut().unwrap().attention = true;

        app.handle(AppEvent::Term(Event::FocusGained)).unwrap();
        let s = app.shown_session().unwrap();
        assert!(!s.unseen && !s.attention);
        assert_eq!(app.notifier.next_deadline(), None);
    }

    #[test]
    fn paste_answers_hook_ask() {
        let (mut app, id, _rx) = focused_app();
        hook(&mut app, id, HookKind::SessionStart, "");
        hook(&mut app, id, HookKind::Ask, "");
        app.on_paste("2");
        let t = Instant::now();
        app.settle_sessions(t + SETTLE);
        assert_eq!(app.shown_session().unwrap().activity, Activity::Idle);
    }

    #[test]
    fn queued_note_dropped_once_visible() {
        let (mut app, _id, _rx) = focused_app();
        app.notifier.method = Method::Osc777;
        app.set_focus(Focus::Sidebar);
        let root = PathBuf::from(ROOT);
        let (other, _rx2) = add_fake(&mut app, &root);
        hook(&mut app, other, HookKind::SessionStart, "");
        hook(&mut app, other, HookKind::Ask, "");
        let t = Instant::now();
        assert!(app.notifier.next_deadline().is_some());
        // Selected in the sidebar, with the window focused, before it's due.
        app.list.select(Some(0));
        assert_eq!(app.focus, Focus::Sidebar);
        assert_eq!(app.take_notification(t + notify::HOLD), None);
        assert_eq!(app.notifier.next_deadline(), None, "dropped, not held");
    }

    #[test]
    fn bell_counts_while_window_unfocused() {
        let (mut app, id, _rx) = focused_app();
        app.notifier.method = Method::Osc777;
        app.shown_session().unwrap().lock().process(b"\x07");
        app.on_pty(PtyEvent::Output(id));
        assert!(!app.shown_session().unwrap().attention, "watched");
        assert_eq!(app.notifier.next_deadline(), None);

        app.handle(AppEvent::Term(Event::FocusLost)).unwrap();
        app.shown_session().unwrap().lock().process(b"\x07");
        app.on_pty(PtyEvent::Output(id));
        assert!(app.shown_session().unwrap().attention);
        let t = Instant::now();
        let sent = text(app.take_notification(t + SETTLE + notify::HOLD));
        assert_eq!(sent, "\x1b]777;notify;Claude · a;Needs you · repo\x07");
    }

    #[test]
    fn unknown_hook_session_ignored() {
        let (mut app, id, _rx) = focused_app();
        hook(&mut app, id + 100, HookKind::Prompt, "");
        let s = app.shown_session().unwrap();
        assert!(!s.working());
        assert!(!s.hooks_live());
    }

    #[test]
    fn bell_superseded_by_done() {
        let (mut app, _id, _rx) = focused_app();
        app.notifier.method = Method::Osc777;
        let root = PathBuf::from(ROOT);
        let (other, _rx2) = add_fake(&mut app, &root);
        app.sessions[&root].lock().process(b"esc to interrupt");
        app.on_pty(PtyEvent::Output(other));
        let s = app.sessions.get_mut(&root).unwrap();
        s.lock().process(b"\x1b[2K\r> \x07");
        app.on_pty(PtyEvent::Output(other));
        let t = Instant::now();
        assert!(app.notifier.next_deadline().is_some(), "the bell's note");
        app.settle_sessions(t + SETTLE);
        let sent = text(app.take_notification(t + SETTLE + notify::HOLD));
        assert_eq!(sent, "\x1b]777;notify;Claude · repo;Finished its turn\x07");

        // With hooks live a bell never notifies.
        hook(&mut app, other, HookKind::SessionStart, "");
        // (The ✓ alone would swallow the bell.)
        app.sessions.get_mut(&root).unwrap().unseen = false;
        app.sessions[&root].lock().process(b"\x07");
        app.on_pty(PtyEvent::Output(other));
        assert!(app.sessions[&root].attention);
        assert_eq!(app.notifier.next_deadline(), None);
    }

    #[test]
    fn prompt_hook_cancels_pending_done() {
        let (mut app, other, root, _) = background_turn();
        hook(&mut app, other, HookKind::Stop, "");
        assert!(app.notifier.next_deadline().is_some());
        hook(&mut app, other, HookKind::Prompt, "");
        assert_eq!(app.notifier.next_deadline(), None);
        assert!(app.sessions[&root].working());
    }

    #[test]
    fn start_pane_passes_hook_target() {
        type Targets = std::sync::Arc<std::sync::Mutex<Vec<Option<HookTarget>>>>;
        let record = |app: &mut App| {
            let targets = Targets::default();
            let seen = targets.clone();
            app.spawner = Box::new(move |id, path, _, _, _, hooks| {
                seen.lock().unwrap().push(hooks.cloned());
                Ok(PaneSession::fake(id, path.to_path_buf()).0)
            });
            targets
        };
        let mut app = pane_app();
        let targets = record(&mut app);
        app.start_pane(wt_a(), Session::Resume, false);
        assert_eq!(targets.lock().unwrap().as_slice(), &[None]);

        let mut app = pane_app();
        let targets = record(&mut app);
        app.set_hooks(PathBuf::from("/bin/mp"), PathBuf::from("/t/hooks.sock"));
        app.start_pane(wt_a(), Session::Resume, false);
        let id = app.sessions[&wt_a()].id;
        assert_eq!(
            targets.lock().unwrap().as_slice(),
            &[Some(HookTarget {
                exe: PathBuf::from("/bin/mp"),
                sock: PathBuf::from("/t/hooks.sock"),
                id,
            })]
        );
    }

    #[test]
    fn spinner_frame_is_time_based() {
        let (mut app, id, _rx) = focused_app();
        app.started = Instant::now() - Duration::from_millis(1050);
        for _ in 0..50 {
            app.on_pty(PtyEvent::Output(id));
        }
        assert_eq!(app.spinner_frame(), 10, "10 frames a second, events or not");
    }

    /// A repo's root and its main worktree share a path; a reload keeps
    /// the kind of row that was selected.
    #[test]
    fn reload_keeps_row_kind() {
        let tmp = TempDir::new("rowkind");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let (mut app, _rx) = git_app(&root);
        for row in [0, 1, 2] {
            app.list.select(Some(row));
            app.apply_loaded(load_all(vec![root.clone()]));
            assert_eq!(app.list.selected(), Some(row));
        }
        // Row 2 (`a`) gone: the selection stays in range.
        let a = tmp.path().join("wts/a");
        run_git(&root, &["worktree", "remove", a.to_str().unwrap()]);
        app.apply_loaded(load_all(vec![root.clone()]));
        assert_eq!(app.list.selected(), Some(1));
    }

    // --- Background reloads ---

    use crate::testutil::{TempDir, fake_script, git as run_git, repo_with_worktrees};

    #[test]
    fn failed_creation_leaves_no_branch_behind() {
        let tmp = TempDir::new("createfail");
        let root = repo_with_worktrees(tmp.path(), &[]);
        use std::os::unix::fs::PermissionsExt;
        // A parent folder git can't make the worktree in, though it
        // makes the branch first.
        let wts = tmp.path().join("wts");
        std::fs::create_dir(&wts).unwrap();
        std::fs::set_permissions(&wts, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = create_named(&root, "p", "fail", |n| wts.join(n), drop);
        std::fs::set_permissions(&wts, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.is_err());
        assert!(!git::branch_exists(&root, "fail"));
    }

    #[test]
    fn silent_hook_failure_still_says_something() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("hooksilent");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let hook = root.join(".git/hooks/post-checkout");
        std::fs::write(
            &hook,
            "#!/bin/sh\nprintf '\\033[31mred\\033[0m\\tdone\\n' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wts = tmp.path().join("wts");
        let (_, warning) = create_named(&root, "p", "colour", |n| wts.join(n), drop).unwrap();
        assert_eq!(warning.as_deref(), Some("red done"), "no escape codes");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        let (_, warning) = create_named(&root, "p", "quiet", |n| wts.join(n), drop).unwrap();
        assert_eq!(
            warning.as_deref(),
            Some("git exited with code 1 and said nothing more")
        );
    }

    #[test]
    fn worktree_made_despite_a_failing_hook_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("hookfail");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let hook = root.join(".git/hooks/post-checkout");
        std::fs::write(&hook, "#!/bin/sh\necho went wrong >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wts = tmp.path().join("wts");
        let (path, warning) =
            create_named(&root, "break it", "break", |n| wts.join(n), drop).unwrap();
        assert!(path.ends_with("break"));
        assert_eq!(
            warning.as_deref(),
            Some("went wrong"),
            "without git's progress"
        );
        assert_eq!(
            git::branch_description(&root, "break").as_deref(),
            Some("break it")
        );
    }

    /// An app over a real repository, reloading through `rx`.
    fn git_app(root: &Path) -> (App, Receiver<AppEvent>) {
        let mut app = App::with_repos(vec![Repo::load(root.to_path_buf())]);
        app.open_in_window = false;
        app.reload = true;
        let (tx, rx) = mpsc::channel();
        app.events = tx;
        (app, rx)
    }

    fn next_reload(rx: &Receiver<AppEvent>) -> Loaded {
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(AppEvent::Reload(l)) => return l,
                Ok(_) => {}
                Err(_) => panic!("no reload arrived"),
            }
        }
    }

    /// Wait for the background PR/MR read to report.
    fn next_prs(rx: &Receiver<AppEvent>) -> PrsRead {
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(AppEvent::Prs(read)) => return read,
                Ok(_) => {}
                Err(_) => panic!("no PR/MR read arrived"),
            }
        }
    }

    fn pull(number: u64, source: &str) -> PullRequest {
        PullRequest {
            number,
            title: format!("PR {number}"),
            draft: false,
            author: "ana".into(),
            source: source.into(),
            target: "main".into(),
            fork: None,
            review: None,
            updated: String::new(),
            url: String::new(),
            description: String::new(),
            forge: forge::Forge::GitHub,
        }
    }

    /// A read that found `results`.
    fn read_all(app: &mut App, results: Vec<(&str, RepoPrs)>) {
        for (root, result) in results {
            app.on_prs(PrsRead {
                root: PathBuf::from(root),
                result,
            });
        }
    }

    /// A GitHub list of `prs`.
    fn listed(prs: Vec<PullRequest>) -> RepoPrs {
        RepoPrs::Prs {
            forge: forge::Forge::GitHub,
            prs,
            more: false,
        }
    }

    #[test]
    fn a_read_puts_each_repos_prs_under_its_header() {
        let (mut app, _rx) = prs_app();
        app.pr_list.select(Some(4));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(2)));
        read_all(
            &mut app,
            vec![
                (
                    "/nonexistent/repo",
                    listed(vec![pull(1, "x"), pull(2, "y")]),
                ),
                ("/nonexistent/other", RepoPrs::Failed("boom".into())),
                ("/nonexistent/third", RepoPrs::NoForge),
            ],
        );
        assert_eq!(
            app.pr_rows,
            [
                PrRow::Repo(0),
                PrRow::Pr(0, 0),
                PrRow::Pr(0, 1),
                PrRow::Repo(1),
                PrRow::Note(1),
                PrRow::Repo(2),
                PrRow::Note(2)
            ]
        );
        assert_eq!(app.pr(0, 1).map(|p| p.number), Some(2));
        assert_eq!(app.pr_note(1).as_deref(), Some("boom"));
        assert_eq!(app.pr_note(2).as_deref(), Some("no GitHub/GitLab remote"));
        assert_eq!(app.pr_note(0), None);
        // Still on `third`, whose row moved down.
        assert_eq!(app.pr_list.selected(), Some(5));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(2)));
    }

    #[test]
    fn a_read_ignores_paths_no_longer_tracked() {
        let (mut app, _rx) = prs_app();
        read_all(
            &mut app,
            vec![
                ("/nonexistent/gone", listed(vec![pull(9, "g")])),
                ("/nonexistent/repo", listed(vec![pull(1, "x")])),
            ],
        );
        assert_eq!(
            app.pr_rows,
            [
                PrRow::Repo(0),
                PrRow::Pr(0, 0),
                PrRow::Repo(1),
                PrRow::Note(1),
                PrRow::Repo(2),
                PrRow::Note(2)
            ]
        );
        assert_eq!(app.pr(0, 0).map(|p| p.number), Some(1));
        assert!(!app.prs.contains_key(Path::new("/nonexistent/gone")));
    }

    #[test]
    fn a_selected_pr_that_closes_leaves_the_selection_in_its_repository() {
        let (mut app, _rx) = prs_app();
        let repo = |numbers: &[u64]| {
            let prs = numbers.iter().map(|&n| pull(n, "x")).collect();
            vec![("/nonexistent/repo", listed(prs))]
        };
        let on = |app: &App| {
            let Some(PrRow::Pr(r, p)) = app.selected_pr_row() else {
                return None;
            };
            app.pr(r, p).map(|pr| pr.number)
        };
        read_all(&mut app, repo(&[1, 2, 3, 4, 5]));
        app.pr_list.select(Some(4));
        assert_eq!(on(&app), Some(4));
        // #4 closes: the one now in its place.
        read_all(&mut app, repo(&[1, 2, 3, 5]));
        assert_eq!(on(&app), Some(5));
        // #5 and the rest after it close: the last one left.
        read_all(&mut app, repo(&[1, 2]));
        assert_eq!(on(&app), Some(2));
        // All close: the header, not the next repository.
        read_all(&mut app, repo(&[]));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Repo(0)));
    }

    #[test]
    fn the_selection_stays_on_its_pr_when_the_list_changes() {
        let (mut app, _rx) = prs_app();
        let repo = |prs: Vec<PullRequest>| vec![("/nonexistent/repo", listed(prs))];
        read_all(&mut app, repo(vec![pull(1, "x"), pull(2, "y")]));
        app.pr_list.select(Some(2));
        assert_eq!(app.selected_pr_row(), Some(PrRow::Pr(0, 1)));
        // #3 appears above #2.
        read_all(
            &mut app,
            repo(vec![pull(3, "z"), pull(1, "x"), pull(2, "y")]),
        );
        assert_eq!(app.selected_pr_row(), Some(PrRow::Pr(0, 2)));
        assert_eq!(app.pr(0, 2).map(|p| p.number), Some(2));
    }

    #[test]
    fn reads_start_one_at_a_time_and_a_request_during_one_queues_one_more() {
        let tmp = TempDir::new("prs-queue");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let (mut app, rx) = git_app(&root);
        app.request_pr_read();
        assert!(app.pr_reading() && !app.pr_read_again);
        app.request_pr_read();
        app.request_pr_read();
        assert!(app.pr_reading() && app.pr_read_again, "one at a time");
        // The first lands: the queued one starts, once.
        let first = next_prs(&rx);
        app.on_prs(first);
        assert!(
            app.pr_reading() && !app.pr_read_again,
            "the queued read started"
        );
        let second = next_prs(&rx);
        app.on_prs(second);
        assert!(!app.pr_reading() && !app.pr_read_again);
    }

    #[test]
    fn the_old_rows_stay_until_the_new_read_arrives() {
        let tmp = TempDir::new("prs-old");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let (mut app, rx) = git_app(&root);
        app.on_prs(PrsRead {
            root: root.clone(),
            result: listed(vec![pull(1, "x")]),
        });
        let rows = app.pr_rows.clone();
        assert_eq!(rows, [PrRow::Repo(0), PrRow::Pr(0, 0)]);
        app.request_pr_read();
        assert!(app.pr_reading());
        assert_eq!(app.pr_rows, rows, "nothing cleared while it runs");
        assert_eq!(app.pr(0, 0).map(|p| p.number), Some(1));
        // The result (no `origin` here) replaces them.
        app.on_prs(next_prs(&rx));
        assert_eq!(app.pr_rows, [PrRow::Repo(0), PrRow::Note(0)]);
        assert_eq!(app.pr_note(0).as_deref(), Some("no GitHub/GitLab remote"));
    }

    #[test]
    fn reading_prs_stays_up_until_they_are_in_and_counts_failures() {
        let (mut app, _rx) = prs_app();
        app.reload = true;
        app.events = mpsc::channel().0;
        app.on_key(key(KeyCode::Char('r')));
        let late = Instant::now() + STATUS_FOR * 5;
        assert_eq!(
            app.shown_status(late),
            Some((READING_PRS, false)),
            "up past the status lifetime"
        );
        // A second `r` meanwhile queues a round, announced the same way.
        app.on_key(key(KeyCode::Char('r')));
        let roots: Vec<PathBuf> = app.repos.iter().map(|r| r.root.clone()).collect();
        let read = |root: &PathBuf, failed| PrsRead {
            root: root.clone(),
            result: if failed {
                RepoPrs::Failed("HTTP 401".into())
            } else {
                RepoPrs::NoForge
            },
        };
        for root in &roots {
            app.on_prs(read(root, true));
        }
        assert!(app.pr_reading(), "the queued round runs");
        assert_eq!(app.status.text, READING_PRS);
        assert_eq!(app.shown_status(late), Some((READING_PRS, false)));
        for (i, root) in roots.iter().enumerate() {
            app.on_prs(read(root, i == 0));
        }
        assert!(!app.pr_reading());
        assert_eq!(app.status.text, "PRs/MRs read · 1 repository failed");
        assert_eq!(app.shown_status(late), None, "which fades as ever");
    }

    #[test]
    fn a_hint_during_a_read_gives_way_to_it_and_the_read_still_says_it_is_in() {
        let (mut app, _rx) = prs_app();
        app.reload = true;
        app.events = mpsc::channel().0;
        app.on_key(key(KeyCode::Char('r')));
        app.on_key(key(KeyCode::Char('n')));
        let hint = format!("n {WORKTREES_KEY}");
        let now = Instant::now();
        assert_eq!(app.shown_status(now), Some((hint.as_str(), false)));
        // Once the hint fades, the read is what the bar says again.
        let late = now + STATUS_FOR * 2;
        assert_eq!(app.shown_status(late), Some((READING_PRS, false)));
        let roots: Vec<PathBuf> = app.repos.iter().map(|r| r.root.clone()).collect();
        for root in roots {
            app.on_prs(PrsRead {
                root,
                result: RepoPrs::NoForge,
            });
        }
        assert_eq!(app.status.text, "PRs/MRs read");
        // A read nobody asked for with `r` (showing the panel) says nothing.
        app.info("");
        app.request_pr_read();
        assert_eq!(app.shown_status(late), None);
        let roots: Vec<PathBuf> = app.repos.iter().map(|r| r.root.clone()).collect();
        for root in roots {
            app.on_prs(PrsRead {
                root,
                result: RepoPrs::NoForge,
            });
        }
        assert_eq!(app.status.text, "");
    }

    #[test]
    fn r_on_the_prs_panel_without_repositories_says_how_to_add_one() {
        let mut app = App::with_repos(vec![]);
        app.reload = true;
        app.on_key(key(KeyCode::Char('2')));
        app.on_key(key(KeyCode::Char('r')));
        assert_eq!(app.status.text, NO_REPOS);
        assert!(!app.pr_reading());
    }

    #[test]
    fn showing_the_panel_refreshing_it_and_adding_a_repo_each_read_prs() {
        let tmp = TempDir::new("prs-start");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let (mut app, rx) = git_app(&root);
        // On the Worktrees panel, `r` reads git only.
        app.on_key(key(KeyCode::Char('r')));
        assert!(app.reloading && !app.pr_reading());

        app.on_key(key(KeyCode::Char('2')));
        assert!(app.pr_reading(), "showing the panel reads");
        app.on_prs(next_prs(&rx));
        assert!(!app.pr_reading());

        app.on_key(key(KeyCode::Char('r')));
        assert!(app.pr_reading(), "r on the panel reads");
        // It says so until the PR/MR read is in, not when git's is.
        assert_eq!(app.status.text, READING_PRS);
        app.on_reload(load_all(vec![root.clone()]));
        assert_eq!(app.status.text, READING_PRS);
        while app.pr_reading() || app.reloading {
            let ev = rx.recv_timeout(Duration::from_secs(10)).expect("no read");
            app.handle(ev).unwrap();
        }
        assert_eq!(app.status.text, "PRs/MRs read");

        let other = TempDir::new("prs-start-other");
        let other_root = repo_with_worktrees(other.path(), &[]);
        app.add_repo(other_root.to_str().unwrap()).unwrap();
        assert!(app.pr_reading(), "a new repo is read, not left loading");
        while app.pr_reading() {
            app.on_prs(next_prs(&rx));
        }
        assert_eq!(
            app.pr_rows,
            [
                PrRow::Repo(0),
                PrRow::Note(0),
                PrRow::Repo(1),
                PrRow::Note(1)
            ]
        );
        assert_eq!(app.pr_note(1).as_deref(), Some("no GitHub/GitLab remote"));
    }

    /// Wait for git to finish a removal, and handle its result.
    fn finish_removal(app: &mut App, rx: &Receiver<AppEvent>) {
        assert!(matches!(
            app.mode,
            Mode::ConfirmRemove { removing: true, .. }
        ));
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(ev @ AppEvent::Removed { .. }) => {
                    app.handle(ev).unwrap();
                    return;
                }
                Ok(_) => {}
                Err(_) => panic!("no removal result arrived"),
            }
        }
    }

    fn names(app: &App) -> Vec<String> {
        app.repos[0].worktrees.iter().map(|w| w.name()).collect()
    }

    #[test]
    fn worktree_being_created_stays_out_of_the_sidebar() {
        let tmp = TempDir::new("creating");
        let root = repo_with_worktrees(tmp.path(), &["a", "b"]);
        let (mut app, _rx) = git_app(&root);
        let b = std::fs::canonicalize(tmp.path().join("wts/b")).unwrap();
        *app.creating_at.lock().unwrap() = Some(b);
        app.apply_loaded(load_all(vec![root.clone()]));
        assert_eq!(names(&app), ["repo", "a"]);
        *app.creating_at.lock().unwrap() = None;
        app.apply_loaded(load_all(vec![root]));
        assert_eq!(names(&app), ["repo", "a", "b"]);
    }

    #[test]
    fn session_of_a_worktree_removed_outside_is_stopped() {
        let tmp = TempDir::new("orphan");
        let root = repo_with_worktrees(tmp.path(), &["a", "b"]);
        let (mut app, _rx) = git_app(&root);
        let a = app.repos[0].worktrees[1].path.clone();
        let b = app.repos[0].worktrees[2].path.clone();
        add_fake(&mut app, &a);
        add_fake(&mut app, &b);
        app.select_path(&a);
        app.set_focus(Focus::Pane);
        run_git(&root, &["worktree", "remove", a.to_str().unwrap()]);
        app.apply_loaded(load_all(vec![root.clone()]));
        assert_eq!(app.focus, Focus::Sidebar, "not on to b's Claude");
        assert_eq!(app.sessions[&a].state, State::Stopping);
        assert!(app.sessions[&a].close_on_exit);
        assert_eq!(app.sessions[&b].state, State::Running, "b untouched");
        assert_eq!(
            app.status.text,
            "a was removed outside meat-proxy · Claude stopped"
        );

        // Its folder gone but git still listing it: still reachable.
        std::fs::remove_dir_all(&b).unwrap();
        app.apply_loaded(load_all(vec![root]));
        assert!(app.repos[0].worktrees[1].prunable);
        assert_eq!(app.sessions[&b].state, State::Running);
        app.select_path(&b);
        assert!(app.shown_session().is_some());
    }

    #[test]
    fn reload_runs_in_background_and_coalesces() {
        let tmp = TempDir::new("reload");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let (mut app, rx) = git_app(&root);
        app.request_reload();
        app.request_reload();
        assert!(app.reloading && app.reload_again, "one at a time");
        // Changed after the first reload started: the second one sees it.
        let late = tmp.path().join("wts/late");
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "late",
                late.to_str().unwrap(),
            ],
        );
        app.on_reload(next_reload(&rx));
        assert!(app.reloading, "the queued reload started");
        app.on_reload(next_reload(&rx));
        assert!(!app.reloading && !app.reload_again);
        assert_eq!(names(&app), ["repo", "a", "late"]);
        assert_eq!(app.rows.len(), 4);
    }

    #[test]
    fn stale_reload_is_dropped() {
        let tmp = TempDir::new("stale");
        let root = repo_with_worktrees(tmp.path(), &["a", "b"]);
        let (mut app, rx) = git_app(&root);
        let stale = load_all(vec![root.clone()]);
        // Removed here after that read started.
        app.list.select(Some(3));
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('y')));
        finish_removal(&mut app, &rx);
        assert_eq!(names(&app), ["repo", "a"]);
        app.apply_loaded(stale);
        assert_eq!(names(&app), ["repo", "a"], "stale read ignored");
    }

    #[test]
    fn focus_out_does_not_run_git_inline() {
        let tmp = TempDir::new("focusout");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let (mut app, rx) = git_app(&root);
        let (_, _in) = add_fake(&mut app, &root);
        app.list.select(Some(1));
        app.set_focus(Focus::Pane);
        let wt = tmp.path().join("wts/new");
        run_git(
            &root,
            &["worktree", "add", "-q", "-b", "new", wt.to_str().unwrap()],
        );
        app.set_focus(Focus::Sidebar);
        assert_eq!(names(&app), ["repo"], "not reloaded inline");
        app.on_reload(next_reload(&rx));
        assert_eq!(names(&app), ["repo", "new"]);
    }

    // --- The remove popup across reloads ---

    fn screen(app: &mut App) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let mut t = Terminal::new(TestBackend::new(100, 24)).unwrap();
        t.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = t.backend().buffer();
        (0..24)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn removing_a_detached_worktree_mentions_no_branch() {
        let tmp = TempDir::new("detached");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let d = tmp.path().join("wts/d");
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                d.to_str().unwrap(),
                "HEAD",
            ],
        );
        let (mut app, _rx) = git_app(&root);
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.mode, Mode::ConfirmRemove { .. }));
        let shown = screen(&mut app);
        assert!(shown.contains("Remove worktree d?"), "{shown}");
        assert!(!shown.contains("Branch"), "{shown}");
        let path = app.selected_path().unwrap();
        app.after_remove(&path, Ok(()));
        assert_eq!(app.status.text, "Removed d");
    }

    #[test]
    fn detached_commits_on_no_branch_need_f_to_remove() {
        let tmp = TempDir::new("unkept");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let d = tmp.path().join("wts/d");
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                d.to_str().unwrap(),
                "HEAD",
            ],
        );
        run_git(&d, &["commit", "-q", "--allow-empty", "-m", "only here"]);
        let (mut app, _rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let shown = screen(&mut app);
        assert!(
            shown.contains("is on no branch: its commits will be lost"),
            "{shown}"
        );
        assert!(shown.contains("f lose its commits & remove"), "{shown}");
        app.on_key(key(KeyCode::Char('y')));
        let Mode::ConfirmRemove { error, .. } = &app.mode else {
            panic!("y doesn't remove it")
        };
        assert_eq!(
            error.as_deref(),
            Some("Removing it loses work: press f if you mean to.")
        );
        assert!(d.exists());
    }

    #[test]
    fn a_reflex_y_on_a_popup_that_needs_f_explains_at_once() {
        let tmp = TempDir::new("soony");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("dirt.txt"), "x").unwrap();
        let (mut app, _rx) = git_app(&root);
        app.confirm_guard = Duration::from_secs(3600);
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        assert!(screen(&mut app).contains("y says why"));
        // y removes nothing here, so the guard doesn't hold it back.
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.too_soon, None);
        let Mode::ConfirmRemove { error, .. } = &app.mode else {
            panic!("y doesn't close it")
        };
        assert_eq!(
            error.as_deref(),
            Some("Removing it loses work: press f if you mean to.")
        );
        // f still waits out the guard.
        app.on_key(key(KeyCode::Char('f')));
        assert_eq!(app.too_soon, Some('f'));
        assert!(a.exists());
    }

    #[test]
    fn changes_made_while_the_popup_was_open_show_once_git_refuses() {
        let tmp = TempDir::new("latedirt");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        let (mut app, rx) = git_app(&root);
        app.list.select(Some(2));
        let path = app.selected_path().unwrap();
        app.on_key(key(KeyCode::Char('d')));
        app.handle(AppEvent::Reload(next_reload(&rx))).unwrap();
        assert!(screen(&mut app).contains("y remove"));
        std::fs::write(a.join("dirt.txt"), "x").unwrap();
        let result = git::remove_worktree(&root, &path, None);
        app.after_remove(&path, result);
        app.handle(AppEvent::Reload(next_reload(&rx))).unwrap();
        let shown = screen(&mut app);
        assert!(
            shown.contains("uncommitted changes (1 file) will be lost"),
            "{shown}"
        );
        assert!(shown.contains("f discard changes & remove"), "{shown}");
        assert!(!shown.contains("y remove"), "{shown}");
    }

    #[test]
    fn a_missing_detached_worktrees_commits_on_no_branch_need_f() {
        let tmp = TempDir::new("missingunkept");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let d = tmp.path().join("wts/d");
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                d.to_str().unwrap(),
                "HEAD",
            ],
        );
        run_git(&d, &["commit", "-q", "--allow-empty", "-m", "only here"]);
        std::fs::remove_dir_all(&d).unwrap();
        let (mut app, _rx) = git_app(&root);
        let wt = &app.repos[0].worktrees[1];
        assert!(wt.prunable && wt.unkept);
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let shown = screen(&mut app);
        assert!(
            shown.contains("is on no branch: its commits will be lost"),
            "{shown}"
        );
        assert!(shown.contains("f lose its commits & clean up"), "{shown}");
        assert!(!shown.contains("y clean up"), "{shown}");
        // Git is asked without force all the same: refused.
        let path = app.selected_path().unwrap();
        let result = git::remove_worktree(&root, &path, None);
        assert!(result.unwrap_err().downcast_ref::<git::Unkept>().is_some());
        let losing = app.repos[0].worktrees[1].losing();
        git::remove_worktree(&root, &path, Some(losing)).unwrap();
    }

    #[test]
    fn a_locked_worktree_without_its_folder_is_missing_and_cleaned_up_with_f() {
        let tmp = TempDir::new("lockedgone");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        run_git(&root, &["worktree", "lock", a.to_str().unwrap()]);
        std::fs::remove_dir_all(&a).unwrap();
        let (mut app, _rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        let wt = &app.repos[0].worktrees[1];
        assert!(wt.prunable, "missing, though git doesn't say prunable");
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let shown = screen(&mut app);
        assert!(shown.contains("Clean up a?"), "{shown}");
        assert!(
            shown.contains("It's locked, so only f will clean it up."),
            "{shown}"
        );
        assert!(shown.contains("f clean up though locked"), "{shown}");
        app.on_key(key(KeyCode::Char('y')));
        let Mode::ConfirmRemove {
            error, removing, ..
        } = &app.mode
        else {
            panic!()
        };
        assert!(!removing, "y doesn't run git");
        assert_eq!(
            error.as_deref(),
            Some("It's locked: press f to clean it up anyway.")
        );
    }

    #[test]
    fn a_removal_git_leaves_half_done_says_the_folder_is_left() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("halfdone");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        // An ignored folder git can't delete.
        std::fs::write(root.join(".git/info/exclude"), "ro/\n").unwrap();
        let ro = a.join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::write(ro.join("f"), "1").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (mut app, rx) = git_app(&root);
        app.list.select(Some(2));
        let path = app.selected_path().unwrap();
        app.on_key(key(KeyCode::Char('d')));
        app.handle(AppEvent::Reload(next_reload(&rx))).unwrap();
        let result = git::remove_worktree(&root, &path, None);
        app.after_remove(&path, result);
        app.handle(AppEvent::Reload(next_reload(&rx))).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.status.is_error);
        assert!(
            app.status
                .text
                .starts_with("Removed a from git, but its folder is left: "),
            "{}",
            app.status.text
        );
    }

    #[test]
    fn f_loses_only_what_the_popup_listed() {
        let tmp = TempDir::new("fconsent");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let d = tmp.path().join("wts/d");
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                d.to_str().unwrap(),
                "HEAD",
            ],
        );
        run_git(&root, &["worktree", "lock", d.to_str().unwrap()]);
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        let path = app.selected_path().unwrap();
        app.on_key(key(KeyCode::Char('d')));
        app.handle(AppEvent::Reload(next_reload(&rx))).unwrap();
        assert!(screen(&mut app).contains("f remove though locked"));
        // Its Claude commits and leaves a file while the popup is open.
        run_git(&d, &["commit", "-q", "--allow-empty", "-m", "late"]);
        std::fs::write(d.join("new.txt"), "x").unwrap();
        let only_the_lock = git::Losing::default();
        let result = git::remove_worktree(&root, &path, Some(only_the_lock));
        assert!(result.unwrap_err().downcast_ref::<git::Unkept>().is_some());
        let head = String::from_utf8(
            std::process::Command::new("git")
                .args(["-C", d.to_str().unwrap(), "rev-parse", "--short=8", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let that_commit = git::Losing {
            head: Some(head.trim().to_string()),
            ..Default::default()
        };
        let result = git::remove_worktree(&root, &path, Some(that_commit.clone()));
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .downcast_ref::<git::NewChanges>()
                .is_some()
        );
        assert!(d.exists(), "nothing unlisted was lost");
        // The popup catches up, and lists both.
        app.after_remove(&path, result);
        app.handle(AppEvent::Reload(next_reload(&rx))).unwrap();
        let shown = screen(&mut app);
        assert!(
            shown.contains("f discard changes and commits & remove"),
            "{shown}"
        );
        // Then yet another commit, and another file: what it lists now
        // doesn't cover them either.
        let listed = app.repos[0].worktrees[1].losing();
        run_git(&d, &["commit", "-q", "--allow-empty", "-m", "later"]);
        let result = git::remove_worktree(&root, &path, Some(listed.clone()));
        assert!(result.unwrap_err().downcast_ref::<git::Unkept>().is_some());
        run_git(&d, &["reset", "-q", "--soft", "HEAD~1"]);
        std::fs::write(d.join("newer.txt"), "x").unwrap();
        let result = git::remove_worktree(&root, &path, Some(listed.clone()));
        assert!(
            result
                .unwrap_err()
                .downcast_ref::<git::NewChanges>()
                .is_some()
        );
        std::fs::remove_file(d.join("newer.txt")).unwrap();
        // As listed, f removes it.
        app.on_key(key(KeyCode::Char('f')));
        assert!(matches!(
            app.mode,
            Mode::ConfirmRemove { removing: true, .. }
        ));
    }

    #[test]
    fn staging_or_deleting_a_listed_file_is_nothing_new_for_f() {
        let tmp = TempDir::new("fstaged");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("new.txt"), "x").unwrap();
        std::fs::create_dir(a.join("out")).unwrap();
        std::fs::write(a.join("out/1"), "x").unwrap();
        // A name git would quote.
        std::fs::create_dir(a.join("my dir")).unwrap();
        std::fs::write(a.join("my dir/1"), "x").unwrap();
        let (app, _rx) = git_app(&root);
        let wt = &app.repos[0].worktrees[1];
        assert_eq!(
            wt.changed,
            Some(3),
            "an untracked folder counts once, as in git"
        );
        assert_eq!(wt.changes_text(), "1 file and 2 untracked folders");
        let listed = wt.losing();
        // Its Claude stages some, and adds to an untracked folder.
        run_git(&a, &["add", "new.txt", "my dir/1"]);
        std::fs::write(a.join("out/2"), "x").unwrap();
        git::remove_worktree(&root, &wt.path, Some(listed)).unwrap();
        assert!(!a.exists());
    }

    #[test]
    fn a_popup_that_changes_while_open_waits_again() {
        let tmp = TempDir::new("popchange");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("one.txt"), "x").unwrap();
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::from_millis(300);
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        std::thread::sleep(Duration::from_millis(350));
        // Claude's turn ends having added a file; the re-read lands.
        std::fs::write(a.join("two.txt"), "x").unwrap();
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert!(screen(&mut app).contains("changed since it opened"));
        app.on_key(key(KeyCode::Char('f')));
        assert!(a.exists(), "f meant for 1 file mustn't take 2");
        assert_eq!(app.too_soon, Some('f'));
    }

    #[test]
    fn the_popups_own_first_read_is_no_change() {
        let tmp = TempDir::new("popfirst");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("one.txt"), "x").unwrap();
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::from_millis(300);
        // Edited in an editor since the last read.
        std::fs::write(a.join("two.txt"), "x").unwrap();
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        std::thread::sleep(Duration::from_millis(350));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        let s = screen(&mut app);
        assert!(s.contains("(2 files)"), "{s}");
        assert!(!s.contains("changed since"), "it only caught up: {s}");
        // Still, a key meant for the stale count waits, and says so.
        app.on_key(key(KeyCode::Char('f')));
        assert!(a.exists());
        assert_eq!(app.too_soon, Some('f'));
    }

    #[test]
    fn a_key_held_back_stays_noted_when_the_popup_catches_up() {
        let tmp = TempDir::new("popnote");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("one.txt"), "x").unwrap();
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::from_secs(5);
        std::fs::write(a.join("two.txt"), "x").unwrap();
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('f')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert!(screen(&mut app).contains("came just as this opened"));
    }

    #[test]
    fn a_held_key_the_catch_up_takes_away_isnt_invited_again() {
        let tmp = TempDir::new("popkeys");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("one.txt"), "x").unwrap();
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::from_secs(5);
        // Deleted outside since the last read: f is no longer offered.
        std::fs::remove_file(a.join("one.txt")).unwrap();
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('f')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        let s = screen(&mut app);
        assert!(!s.contains("press it again"), "{s}");
        assert!(s.contains("y remove"), "{s}");
    }

    #[test]
    fn a_refused_ys_reason_goes_once_it_no_longer_holds() {
        let tmp = TempDir::new("popwhy");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        std::fs::write(a.join("one.txt"), "x").unwrap();
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        app.on_key(key(KeyCode::Char('y')));
        assert!(screen(&mut app).contains("loses work"));
        // Its changes go before a background read lands.
        std::fs::remove_file(a.join("one.txt")).unwrap();
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        let s = screen(&mut app);
        assert!(!s.contains("loses work"), "{s}");
        assert!(s.contains("changed since it opened"), "{s}");
    }

    #[test]
    fn git_forgetting_a_worktree_under_our_explanation_isnt_our_removal() {
        let tmp = TempDir::new("popforgot");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        run_git(&root, &["worktree", "lock", a.to_str().unwrap()]);
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        app.on_key(key(KeyCode::Char('y')));
        assert!(screen(&mut app).contains("It's locked: press f"));
        // Git forgets it outside; its folder stays.
        std::fs::remove_dir_all(root.join(".git/worktrees/a")).unwrap();
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.status.text,
            "a was removed from git meanwhile; its folder is still there"
        );
    }

    #[test]
    fn y_after_git_forgot_the_worktree_outside_isnt_our_removal() {
        let tmp = TempDir::new("yforgot");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        std::fs::remove_dir_all(root.join(".git/worktrees/a")).unwrap();
        app.on_key(key(KeyCode::Char('y')));
        finish_removal(&mut app, &rx);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.status.text,
            "a was removed from git meanwhile; its folder is still there"
        );
    }

    #[test]
    fn a_refusal_then_an_outside_forget_isnt_our_removal() {
        let tmp = TempDir::new("refforgot");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        let (mut app, rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        app.on_key(key(KeyCode::Char('d')));
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        std::fs::write(a.join("new.txt"), "x").unwrap();
        app.on_key(key(KeyCode::Char('y')));
        finish_removal(&mut app, &rx);
        assert!(screen(&mut app).contains("It has new uncommitted changes."));
        // The refusal's own re-read lands; then git forgets it outside.
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        std::fs::remove_dir_all(root.join(".git/worktrees/a")).unwrap();
        app.request_reload();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert_eq!(
            app.status.text,
            "a was removed from git meanwhile; its folder is still there"
        );
    }

    #[test]
    fn a_half_done_removal_with_a_session_says_so_and_stops_it() {
        let tmp = TempDir::new("halfsess");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        let (mut app, rx) = git_app(&root);
        add_fake(&mut app, &a);
        app.after_remove(&a, Err(git::HalfDone("failed to delete".into()).into()));
        assert_eq!(app.sessions[&a].state, State::Stopping);
        assert_eq!(
            app.status.text,
            "Removed a from git and stopped its Claude, but its folder is left: failed to delete"
        );
        // Git's re-read, which no longer lists it, says nothing over it.
        std::fs::remove_dir_all(root.join(".git/worktrees/a")).unwrap();
        let _ = app.handle(AppEvent::Reload(next_reload(&rx)));
        assert!(
            app.status.text.starts_with("Removed a from git"),
            "{}",
            app.status.text
        );
    }

    #[test]
    fn f_removes_a_locked_worktree() {
        let tmp = TempDir::new("locked");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let a = tmp.path().join("wts/a");
        run_git(&root, &["worktree", "lock", a.to_str().unwrap()]);
        let (app, _rx) = git_app(&root);
        let (r, w) = app.find_worktree(&a.canonicalize().unwrap()).unwrap();
        assert_eq!(
            app.repos[r].worktrees[w].force_action(),
            "remove though locked"
        );
        assert!(
            git::remove_worktree(&root, &a, None).is_err(),
            "y is refused"
        );
        git::remove_worktree(&root, &a, Some(git::Losing::default())).unwrap();
        assert!(!a.exists());
    }

    #[test]
    fn commits_made_since_the_last_read_still_stop_a_plain_removal() {
        let tmp = TempDir::new("latecommit");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let d = tmp.path().join("wts/d");
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                d.to_str().unwrap(),
                "HEAD",
            ],
        );
        let (mut app, _rx) = git_app(&root);
        app.confirm_guard = Duration::ZERO;
        app.list.select(Some(2));
        let path = app.selected_path().unwrap();
        // Its Claude commits after the last read: the popup offers y.
        run_git(&d, &["commit", "-q", "--allow-empty", "-m", "late"]);
        app.on_key(key(KeyCode::Char('d')));
        assert!(screen(&mut app).contains("y remove"));
        // Git is asked to remove it without force: refused, nothing lost.
        let result = git::remove_worktree(&root, &path, None);
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .downcast_ref::<git::Unkept>()
                .is_some()
        );
        assert!(d.exists());
        app.after_remove(&path, result);
        let Mode::ConfirmRemove { error, .. } = &app.mode else {
            panic!()
        };
        assert_eq!(
            error.as_deref(),
            Some("It has new commits on no branch."),
            "it never warned of a HEAD on no branch"
        );
        let shown = screen(&mut app);
        assert!(
            shown.contains("is on no branch: its commits will be lost"),
            "{shown}"
        );
        assert!(shown.contains("f lose its commits & remove"), "{shown}");
        assert!(!shown.contains("y remove"), "{shown}");
        // With f, losing what the popup lists, it goes.
        let losing = app.repos[0].worktrees[1].losing();
        git::remove_worktree(&root, &path, Some(losing)).unwrap();
        assert!(!d.exists());
    }

    /// Rows: 0 repo, 1 main, 2 a, 3 b, 4 c. Opens the remove popup on
    /// `row`, then removes `a` behind the app's back and reloads.
    fn popup_then_external_remove(row: usize) -> (TempDir, App, Receiver<AppEvent>) {
        let tmp = TempDir::new("popup");
        let root = repo_with_worktrees(tmp.path(), &["a", "b", "c"]);
        let (mut app, rx) = git_app(&root);
        app.list.select(Some(row));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.mode, Mode::ConfirmRemove { .. }));
        let a = tmp.path().join("wts/a");
        run_git(&root, &["worktree", "remove", a.to_str().unwrap()]);
        app.apply_loaded(load_all(vec![root]));
        assert_eq!(names(&app), ["repo", "b", "c"]);
        (tmp, app, rx)
    }

    #[test]
    fn remove_popup_keeps_its_target_across_reload() {
        let (tmp, mut app, rx) = popup_then_external_remove(3);
        assert!(screen(&mut app).contains("Remove worktree b?"));
        app.on_key(key(KeyCode::Char('y')));
        assert!(screen(&mut app).contains("Removing worktree b…"));
        finish_removal(&mut app, &rx);
        assert_eq!(app.status.text, "Removed b · branch kept");
        assert!(!tmp.path().join("wts/b").exists());
        assert!(tmp.path().join("wts/c").exists(), "c untouched");
        assert_eq!(names(&app), ["repo", "c"]);
    }

    #[test]
    fn remove_popup_on_last_row_survives_reload() {
        let (tmp, mut app, rx) = popup_then_external_remove(4);
        assert!(screen(&mut app).contains("Remove worktree c?"), "no panic");
        app.on_key(key(KeyCode::Char('y')));
        finish_removal(&mut app, &rx);
        assert_eq!(app.status.text, "Removed c · branch kept");
        assert!(tmp.path().join("wts/b").exists(), "b untouched");
    }

    #[test]
    fn remove_popup_closes_when_target_goes() {
        let (_tmp, mut app, _rx) = popup_then_external_remove(2);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "a was removed meanwhile");
        screen(&mut app);

        // Gone without a reload in between: the key cancels, nothing else.
        let mut app = pane_app();
        app.list.select(Some(3));
        app.on_key(key(KeyCode::Char('d')));
        app.repos[0].worktrees.remove(2);
        app.rebuild_rows();
        screen(&mut app);
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "b was removed meanwhile");
    }

    // --- Actions applied per key ---

    type Spawned = std::sync::Arc<std::sync::Mutex<Vec<(PathBuf, Receiver<Vec<u8>>)>>>;

    /// Make `start_pane` start fakes; what each is sent arrives on the
    /// receiver recorded with its path.
    fn fake_spawns(app: &mut App) -> Spawned {
        let spawned = Spawned::default();
        let record = spawned.clone();
        app.spawner = Box::new(move |id, path, _, _, _, _| {
            let (s, rx) = PaneSession::fake(id, path.to_path_buf());
            record.lock().unwrap().push((path.to_path_buf(), rx));
            Ok(s)
        });
        spawned
    }

    /// Feed `text` as one burst of key events, as main does.
    fn burst(app: &mut App, text: &str) -> bool {
        text.chars().any(|c| {
            let code = if c == '\r' {
                KeyCode::Enter
            } else {
                KeyCode::Char(c)
            };
            app.handle(AppEvent::Term(Event::Key(key(code)))).unwrap()
        })
    }

    #[test]
    fn keys_after_starting_enter_go_to_claude() {
        let mut app = pane_app();
        let spawned = fake_spawns(&mut app);
        app.list.select(Some(2));
        assert!(!burst(&mut app, "\rhello"));
        assert_eq!(app.focus, Focus::Pane);
        assert_eq!(app.list.selected(), Some(2), "no sidebar navigation");
        let spawned = spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1, "one Claude, no Ghostty window");
        assert_eq!(spawned[0].0, wt_a());
        assert_eq!(sent(&spawned[0].1), b"hello");
    }

    #[test]
    fn restarting_clears_the_error_about_how_it_ended() {
        let mut app = pane_app();
        let spawned = fake_spawns(&mut app);
        app.list.select(Some(2));
        burst(&mut app, "\r");
        assert_eq!(app.focus, Focus::Pane);
        let id = app.sessions[&wt_a()].id;
        app.on_pty(PtyEvent::Exited(id, exit(0, Some("Killed"))));
        assert!(app.status.is_error);
        // ⏎ in the pane restarts it.
        burst(&mut app, "\r");
        assert_eq!(spawned.lock().unwrap().len(), 2, "restarted");
        assert_eq!(app.status.text, "");

        // So does a clean exit's message, restarted from the sidebar.
        let id = app.sessions[&wt_a()].id;
        app.on_pty(PtyEvent::Exited(id, exit(0, None)));
        assert_eq!(app.focus, Focus::Sidebar);
        assert_eq!(app.status.text, "Claude in a exited");
        burst(&mut app, "\r");
        assert_eq!(spawned.lock().unwrap().len(), 3, "restarted");
        assert_eq!(app.status.text, "");
        app.set_focus(Focus::Pane);

        // An error about another session stays.
        let id = app.sessions[&wt_a()].id;
        app.on_pty(PtyEvent::Exited(id, exit(0, Some("Killed"))));
        app.session_error(Path::new("/nonexistent/repo.worktrees/b"), "b failed");
        burst(&mut app, "\r");
        assert_eq!(spawned.lock().unwrap().len(), 4, "restarted");
        assert_eq!(app.status.text, "b failed");
    }

    #[test]
    fn q_after_starting_enter_does_not_quit() {
        let mut app = pane_app();
        let spawned = fake_spawns(&mut app);
        app.list.select(Some(3));
        assert!(!burst(&mut app, "\rqd"), "q went to Claude");
        assert!(matches!(app.mode, Mode::Normal), "d opened no popup");
        assert_eq!(sent(&spawned.lock().unwrap()[0].1), b"qd");
    }

    #[test]
    fn start_pane_while_prs_are_shown_starts_unfocused_with_its_badge() {
        let mut app = pane_app();
        fake_spawns(&mut app);
        app.panel = Panel::Prs;
        app.start_pane(wt_a(), Session::Resume, true);
        assert_eq!(app.focus, Focus::Sidebar);
        assert!(app.sessions[&wt_a()].attention);
    }

    #[test]
    fn start_pane_keeps_focus_valid() {
        // A popup is open.
        let mut app = pane_app();
        fake_spawns(&mut app);
        app.list.select(Some(2));
        app.mode = Mode::Help;
        app.start_pane(wt_a(), Session::Resume, true);
        assert_eq!(app.focus, Focus::Sidebar);

        // No row has the session's path (a path spelled differently from
        // git's): it runs, but the keyboard stays on the sidebar.
        let mut app = pane_app();
        fake_spawns(&mut app);
        app.list.select(Some(0));
        app.start_pane(PathBuf::from("/elsewhere/x"), Session::Resume, true);
        assert!(app.sessions.contains_key(Path::new("/elsewhere/x")));
        assert_eq!(app.focus, Focus::Sidebar);
        burst(&mut app, "G");
        assert_eq!(app.list.selected(), Some(3), "next key not swallowed");
    }

    // --- Creation ---

    #[cfg(unix)]
    #[test]
    fn created_path_matches_git_through_symlink() {
        let tmp = TempDir::new("symlink");
        let root = repo_with_worktrees(tmp.path(), &[]);
        std::fs::create_dir(tmp.path().join("real")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("real"), tmp.path().join("link")).unwrap();
        let link = tmp.path().join("link");
        let announced = std::cell::RefCell::new(None);
        let announce = |p| *announced.borrow_mut() = Some(p);
        let (path, _) = create_named(&root, "zap it", "zap", |n| link.join(n), announce).unwrap();
        assert_eq!(path, tmp.path().join("real/zap"));
        assert_eq!(announced.take(), Some(path.clone()), "as git lists it");
        let listed = git::list_worktrees(&root).unwrap();
        assert!(listed.iter().any(|w| w.path == path), "{listed:?}");

        // So the new row is found and its session shown and focused.
        let (mut app, _rx) = git_app(&root);
        fake_spawns(&mut app);
        app.mark_create_origin();
        app.pending = Some({
            let (tx, rx) = mpsc::channel();
            tx.send(CreateResult {
                root: root.clone(),
                warning: None,
                prompt: "zap it".into(),
                result: Ok(path.clone()),
                loaded: Some(load_all(vec![root.clone()])),
            })
            .unwrap();
            rx
        });
        let action = app.poll();
        app.apply(action);
        assert_eq!(app.selected_target().unwrap(), Some(path));
        assert!(app.shown_session().is_some());
        assert_eq!(app.focus, Focus::Pane);

        // A taken name gets a suffix.
        let (again, _) = create_named(&root, "zap", "zap", |n| link.join(n), drop).unwrap();
        assert_eq!(again, tmp.path().join("real/zap-2"));
    }

    #[test]
    fn confirm_keys_typed_too_soon_are_ignored() {
        let (mut app, _, rx) = focused_app();
        app.confirm_guard = Duration::from_secs(3600);
        // An accidental ⌥X, then "y" typed on for Claude: nothing stops.
        app.on_key(alt('x'));
        assert_eq!(app.too_soon, None);
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(app.mode, Mode::ConfirmStop { .. }), "still asking");
        assert_eq!(app.sessions[&wt_a()].state, State::Running);
        // ...and the popup says why, so the key isn't silently lost.
        assert_eq!(app.too_soon, Some('y'));
        // Any other key cancels at once, and says what was kept.
        app.on_key(key(KeyCode::Char('e')));
        assert_eq!(app.too_soon, None);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "Didn't stop Claude in a");
        assert_eq!(app.focus, Focus::Pane, "back to Claude");
        assert!(rx.try_recv().is_err(), "nothing reached Claude");

        // Once the guard is over, y answers. A new popup starts without
        // the cue.
        app.too_soon = Some('y');
        app.on_key(alt('x'));
        assert_eq!(app.too_soon, None);
        app.confirm_guard = Duration::ZERO;
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.sessions[&wt_a()].state, State::Stopping);
    }

    #[test]
    fn enter_and_ctrl_y_never_confirm() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.list.select(Some(2));
        for k in [key(KeyCode::Enter), ctrl('y')] {
            app.on_key(key(KeyCode::Char('x')));
            app.on_key(k);
            assert!(matches!(app.mode, Mode::Normal));
            assert_eq!(app.sessions[&wt_a()].state, State::Running);
        }
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "Didn't remove a");
    }

    #[test]
    fn quit_popup_counts_what_runs_now() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.on_key(key(KeyCode::Char('q')));
        assert!(screen(&mut app).contains("Quit and stop 1 Claude session?"));
        add_fake(&mut app, Path::new("/nonexistent/repo.worktrees/b"));
        assert!(screen(&mut app).contains("Quit and stop 2 Claude sessions?"));
    }

    #[test]
    fn cancelled_popups_say_what_was_kept() {
        let mut app = pane_app();
        add_fake(&mut app, &wt_a());
        app.on_key(key(KeyCode::Char('q')));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.status.text, "Didn't quit");
        app.list.select(Some(0));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.mode, Mode::ConfirmUntrack { .. }));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.status.text, "Still tracking repo");
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(
            app.status.text,
            "Untracked repo (nothing deleted) · Claude stopped"
        );
        assert!(app.repos.is_empty());
    }

    #[test]
    fn keys_wait_while_git_removes() {
        let mut app = pane_app();
        app.mode = Mode::ConfirmRemove {
            path: wt_a(),
            error: None,
            removing: true,
        };
        assert!(app.animating(), "the popup's spinner turns");
        for k in [
            key(KeyCode::Esc),
            key(KeyCode::Char('y')),
            key(KeyCode::Char('f')),
        ] {
            app.on_key(k);
            assert!(matches!(
                app.mode,
                Mode::ConfirmRemove { removing: true, .. }
            ));
        }
        // A reload that no longer lists it leaves the popup to git's answer.
        app.repos[0].worktrees.remove(1);
        app.apply_loaded(Loaded {
            at: Instant::now(),
            repos: vec![],
        });
        assert!(matches!(
            app.mode,
            Mode::ConfirmRemove { removing: true, .. }
        ));
        app.after_remove(&wt_a(), Ok(()));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status.text, "Removed a · branch kept");
    }

    #[test]
    fn removal_failure_after_popup_closed_goes_to_status() {
        let mut app = pane_app();
        app.mode = Mode::Help;
        app.after_remove(&wt_a(), Err(anyhow::anyhow!("locked")));
        assert!(matches!(app.mode, Mode::Help), "the open popup is kept");
        assert!(app.status.is_error);
        assert_eq!(app.status.text, "Couldn't remove a: locked");
    }
}
