mod app;
mod claude;
mod config;
mod event;
mod forge;
mod git;
mod hook;
mod input;
mod keys;
mod naming;
mod notify;
mod pane;
#[cfg(test)]
mod testutil;
mod ui;

use anyhow::Result;
use app::{App, Panel};
use event::AppEvent;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self as term_event, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture,
    EnableBracketedPaste, EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, supports_keyboard_enhancement,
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

/// Takes the terminal; says whether it draws scaled text (`scales_text`).
fn enter() -> Result<bool> {
    enable_raw_mode()?;
    execute!(
        stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        // For the wheel (scrolls the Claude pane), dragging (selects and
        // copies its text) and clicks on the sidebar.
        EnableMouseCapture,
        // Whether the window is in the background, for notifications.
        EnableFocusChange,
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
    Ok(scales_text())
}

/// Whether the terminal draws text at twice the size, by the kitty text
/// sizing protocol (OSC 66): kitty does, Ghostty only parses it. Asked as
/// its spec says, on the alternate screen's still blank top line: a space
/// 2 cells wide, then one in a 2x2 block, moves the cursor 2 cells each.
fn scales_text() -> bool {
    let mut out = stdout();
    let mut col = |probe: &[u8]| -> Option<u16> {
        out.write_all(probe).ok()?;
        out.flush().ok()?;
        cursor::position().ok().map(|(x, _)| x)
    };
    let found = (|| {
        let start = col(b"\r")?;
        let wide = col(b"\x1b]66;w=2; \x07")?;
        let scaled = col(b"\x1b]66;s=2; \x07")?;
        Some(wide == start + 2 && scaled == wide + 2)
    })();
    let _ = execute!(stdout(), Clear(ClearType::All));
    found.unwrap_or(false)
}

fn leave() {
    if ENHANCED_KEYS.swap(false, Ordering::SeqCst) {
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        DisableFocusChange,
        LeaveAlternateScreen,
        cursor::Show
    );
}

/// What `--help` prints.
const USAGE: &str = "meat-proxy - worktree manager for Claude Code\n\n\
     Usage: meat-proxy [REPO_PATH...]\n\n\
     Tracks the git repository you launch it from plus any paths given.\n\
     Repos are remembered in ~/.config/meat-proxy/repos.\n\n\
     Claude runs in the right pane, one session per worktree. Ctrl-\\ moves\n\
     the keyboard between the sidebar and Claude; ? lists the keys and icons.\n\
     The rail left of the sidebar picks its panel: 1 Worktrees, 2 PRs/MRs.\n\
     On PRs/MRs, Enter opens the selected PR/MR in the browser, the wheel\n\
     over the list moves through it, PgUp/PgDn and the wheel over the details\n\
     scroll them, and a mark beside the Worktrees icon tells of a hidden\n\
     Claude: ! needs you, ✗ error, ✓ done.\n\n\
     Env:\n  \
     MEAT_PROXY_LAUNCH=ghostty     Enter opens a Ghostty window instead of the pane\n  \
     MEAT_PROXY_FOCUS_KEY=KEY      sidebar/pane switch: ctrl-\\ (default), ctrl-], ctrl-^,\n                                \
     f1-f12\n  \
     MEAT_PROXY_NAMER=slug         name worktrees locally instead of via `claude -p`\n  \
     MEAT_PROXY_WORKTREE_DIR=DIR   put worktrees in DIR/<repo>/<name>\n                                \
     (default: <repo>/../<repo>.worktrees/<name>)\n  \
     MEAT_PROXY_CLAUDE=PATH        claude binary (default: claude)\n  \
     MEAT_PROXY_GH=PATH            gh binary, reads GitHub PRs (default: gh)\n  \
     MEAT_PROXY_GLAB=PATH          glab binary, reads GitLab MRs (default: glab)\n  \
     MEAT_PROXY_NOTIFY=HOW         desktop notifications: auto (default), off, osc777,\n                                \
     osc9, bell\n  \
     MEAT_PROXY_HOOKS=off          read Claude's state from its screen only, without\n                                \
     Claude Code hooks";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Run by a Claude Code hook (see `hook`): before anything that writes
    // files or touches the terminal.
    if args.first().is_some_and(|a| a == "--hook") {
        hook::run_client(&args[1..]);
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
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

    app.scaled_text = enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let res = run(&mut terminal, &mut app);
    leave();
    res
}

fn run(terminal: &mut Term, app: &mut App) -> Result<()> {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    app.events = tx.clone();
    let hooks_on = match hook::hooks_enabled(std::env::var("MEAT_PROXY_HOOKS").ok().as_deref()) {
        Ok(on) => on,
        Err(warning) => {
            app.info(warning);
            true
        }
    };
    // Dropped (removing the socket) when this returns.
    let hooks = hooks_on
        .then(|| hook::HookServer::start(tx.clone()).ok())
        .flatten();
    if let Some(server) = &hooks
        && let Ok(exe) = std::env::current_exe()
        && exe.to_str().is_some()
    {
        app.set_hooks(exe, server.path().to_owned());
    }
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
        // Too small a pane leaves them at their last size. The PRs/MRs panel
        // has no pane: keys and clicks reach no session, and `pane_size`
        // stays the last one shown, so sessions keep their size and a new
        // one starts at it. On the Worktrees panel it follows `pane_rect` as
        // ever: a too-small pane unsets it, so a new session starts at 24x80.
        let area: Rect = terminal.size()?.into();
        app.pane_rect = ui::pane_inner(area)
            .filter(ui::fits)
            .filter(|_| app.panel == Panel::Worktrees);
        let areas = ui::layout(area, app.panel);
        app.set_sidebar_rect(areas.sidebar);
        app.rail_rect = areas.rail;
        app.details_rect = areas.right.filter(|_| app.panel == Panel::Prs);
        if app.panel == Panel::Worktrees {
            app.pane_size = app.pane_rect.map(|r| (r.height, r.width));
        }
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

        // Claude's own copies (OSC 52) and mouse selections go on to the
        // real terminal.
        for data in app.clipboard_out.drain(..) {
            let out = terminal.backend_mut();
            out.write_all(b"\x1b]52;c;")?;
            out.write_all(&data)?;
            out.write_all(b"\x07")?;
            out.flush()?;
        }

        // Desktop notifications, between frames: they change no cells.
        if let Some(bytes) = app.take_notification(Instant::now()) {
            let out = terminal.backend_mut();
            out.write_all(&bytes)?;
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
        // Wake for a held notification.
        let timeout = app.notifier.next_deadline().map_or(timeout, |d| {
            timeout.min(d.saturating_duration_since(Instant::now()))
        });
        let mut events = vec![];
        if let Ok(ev) = rx.recv_timeout(timeout) {
            events.push(ev);
        }
        events.extend(rx.try_iter());

        for ev in events {
            if app.handle(ev)? {
                return shutdown(terminal, app, &rx);
            }
        }
        let action = app.poll();
        if app.apply(action) {
            return shutdown(terminal, app, &rx);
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
    // The Quit popup has been answered.
    app.mode = app::Mode::Normal;
    app.info(format!(
        "Stopping {}…",
        app::count(waiting.len(), "Claude session")
    ));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_names_the_rail_news_as_the_rail_ranks_it() {
        let news = ["! needs you", "✗ error", "✓ done"];
        for (said, mark) in news.iter().zip(ui::RAIL_NEWS) {
            assert!(said.starts_with(mark), "{said}");
        }
        assert!(USAGE.contains(&format!("{}.", news.join(", "))), "{USAGE}");
        // Each sentence ends its own line, none runs on after a `;`.
        assert!(!USAGE.lines().any(|l| l.ends_with(';')), "{USAGE}");
    }
}
