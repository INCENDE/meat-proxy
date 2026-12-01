mod app;
mod claude;
mod config;
#[allow(dead_code)] // TODO(step 4): wired up with the pane
mod event;
mod git;
#[allow(dead_code)] // wired up with the pane
mod keys;
mod naming;
#[allow(dead_code)] // TODO(step 4): wired up with the pane
mod pane;
mod ui;

use anyhow::Result;
use app::{Action, App};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self as term_event, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::crossterm::{cursor, execute};
use std::io::{Stdout, Write, stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Whether `enter` pushed keyboard enhancement flags that `leave` must pop.
static ENHANCED_KEYS: AtomicBool = AtomicBool::new(false);

fn enter() -> Result<()> {
    enable_raw_mode()?;
    execute!(
        stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        cursor::Hide
    )?;
    // The kitty keyboard protocol (Ghostty has it) tells ⇧⏎ apart from ⏎.
    // Only presses are reported, as no REPORT_EVENT_TYPES flag is set.
    if supports_keyboard_enhancement().unwrap_or(false) {
        execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        ENHANCED_KEYS.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn leave() {
    if ENHANCED_KEYS.swap(false, Ordering::SeqCst) {
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        cursor::Show
    );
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
        if matches!(action, Action::None) && term_event::poll(Duration::from_millis(100))? {
            match term_event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => action = app.on_key(key),
                Event::Paste(text) => app.on_paste(&text),
                _ => {}
            }
        }

        match action {
            Action::None => {}
            Action::Quit => return Ok(()),
            Action::RunInline(path, session) => {
                leave();
                // Clear the main screen so Claude starts on a clean slate.
                print!("\x1b[2J\x1b[H");
                stdout().flush()?;
                let failure = match claude::run_inline(&path, &session) {
                    Ok(status) if status.success() => None,
                    Ok(status) => Some(match status.code() {
                        Some(code) => format!("Claude exited with code {code}"),
                        None => "Claude was stopped by a signal".into(),
                    }),
                    Err(e) => Some(format!("{e:#}")),
                };
                // Keep Claude's output on screen until the user has read it.
                if let Some(msg) = &failure {
                    println!("\n{msg} — press Enter to return");
                    wait_for_return();
                }
                enter()?;
                terminal.clear()?;
                app.refresh();
                match failure {
                    None => app.info(format!("Back from Claude · {}", name(&path))),
                    Some(msg) => app.error(format!("{msg} · {}", name(&path))),
                }
            }
            Action::OpenWindow(path, session) => {
                match claude::open_ghostty_window(&path, &session) {
                    Ok(()) => app.info(format!("Opened Ghostty window · {}", name(&path))),
                    Err(e) => app.error(format!("{e:#} · {}", name(&path))),
                }
            }
        }
    }
}

/// Wait for Enter, Esc or Ctrl-C, read in raw mode so Ctrl-C doesn't kill
/// the app.
fn wait_for_return() {
    if enable_raw_mode().is_err() {
        return;
    }
    while let Ok(ev) = term_event::read() {
        if let Event::Key(key) = ev
            && key.kind == KeyEventKind::Press
            && (matches!(key.code, KeyCode::Enter | KeyCode::Esc)
                || key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
        {
            break;
        }
    }
    let _ = disable_raw_mode();
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}
