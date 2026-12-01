mod app;
mod claude;
mod config;
mod git;
mod naming;
mod ui;

use anyhow::Result;
use app::{Action, App};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::crossterm::{cursor, execute};
use std::io::{Stdout, stdout};
use std::path::{Path, PathBuf};
use std::time::Duration;

type Term = Terminal<CrosstermBackend<Stdout>>;

fn enter() -> Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, cursor::Hide)?;
    Ok(())
}

fn leave() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, cursor::Show);
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "meat-proxy — worktree manager for Claude Code\n\n\
             Usage: meat-proxy [REPO_PATH...]\n\n\
             Tracks the git repository you launch it from plus any paths given.\n\
             Repos are remembered in ~/.config/meat-proxy/repos.\n\n\
             Env:\n  \
             MEAT_PROXY_LAUNCH=ghostty     open Claude in a new Ghostty window by default\n  \
             MEAT_PROXY_NAMER=slug         name worktrees locally instead of via `claude -p`\n  \
             MEAT_PROXY_WORKTREE_DIR=DIR   put worktrees in DIR/<repo>/<name>\n                                \
             (default: <repo>/../<repo>.worktrees/<name>)\n  \
             MEAT_PROXY_CLAUDE=PATH        claude binary (default: claude)"
        );
        return Ok(());
    }

    let mut paths = vec![PathBuf::from(".")];
    paths.extend(args.into_iter().map(PathBuf::from));
    let mut app = App::new(paths);

    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave();
        hook(info);
    }));

    enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let res = run(&mut terminal, &mut app);
    leave();
    res
}

fn run(terminal: &mut Term, app: &mut App) -> Result<()> {
    loop {
        terminal.draw(|f| ui::draw(f, app))?;

        let mut action = app.poll();
        if matches!(action, Action::None)
            && event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            action = app.on_key(key);
        }

        match action {
            Action::None => {}
            Action::Quit => return Ok(()),
            Action::RunInline(path, session) => {
                leave();
                // Clear the main screen so Claude starts on a clean slate.
                print!("\x1b[2J\x1b[H");
                let result = claude::run_inline(&path, &session);
                enter()?;
                terminal.clear()?;
                app.refresh();
                match result {
                    Ok(()) => app.info(format!("Back from Claude · {}", name(&path))),
                    Err(e) => app.error(format!("{e:#}")),
                }
            }
            Action::OpenWindow(path, session) => {
                match claude::open_ghostty_window(&path, &session) {
                    Ok(()) => app.info(format!("Opened Ghostty window · {}", name(&path))),
                    Err(e) => app.error(format!("{e:#}")),
                }
            }
        }
    }
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}
