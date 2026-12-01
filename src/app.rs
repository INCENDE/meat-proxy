//! Application state and key handling.

use crate::claude::Session;
use crate::config::{expand_tilde, tilde};
use crate::{config, git, naming};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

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
                    wt.changed = git::changed_files(&wt.path).ok();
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

/// A line in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Row {
    Repo(usize),
    Worktree(usize, usize),
}

pub enum Mode {
    Normal,
    /// `error` holds why the last submit was refused.
    NewWorktree {
        repo: usize,
        input: String,
        error: Option<String>,
    },
    /// `error` holds why the last path couldn't be added.
    AddRepo {
        input: String,
        error: Option<String>,
    },
    /// `error` holds the reason a previous removal attempt failed.
    ConfirmRemove {
        repo: usize,
        wt: usize,
        error: Option<String>,
    },
    ConfirmUntrack {
        repo: usize,
    },
    Help,
}

/// The message on the status line.
pub struct Status {
    pub text: String,
    pub is_error: bool,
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

struct CreateResult {
    prompt: String,
    result: anyhow::Result<PathBuf>,
}

pub struct App {
    pub repos: Vec<Repo>,
    pub rows: Vec<Row>,
    pub list: ListState,
    pub mode: Mode,
    pub status: Status,
    pub busy: Option<String>,
    pub tick: usize,
    pub open_in_window: bool,
    details: HashMap<PathBuf, Details>,
    pending: Option<Receiver<CreateResult>>,
    /// A freshly created worktree (path, prompt, when), launched once its
    /// "Created …" status has been on screen for a moment.
    created: Option<(PathBuf, String, Instant)>,
    /// `q` was pressed while a worktree was being created.
    quit_armed: bool,
    /// An unsent prompt (cancelled, or whose creation failed), restored on
    /// the next `n`.
    draft: String,
}

impl App {
    pub fn new(extra: Vec<PathBuf>) -> Self {
        let mut roots: Vec<PathBuf> = config::load_repos();
        let mut error = None;
        for p in extra {
            match repo_root(&p) {
                Ok(root) if !roots.contains(&root) => roots.push(root),
                Ok(_) => {}
                Err(e) if p != Path::new(".") => error = Some(e),
                Err(_) => {}
            }
        }
        let _ = config::save_repos(&roots);
        let mut app = Self::with_repos(roots.into_iter().map(Repo::load).collect());
        if let Some(e) = error {
            app.error(e);
        }
        app
    }

    fn with_repos(repos: Vec<Repo>) -> Self {
        let mut app = App {
            repos,
            rows: vec![],
            list: ListState::default(),
            mode: Mode::Normal,
            status: Status {
                text: "Press ? for help".into(),
                is_error: false,
            },
            busy: None,
            tick: 0,
            open_in_window: std::env::var("MEAT_PROXY_LAUNCH").is_ok_and(|v| v == "ghostty"),
            details: HashMap::new(),
            pending: None,
            created: None,
            quit_armed: false,
            draft: String::new(),
        };
        app.rebuild_rows();
        app.list.select((!app.rows.is_empty()).then_some(0));
        app
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.status = Status {
            text: text.into(),
            is_error: false,
        };
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.status = Status {
            text: text.into(),
            is_error: true,
        };
    }

    fn rebuild_rows(&mut self) {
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
    }

    pub fn refresh(&mut self) {
        let selected = self.selected_path();
        for repo in &mut self.repos {
            *repo = Repo::load(repo.root.clone());
        }
        self.details.clear();
        self.rebuild_rows();
        if let Some(p) = selected {
            self.select_path(&p);
        }
    }

