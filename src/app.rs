//! Application state and key handling.

use crate::claude::Session;
use crate::{config, git, naming};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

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

    fn load(root: PathBuf) -> Self {
        match git::list_worktrees(&root) {
            Ok(worktrees) => Repo {
                root,
                worktrees,
                error: None,
            },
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
    NewWorktree { repo: usize, input: String },
    AddRepo { input: String },
    ConfirmRemove { repo: usize, wt: usize },
    Help,
}

/// Lazily computed info for the details pane.
pub struct Details {
    pub changed: Option<usize>,
    pub last_commit: Option<String>,
    pub prompt: Option<String>,
}

pub enum Action {
    None,
    Quit,
    /// Suspend the TUI and run Claude in this terminal.
    RunInline(PathBuf, Session),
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
    pub status: String,
    pub busy: Option<String>,
    pub tick: usize,
    pub open_in_window: bool,
    details: HashMap<PathBuf, Details>,
    pending: Option<Receiver<CreateResult>>,
}

impl App {
    pub fn new(extra: Vec<PathBuf>) -> Self {
        let mut roots: Vec<PathBuf> = config::load_repos();
        let mut status = String::from("Press ? for help");
        for p in extra {
            match git::repo_root(&p) {
                Ok(root) if !roots.contains(&root) => roots.push(root),
                Ok(_) => {}
                Err(e) if p != Path::new(".") => status = format!("{}: {e}", p.display()),
                Err(_) => {}
            }
        }
        let _ = config::save_repos(&roots);
        let mut app = App {
            repos: roots.into_iter().map(Repo::load).collect(),
            rows: vec![],
            list: ListState::default(),
            mode: Mode::Normal,
            status,
            busy: None,
            tick: 0,
            open_in_window: std::env::var("MEAT_PROXY_LAUNCH").is_ok_and(|v| v == "ghostty"),
            details: HashMap::new(),
            pending: None,
        };
        app.rebuild_rows();
        app.list.select((!app.rows.is_empty()).then_some(0));
        app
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
                changed: git::changed_files(&w.path).ok(),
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
            Action::RunInline(path, session)
        }
    }

    /// Poll the background worktree-creation job.
    pub fn poll(&mut self) -> Action {
        self.tick = self.tick.wrapping_add(1);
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
                self.status = format!("Created worktree {name}");
                self.launch(path, Session::New(done.prompt))
            }
            Err(e) => {
                self.status = format!("Error: {e:#}");
                Action::None
            }
        }
    }

    fn start_create(&mut self, repo: usize, prompt: String) {
        let root = self.repos[repo].root.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.busy = Some("Naming worktree & creating it".into());
        std::thread::spawn(move || {
            let result = create_worktree(&root, &prompt);
            let _ = tx.send(CreateResult { prompt, result });
        });
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        match &mut self.mode {
            Mode::Normal => self.on_key_normal(key),
            Mode::Help => {
                self.mode = Mode::Normal;
                Action::None
            }
            Mode::ConfirmRemove { repo, wt } => {
                let (r, w) = (*repo, *wt);
                self.mode = Mode::Normal;
                let force = match key.code {
                    KeyCode::Char('y') => false,
                    KeyCode::Char('Y') => true,
                    _ => {
                        self.status = "Cancelled".into();
                        return Action::None;
                    }
                };
                let root = self.repos[r].root.clone();
                let wt = self.repos[r].worktrees[w].clone();
                match git::remove_worktree(&root, &wt.path, force) {
                    Ok(()) => {
                        self.status = format!(
                            "Removed worktree {} (branch {} kept)",
                            wt.name(),
                            wt.branch.as_deref().unwrap_or("-")
                        );
                        self.refresh();
                    }
                    Err(e) => self.status = format!("{e:#} — press Y to force"),
                }
                Action::None
            }
            Mode::NewWorktree { input, .. } | Mode::AddRepo { input } => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => input.push('\n'),
                    KeyCode::Enter => return self.submit_input(),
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
                    KeyCode::Char(c) => input.push(c),
                    _ => {}
                }
                Action::None
            }
        }
    }

    fn submit_input(&mut self) -> Action {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::NewWorktree { repo, input } => {
                let prompt = input.trim().to_string();
                if prompt.is_empty() {
                    self.status = "Prompt is empty".into();
                } else {
                    self.start_create(repo, prompt);
                }
            }
            Mode::AddRepo { input } => self.add_repo(input.trim()),
            other => self.mode = other,
        }
        Action::None
    }

    fn add_repo(&mut self, input: &str) {
        let path = expand_tilde(input);
        match git::repo_root(&path) {
            Ok(root) => {
                if self.repos.iter().any(|r| r.root == root) {
                    self.status = format!("{} is already tracked", root.display());
                } else {
                    self.repos.push(Repo::load(root.clone()));
                    self.save();
                    self.rebuild_rows();
                    self.status = format!("Added {}", root.display());
                }
                self.select_path(&root);
            }
            Err(e) => self.status = format!("Error: {e:#}"),
        }
    }

    fn save(&mut self) {
        let roots: Vec<PathBuf> = self.repos.iter().map(|r| r.root.clone()).collect();
        if let Err(e) = config::save_repos(&roots) {
            self.status = format!("Could not save repo list: {e}");
        }
    }

    fn on_key_normal(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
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
                self.status = "Refreshed".into();
            }
            KeyCode::Char('a') => {
                self.mode = Mode::AddRepo {
                    input: String::new(),
                }
            }
            KeyCode::Char('w') => {
                self.open_in_window = !self.open_in_window;
                self.status = if self.open_in_window {
                    "Claude will open in a new Ghostty window".into()
                } else {
                    "Claude will run inside this terminal".into()
                };
            }
            KeyCode::Char('n') => {
                if self.pending.is_some() {
                    self.status = "Still creating the previous worktree…".into();
                } else if let Some(repo) = self.selected_repo() {
                    self.mode = Mode::NewWorktree {
                        repo,
                        input: String::new(),
                    };
                } else {
                    self.status = "Add a repository first (a)".into();
                }
            }
            KeyCode::Enter | KeyCode::Char('o') | KeyCode::Char('l') => {
                let path = match self.selected_row() {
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
                    self.status = "Can't remove the main worktree".into()
                }
                Some(Row::Worktree(r, w)) => self.mode = Mode::ConfirmRemove { repo: r, wt: w },
                Some(Row::Repo(r)) => {
                    let repo = self.repos.remove(r);
                    self.save();
                    self.rebuild_rows();
                    self.status = format!("Stopped tracking {} (nothing deleted)", repo.name());
                }
                None => {}
            },
            _ => {}
        }
        Action::None
    }
}

fn expand_tilde(input: &str) -> PathBuf {
    match input.strip_prefix('~') {
        Some(rest) => {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(format!("{home}{rest}"))
        }
        None => PathBuf::from(input),
    }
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
