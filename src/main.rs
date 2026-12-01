mod app;
mod claude;
mod config;
mod event;
mod git;
mod keys;
mod naming;
mod pane;
#[cfg(test)]
mod testutil;
mod ui;

use anyhow::Result;
use app::{Action, App, path_name};
use event::AppEvent;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self as term_event, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::crossterm::{cursor, execute};
use ratatui::layout::Rect;
use std::io::{Stdout, Write, stdout};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Longest a frame is held back for synchronized output.
const SYNC_CAP: Duration = Duration::from_millis(50);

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
             Claude runs in the right pane, one session per worktree. Ctrl-\\ moves\n\
             the keyboard between the sidebar and Claude; ? lists the keys.\n\n\
             Env:\n  \
             MEAT_PROXY_LAUNCH=ghostty     Enter opens a Ghostty window instead of the pane\n  \
             MEAT_PROXY_FOCUS_KEY=KEY      sidebar/pane switch: ctrl-\\ (default), ctrl-], ctrl-^,\n                                \
             f1-f12\n  \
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
    let (tx, rx) = mpsc::channel::<AppEvent>();
    app.events = tx.clone();
    // The only reader of terminal input from here on: nothing else may call
    // crossterm's `event::poll`/`read`, `supports_keyboard_enhancement` or
    // `cursor::position`, which share its global event source.
    {
        let tx = tx.clone();
        thread::spawn(move || {
            loop {
                match term_event::read() {
                    Ok(ev) => {
                        if tx.send(AppEvent::Term(ev)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::InputError(e.to_string()));
                        break;
                    }
                }
            }
        });
    }

    loop {
        // Size the sessions before drawing, so no frame shows a stale size.
        // Too small a pane leaves them at their last size.
        let area: Rect = terminal.size()?.into();
        app.pane_size = ui::pane_inner(area)
            .filter(ui::fits)
            .map(|r| (r.height, r.width));
        if let Some((rows, cols)) = app.pane_size {
            for s in app.sessions.values_mut() {
                if s.size != (rows, cols) {
                    s.resize(rows, cols);
                }
            }
        }

        // Hold the frame while the shown session is mid-update
        // (synchronized output), for at most SYNC_CAP.
        let gated = app.sync_gated(SYNC_CAP);
        if !gated {
            terminal.draw(|f| ui::draw(f, app))?;
        }

        // Claude's own copy (OSC 52) goes on to the real terminal.
        for data in app.clipboard_out.drain(..) {
            let out = terminal.backend_mut();
            out.write_all(b"\x1b]52;c;")?;
            out.write_all(&data)?;
            out.write_all(b"\x07")?;
            out.flush()?;
        }

        // Wait for something to happen, then take the whole burst so it
        // costs one frame.
        let timeout = if gated {
            Duration::from_millis(10)
        } else if app.animating() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        };
        let mut events = vec![];
        if let Ok(ev) = rx.recv_timeout(timeout) {
            events.push(ev);
        }
        events.extend(rx.try_iter());

        let mut actions = vec![];
        for ev in events {
            match ev {
                AppEvent::Term(Event::Key(key))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    actions.push(app.on_key(key))
                }
                AppEvent::Term(Event::Paste(text)) => app.on_paste(&text),
                // Resizes need nothing: the next frame uses the new size.
                AppEvent::Term(_) => {}
                AppEvent::Pty(ev) => app.on_pty(ev),
                AppEvent::Reload(loaded) => app.on_reload(loaded),
                AppEvent::InputError(e) => anyhow::bail!("terminal input failed: {e}"),
            }
        }
        actions.push(app.poll());

        for action in actions {
            match action {
                Action::None => {}
                Action::Quit => {
                    shutdown(terminal, app, &rx)?;
                    return Ok(());
                }
                Action::StartPane {
                    path,
                    session,
                    focus,
                } => app.start_pane(path, session, focus, tx.clone()),
                Action::OpenWindow(path, session) => {
                    let name = path_name(&path);
                    let also = app.sessions.get(&path).is_some_and(|s| s.is_running());
                    match claude::open_ghostty_window(&path, &session) {
                        Ok(()) if also => app.info(format!(
                            "Opened Ghostty window · {name} · a pane session is also running here"
                        )),
                        Ok(()) => app.info(format!("Opened Ghostty window · {name}")),
                        Err(e) => app.error(format!("{e:#} · {name}")),
                    }
                }
            }
        }
    }
}

/// Hang up every session and give them up to 1.5 s to exit. Claude saves
/// its transcript as it goes, so `--continue` picks up next time. Closing
/// the PTYs on exit hangs up any that are left.
fn shutdown(terminal: &mut Term, app: &mut App, rx: &mpsc::Receiver<AppEvent>) -> Result<()> {
    let mut waiting: Vec<_> = app
        .sessions
        .values()
        .filter(|s| !matches!(s.state, pane::State::Exited(_)))
        .map(|s| s.id)
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    app.info(format!("Stopping {} Claude session(s)…", waiting.len()));
    terminal.draw(|f| ui::draw(f, app))?;
    for s in app.sessions.values_mut() {
        s.hangup();
    }
    let end = Instant::now() + Duration::from_millis(1500);
    while !waiting.is_empty() {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(AppEvent::Pty(pane::PtyEvent::Exited(id, _))) => waiting.retain(|&w| w != id),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}