    pub fn selected_row(&self) -> Option<Row> {
        self.list.selected().and_then(|i| self.rows.get(i).copied())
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

    fn select_path(&mut self, path: &Path) {
        let idx = self.rows.iter().position(|row| match *row {
            Row::Worktree(r, w) => self.repos[r].worktrees[w].path == path,
            Row::Repo(r) => self.repos[r].root == path,
        });
        if let Some(i) = idx {
            self.list.select(Some(i));
        }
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

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let len = self.rows.len() as isize;
        let cur = self.list.selected().unwrap_or(0) as isize;
        self.list
            .select(Some((cur + delta).rem_euclid(len) as usize));
    }

    /// Jump to the next/previous repository header.
    fn jump_repo(&mut self, forward: bool) {
        let cur = self.list.selected().unwrap_or(0);
        let headers: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r, Row::Repo(_)))
            .map(|(i, _)| i)
            .collect();
        let next = if forward {
            headers.iter().find(|&&i| i > cur).or(headers.first())
        } else {
            headers.iter().rev().find(|&&i| i < cur).or(headers.last())
        };
        if let Some(&i) = next {
            self.list.select(Some(i));
        }
    }

    fn launch(&self, path: PathBuf, session: Session) -> Action {
        if self.open_in_window {
            Action::OpenWindow(path, session)
        } else {
            Action::StartPane {
                path,
                session,
                focus: true,
            }
        }
    }

    /// Poll the background worktree-creation job. Results are only acted on
    /// in Normal mode, so a finished job never interrupts an open popup.
    pub fn poll(&mut self) -> Action {
        self.tick = self.tick.wrapping_add(1);
        if !matches!(self.mode, Mode::Normal) {
            return Action::None;
        }
        if let Some((_, _, at)) = &self.created
            && at.elapsed() >= Duration::from_millis(600)
            && let Some((path, prompt, _)) = self.created.take()
        {
            return self.launch(path, Session::New(prompt));
        }
        let Some(rx) = &self.pending else {
            return Action::None;
        };
        let Ok(done) = rx.try_recv() else {
            return Action::None;
        };
        self.pending = None;
        self.busy = None;
        match done.result {
            Ok(path) => {
                self.refresh();
                self.select_path(&path);
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                self.info(format!("Created {name} · starting Claude…"));
                self.draft.clear();
                self.created = Some((path, done.prompt, Instant::now()));
            }
            Err(e) => {
                self.error(format!("Couldn't create worktree: {e:#}"));
                self.draft = done.prompt;
            }
        }
        Action::None
    }

    fn is_creating(&self) -> bool {
        self.pending.is_some() || self.created.is_some()
    }

    fn start_create(&mut self, repo: usize, prompt: String) {
        let root = self.repos[repo].root.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.busy = Some("Creating".into());
        self.info("");
        std::thread::spawn(move || {
            let result = create_worktree(&root, &prompt);
            let _ = tx.send(CreateResult { prompt, result });
        });
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if key.code == KeyCode::Esc && self.status.is_error {
            self.info("");
        }
        if let Mode::NewWorktree { error, .. } | Mode::AddRepo { error, .. } = &mut self.mode {
            *error = None;
        }
        let multiline = matches!(self.mode, Mode::NewWorktree { .. });
        match &mut self.mode {
            Mode::Normal => return self.on_key_normal(key),
            Mode::Help => self.mode = Mode::Normal,
            Mode::ConfirmRemove { repo, wt, error } => {
                let (r, w) = (*repo, *wt);
                // With uncommitted changes only `f` (discard & remove) is
                // offered; on a clean worktree `f` is a fallback after a
                // failed `y`.
                let dirty = self.repos[r].worktrees[w].is_dirty();
                let failed = error.is_some();
                match key.code {
                    // `y` is the reflex key: explain rather than cancel.
                    KeyCode::Char('y') if dirty => {
                        *error = Some(
                            "It has uncommitted changes. Press f to discard them and remove it."
                                .into(),
                        )
                    }
                    KeyCode::Char('y') => self.remove_worktree(r, w, false),
                    KeyCode::Char('f') if dirty || failed => self.remove_worktree(r, w, true),
                    _ => {
                        self.mode = Mode::Normal;
                        self.info("Cancelled");
                    }
                }
            }
            Mode::ConfirmUntrack { repo } => {
                let r = *repo;
                self.mode = Mode::Normal;
                if key.code == KeyCode::Char('y') {
                    let repo = self.repos.remove(r);
                    self.rebuild_rows();
                    self.info(format!(
                        "Stopped tracking {} (nothing deleted)",
                        repo.name()
                    ));
                    self.save();
                } else {
                    self.info("Cancelled");
                }
            }
            Mode::NewWorktree { input, .. } | Mode::AddRepo { input, .. } => match key.code {
                KeyCode::Esc => {
                    if let Mode::NewWorktree { input, .. } =
                        std::mem::replace(&mut self.mode, Mode::Normal)
                    {
                        self.draft = input;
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
                        input.push('\n');
                    } else if input.ends_with('\\') {
                        input.pop();
                        input.push('\n');
                    } else {
                        self.submit_input();
                    }
                }
                KeyCode::Enter => self.submit_input(),
                KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                    let trimmed = input.trim_end_matches(|c: char| !c.is_whitespace());
                    let keep = trimmed.trim_end().len();
                    input.truncate(if keep == input.len() { 0 } else { keep });
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear()
                }
                KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let keep = input
                        .trim_end()
                        .rfind(char::is_whitespace)
                        .map_or(0, |i| i + 1);
                    input.truncate(keep);
                }
                // Unbound ⌃/⌥ combos must not type their letter. (macOS
                // Option-composed characters arrive without ALT.)
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.push(c)
                }
                _ => {}
            },
        }
        Action::None
    }

    /// Bracketed paste: insert into the open input (the path input is a
    /// single line), ignore everywhere else so pasted text never runs as keys.
    pub fn on_paste(&mut self, text: &str) {
        let text = normalize_newlines(text);
        match &mut self.mode {
            Mode::NewWorktree { input, error, .. } => {
                input.push_str(&text);
                *error = None;
            }
            Mode::AddRepo { input, error } => {
                input.extend(text.chars().filter(|&c| c != '\n'));
                *error = None;
            }
            _ => {}
        }
    }

    /// Remove a worktree. On failure the confirm popup stays open showing
    /// the reason, so the user can force it with `f`.
    fn remove_worktree(&mut self, r: usize, w: usize, force: bool) {
        let root = self.repos[r].root.clone();
        let wt = self.repos[r].worktrees[w].clone();
        match git::remove_worktree(&root, &wt.path, force) {
            Ok(()) => {
                self.mode = Mode::Normal;
                self.info(format!("Removed {} · branch kept", wt.name()));
                self.refresh();
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let error = if msg.contains("contains modified or untracked files") {
                    "Git refused: it has uncommitted changes. Press f to discard them.".into()
                } else {
                    msg.replace(&*wt.path.to_string_lossy(), &wt.name())
                };
                self.mode = Mode::ConfirmRemove {
                    repo: r,
                    wt: w,
                    error: Some(error),
                }
            }
        }
    }

    fn submit_input(&mut self) {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::NewWorktree { repo, input, .. } => {
                let prompt = input.trim().to_string();
                if prompt.is_empty() {
                    self.mode = Mode::NewWorktree {
                        repo,
                        input,
                        error: Some("Type what Claude should work on".into()),
                    };
                } else {
                    self.start_create(repo, prompt);
                }
            }
            Mode::AddRepo { input, .. } => {
                // Keep the dialog open on error so the path can be fixed.
                if let Err(e) = self.add_repo(input.trim()) {
                    self.mode = Mode::AddRepo {
                        input,
                        error: Some(e),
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
        }
        self.select_path(&root);
        Ok(())
    }

    fn save(&mut self) {
        let roots: Vec<PathBuf> = self.repos.iter().map(|r| r.root.clone()).collect();
        if let Err(e) = config::save_repos(&roots) {
            self.error(format!("Could not save repo list: {e}"));
        }
    }

    fn on_key_normal(&mut self, key: KeyEvent) -> Action {
        let quit_armed = std::mem::take(&mut self.quit_armed);
        // Any key dismisses a stale error or the armed-quit warning.
        if self.status.is_error || quit_armed {
            self.info("");
        }
        match key.code {
            KeyCode::Char('q') if quit_armed || !self.is_creating() => return Action::Quit,
            KeyCode::Char('q') => {
                self.quit_armed = true;
                self.info("Press q again to quit");
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('J') | KeyCode::Tab => self.jump_repo(true),
            KeyCode::Char('K') | KeyCode::BackTab => self.jump_repo(false),
            KeyCode::Char('g') | KeyCode::Home => {
                self.list.select((!self.rows.is_empty()).then_some(0))
            }
            KeyCode::Char('G') | KeyCode::End => self.list.select(self.rows.len().checked_sub(1)),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('r') => {
                self.refresh();
                self.info("Refreshed");
            }
            KeyCode::Char('a') => {
                self.mode = Mode::AddRepo {
                    input: String::new(),
                    error: None,
                }
            }
            KeyCode::Char('w') => {
                self.open_in_window = !self.open_in_window;
                self.info(if self.open_in_window {
                    "Claude will open in a new Ghostty window"
                } else {
                    "Claude will run inside this terminal"
                });
            }
            KeyCode::Char('n') => {
                if self.is_creating() {
                    self.info("Still creating the previous worktree…");
                } else if let Some(repo) = self.selected_repo() {
                    self.mode = Mode::NewWorktree {
                        repo,
                        input: std::mem::take(&mut self.draft),
                        error: None,
                    };
                } else {
                    self.info("Add a repository first (a)");
                }
            }
            KeyCode::Enter | KeyCode::Char('o') | KeyCode::Char('l') => {
                let path = match self.selected_row() {
                    Some(Row::Worktree(r, w)) if self.repos[r].worktrees[w].prunable => {
                        self.error("Folder is missing — press d to clean up");
                        return Action::None;
                    }
                    Some(Row::Worktree(r, w)) => self.repos[r].worktrees[w].path.clone(),
                    Some(Row::Repo(r)) => self.repos[r].root.clone(),
                    None => return Action::None,
                };
                if key.code == KeyCode::Char('o') {
                    return Action::OpenWindow(path, Session::Resume);
                }
                return self.launch(path, Session::Resume);
            }
            KeyCode::Char('d') => match self.selected_row() {
                Some(Row::Worktree(r, w)) if self.repos[r].worktrees[w].is_main => {
                    self.info("Can't remove the main worktree")
                }
                Some(Row::Worktree(r, w)) => {
                    self.mode = Mode::ConfirmRemove {
                        repo: r,
                        wt: w,
                        error: None,
                    }
                }
                Some(Row::Repo(r)) => self.mode = Mode::ConfirmUntrack { repo: r },
                None => {}
            },
            _ => {}
        }
        Action::None
    }
}

/// Turn `\r\n` and lone `\r` (as sent by terminals) into `\n`.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// `git::repo_root` with a plain-language error for paths that aren't repos.
fn repo_root(path: &Path) -> Result<PathBuf, String> {
    if !path.exists() {
        return Err(format!("No such folder: {}", tilde(path)));
    }
    git::repo_root(path).map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("not a git repository") || msg.contains("cannot change to") {
            format!("Not a git repository: {}", tilde(path))
        } else {
            msg
        }
    })
}

/// Runs on a background thread: name the task, then `git worktree add`.
fn create_worktree(root: &Path, prompt: &str) -> anyhow::Result<PathBuf> {
    let base = naming::generate(prompt, root);
    let mut name = base.clone();
    let mut n = 2;
    while git::branch_exists(root, &name) || config::worktree_path(root, &name).exists() {
        name = format!("{base}-{n}");
        n += 1;
    }
    let path = config::worktree_path(root, &name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    git::add_worktree(root, &name, &path)?;
    git::set_branch_description(root, &name, prompt)?;
    Ok(path)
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
            Mode::NewWorktree { input, .. } | Mode::AddRepo { input, .. } => input,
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
            input: String::new(),
            error: None,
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
            input: "/nonexistent/x".into(),
            error: None,
        };
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(input(&app), "/nonexistent/x", "path input stays one line");
        assert!(matches!(
            &app.mode,
            Mode::AddRepo { error: Some(e), .. } if e == "No such folder: /nonexistent/x"
        ));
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
        });
        app.mode = Mode::ConfirmRemove {
            repo: 0,
            wt: 0,
            error: None,
        };
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(
            app.mode,
            Mode::ConfirmRemove { error: Some(_), .. }
        ));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
    }
}
