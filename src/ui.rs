//! Rendering.

use crate::app::{App, Focus, Mode, Row, count};
use crate::config::tilde;
use crate::pane::{Activity, Outcome, PaneSession, State};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::path::Path;
use tui_term::widget::{Cursor, PseudoTerminal};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ACCENT: Color = Color::Cyan;

/// The screen's regions. The sidebar is always there; the right side
/// whenever there's room for a border and a cell.
pub struct Areas {
    pub sidebar: Rect,
    pub right: Option<Rect>,
    pub status: Rect,
}

pub fn layout(area: Rect) -> Areas {
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    let w = main.width;
    let sidebar_w = if w >= 80 {
        (w / 4).clamp(24, 34)
    } else {
        (w * 3 / 10).clamp(16, 24).min(w)
    };
    let [sidebar, right] =
        Layout::horizontal([Constraint::Length(sidebar_w), Constraint::Min(0)]).areas(main);
    Areas {
        sidebar,
        right: (right.width >= 3).then_some(right),
        status,
    }
}

/// The terminal area inside the right side's border.
pub fn pane_inner(area: Rect) -> Option<Rect> {
    layout(area).right.map(|r| Block::bordered().inner(r))
}

/// Big enough to run Claude in; smaller panes show a note instead and
/// sessions keep their last size.
pub fn fits(r: &Rect) -> bool {
    r.width >= 20 && r.height >= 3
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let areas = layout(f.area());
    draw_sidebar(f, app, areas.sidebar);
    if let Some(right) = areas.right {
        if app.shown_session().is_some() {
            draw_session(f, app, right);
        } else {
            draw_details(f, app, right);
        }
    }
    draw_status(f, app, areas.status);

    match &app.mode {
        Mode::NewWorktree {
            repo, input, error, ..
        } => {
            let title = format!(" New worktree in {} ", app.repos[*repo].name());
            let hint = &[
                ("⏎", "create"),
                ("⇧⏎", "newline"),
                ("⌃U", "clear"),
                ("esc", "cancel"),
            ];
            draw_input(
                f,
                &title,
                "What should Claude work on?",
                input,
                error.as_deref(),
                hint,
                8,
            );
        }
        Mode::AddRepo { input, error } => {
            let hint = &[("⏎", "add"), ("esc", "cancel")];
            let label = "Path to a git repository:";
            draw_input(
                f,
                " Add repository ",
                label,
                input,
                error.as_deref(),
                hint,
                7,
            );
        }
        Mode::ConfirmRemove {
            path,
            removing: true,
            ..
        } => {
            let spinner = SPINNER[app.spinner_frame() % SPINNER.len()];
            let lines = vec![Line::from(vec![
                Span::styled(spinner, Style::new().fg(ACCENT)),
                " Removing worktree ".into(),
                crate::app::path_name(path).bold(),
                "…".into(),
            ])];
            draw_popup(
                f,
                " Remove worktree ",
                lines,
                &[("", "please wait, git is at work")],
            );
        }
        // `App::apply_loaded` closes the popup if the worktree has gone.
        Mode::ConfirmRemove { path, error, .. } => {
            let Some((r, wi)) = app.find_worktree(path) else {
                return;
            };
            let w = &app.repos[r].worktrees[wi];
            let branch = w.branch.as_deref().unwrap_or("(detached)");
            let mut lines = vec![
                Line::from(vec!["Remove worktree ".into(), w.name().bold(), "?".into()]),
                Line::from(tilde(&w.path).dim()),
                Line::default(),
            ];
            if w.prunable {
                lines.push(Line::from(
                    "Its folder is already gone; git forgets it too.",
                ));
            }
            lines.push(Line::from(format!("Branch {branch} is kept.")));
            if let Some(n) = w.changed.filter(|&n| n > 0) {
                let warn = Style::new().yellow();
                lines.push(Line::styled(
                    format!(
                        "⚠ Its uncommitted changes ({}) will be lost.",
                        count(n, "file")
                    ),
                    warn,
                ));
                lines.push(Line::styled("  This can't be undone.", warn));
            }
            if running_at(app, &w.path) {
                lines.push(Line::from("Its Claude session will be stopped."));
            }
            if let Some(e) = error {
                lines.push(Line::default());
                lines.push(format!("✗ {e}").red().into());
            }
            push_too_soon(&mut lines, app);
            // Must match the keys accepted in `App::on_key`.
            let hint: &[(&str, &str)] = if w.is_dirty() {
                &[("f", "discard changes & remove"), CANCEL]
            } else if error.is_some() {
                &[("y", "remove"), ("f", "discard & remove"), CANCEL]
            } else {
                &[("y", "remove"), CANCEL]
            };
            draw_popup(f, " Remove worktree ", lines, hint);
        }
        Mode::ConfirmUntrack { root } => {
            let Some(repo) = app.repos.iter().find(|r| &r.root == root) else {
                return;
            };
            let mut lines = vec![
                Line::from(vec!["Untrack ".into(), repo.name().bold(), "?".into()]),
                Line::from("It leaves the sidebar; nothing on disk is deleted."),
            ];
            if running_at(app, &repo.root)
                || repo.worktrees.iter().any(|w| running_at(app, &w.path))
            {
                lines.push(Line::from("Its Claude sessions will be stopped."));
            }
            push_too_soon(&mut lines, app);
            draw_popup(
                f,
                " Untrack repository ",
                lines,
                &[("y", "untrack"), CANCEL],
            );
        }
        Mode::ConfirmQuit { running, creating } => {
            let sessions = format!("{} running", count(*running, "Claude session"));
            let (text, question) = match (*running, *creating) {
                (0, _) => ("A worktree is being created.".into(), "Quit anyway?"),
                (1, false) => (format!("{sessions}."), "Quit and stop it?"),
                (_, false) => (format!("{sessions}."), "Quit and stop them?"),
                (_, true) => (
                    format!("{sessions}, and a worktree is being created."),
                    "Quit and stop them?",
                ),
            };
            let mut lines = vec![Line::from(text), Line::from(question)];
            push_too_soon(&mut lines, app);
            draw_popup(f, " Quit ", lines, &[("y", "quit"), CANCEL]);
        }
        Mode::ConfirmStop { path } => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut lines = vec![Line::from(vec![
                "Stop Claude in ".into(),
                name.into_owned().bold(),
                "?".into(),
            ])];
            push_too_soon(&mut lines, app);
            draw_popup(f, " Stop Claude ", lines, &[("y", "stop"), CANCEL]);
        }
        // Drawn below: it notes in `app` how far it can scroll.
        Mode::Help | Mode::Normal => {}
    }
    if matches!(app.mode, Mode::Help) {
        draw_help(f, app);
    }
}

/// The hint for "any other key cancels" on every confirmation popup.
const CANCEL: (&str, &str) = ("", "other keys cancel");

/// A confirmation popup ignored its key as too soon after opening: say so
/// in the popup, so the key press doesn't seem lost.
fn push_too_soon(lines: &mut Vec<Line>, app: &App) {
    if let Some(c) = app.too_soon {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            "⏸ ".into(),
            Span::styled(c.to_string(), Style::new().bold()),
            " came just as this opened; press it again.".into(),
        ]));
    }
}

/// Key, description. `{key}` is replaced by the focus key, `{opens}` by
/// where Enter starts Claude. Keys that go with "·"-separated actions are
/// two spaces apart; alternatives for one action, one.
const KEYS: &[(&str, &str)] = &[
    ("j k  ↑ ↓", "move · g G first / last"),
    ("J K  ⇥ ⇧⇥", "next / previous repo"),
    ("⏎  l  →", "focus Claude, or start it {opens}"),
    ("{key}", "switch focus: sidebar ⇄ pane"),
    ("n", "new worktree from a prompt"),
    ("o", "open Claude in a new Ghostty window"),
    ("w", "⏎ opens: pane ⇄ Ghostty window"),
    ("x", "stop / close Claude here"),
    ("d", "remove worktree · untrack repo"),
    ("a  r", "add a repository · refresh"),
    ("PgUp PgDn", "scroll the Claude pane"),
    ("?  q", "help · quit"),
];

const PROMPT_KEYS: &[(&str, &str)] = &[
    ("⇧⏎  \\⏎", "newline"),
    ("⌃U", "clear"),
    ("⌃W  ⌥⌫", "delete word"),
];

const PANE_KEYS: &[(&str, &str)] = &[
    ("⌥ + key", "j k J K g G l n x d a r ? q, as above"),
    ("⌥H  {key}", "back to the sidebar"),
    ("⇧⏎  ⌥⏎  \\⏎", "newline (⌃⏎ arrives as ⏎)"),
    ("⇧PgUp PgDn", "scroll back · forward (or the wheel)"),
    ("⇧Home End", "oldest line · back to live"),
    ("drag", "select and copy text"),
    ("⏎  x", "once exited: restart · close"),
    ("esc  ⌃C", "once exited: back to the sidebar"),
    ("⌃Z", "disabled"),
];

/// What the sidebar's icons and the confirmations mean. The shapes differ,
/// so none of it rests on colour.
const LEGEND: &[(&str, &str)] = &[
    ("● ○  ◆ ◇", "changes · clean (◆ ◇: main worktree)"),
    ("⊘  ✗", "folder missing · error"),
    ("⠹  !", "Claude is working · needs you"),
    ("✓  ◉  ■", "turn done · ready · exited"),
    ("y  f", "confirm · discard changes & remove"),
    ("", "other keys cancel · y f work after 0.4 s"),
];

/// The help text: the sidebar's keys, the pane's, the icons and the
/// prompt's keys.
fn help_lines(focus_key: &str, open_in_window: bool) -> Vec<Line<'static>> {
    let accent = Style::new().fg(ACCENT).bold();
    let key_text = |key: &str| key.replace("{key}", focus_key);
    let opens = if open_in_window {
        "in a Ghostty window"
    } else {
        "in the pane"
    };
    let row = |&(key, desc): &(&str, &str)| {
        Line::from(vec![
            Span::styled(format!("{:<12}", key_text(key)), accent),
            Span::raw(desc.replace("{opens}", opens)),
        ])
    };
    let mut lines: Vec<Line> = KEYS.iter().map(row).collect();
    for (title, keys) in [
        ("In the Claude pane", PANE_KEYS),
        ("Icons and confirmations", LEGEND),
        ("In a prompt", PROMPT_KEYS),
    ] {
        lines.push(Line::default());
        lines.push(Line::from(title.bold()));
        lines.extend(keys.iter().map(row));
    }
    lines
}

/// The help popup. On a screen too short for all of it, it scrolls (see
/// `App::help_scroll`) and shows a scrollbar on its right border.
fn draw_help(f: &mut Frame, app: &mut App) {
    let screen = f.area();
    let lines = help_lines(app.focus_key.label(), app.open_in_window);
    let width = popup_fit_width(screen.width, &lines, HELP_HINT);
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = text.line_count(width.saturating_sub(POPUP_CHROME)) as u16;
    // Borders, and a margin row above and below.
    let height = (total + 2).min(screen.height.saturating_sub(2));
    let rows = height.saturating_sub(2);
    let max = total.saturating_sub(rows);
    app.help_view = (rows, max);
    app.help_scroll = app.help_scroll.min(max);
    let hint = if max > 0 { HELP_SCROLL_HINT } else { HELP_HINT };
    let area = centered(screen, width, height);
    f.render_widget(Clear, area);
    let block = popup_block(" Help ", hint).padding(Padding::horizontal(1));
    f.render_widget(text.scroll((app.help_scroll, 0)).block(block), area);
    if max > 0 {
        let mut bar = ScrollbarState::new(usize::from(max) + 1)
            .position(usize::from(app.help_scroll))
            .viewport_content_length(usize::from(rows));
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_style(Style::new().fg(ACCENT)),
            Rect {
                y: area.y + 1,
                height: rows,
                ..area
            },
            &mut bar,
        );
    }
}

const HELP_HINT: &[(&str, &str)] = &[("", "any key closes"), ("⌥ + key", "also runs it")];
const HELP_SCROLL_HINT: &[(&str, &str)] = &[("↑↓", "scroll"), ("", "other keys close")];

/// A session at `path` is running (so removing it would stop Claude).
fn running_at(app: &App, path: &Path) -> bool {
    app.sessions.get(path).is_some_and(PaneSession::is_running)
}

/// One cell showing a session's state, after the git icon.
fn badge(app: &App, s: Option<&PaneSession>) -> Span<'static> {
    let Some(s) = s else {
        return Span::raw(" ");
    };
    match &s.state {
        State::Running if s.working() => Span::styled(
            SPINNER[app.spinner_frame() % SPINNER.len()],
            Style::new().fg(ACCENT),
        ),
        // How it ended matters more than an old bell or unseen start.
        State::Exited(info) if info.success => Span::styled("■", Style::new().dim()),
        State::Exited(_) => Span::styled("✗", Style::new().red().bold()),
        _ if s.attention => Span::styled("!", Style::new().yellow().bold()),
        State::Running if s.unseen => match s.last_turn {
            Some(Outcome::Error) => Span::styled("✗", Style::new().red().bold()),
            _ => Span::styled("✓", Style::new().green().bold()),
        },
        State::Running => Span::styled("◉", Style::new().green()),
        State::Stopping => Span::styled("◌", Style::new().dim()),
    }
}

fn draw_sidebar(f: &mut Frame, app: &mut App, area: Rect) {
    let compact = area.width < 24;
    // Borders and the highlight symbol.
    let room = usize::from(area.width).saturating_sub(3);
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| match *row {
            Row::Repo(r) => {
                let repo = &app.repos[r];
                let count = format!(" ({})", repo.worktrees.len());
                let count = if compact { String::new() } else { count };
                let flag = if repo.error.is_some() { 2 } else { 0 };
                let name_room = room.saturating_sub(count.chars().count() + flag);
                let mut spans = vec![
                    Span::styled(
                        ellipsize_end(&repo.name(), name_room),
                        Style::new().fg(ACCENT).bold(),
                    ),
                    Span::styled(count, Style::new().dim()),
                ];
                if repo.error.is_some() {
                    // ✗ means "error" everywhere; ! means "needs you".
                    spans.push(Span::styled(" ✗", Style::new().red().bold()));
                }
                ListItem::new(Line::from(spans))
            }
            Row::Worktree(r, w) => {
                let wt = &app.repos[r].worktrees[w];
                let dirty = wt.is_dirty();
                let shade = if dirty {
                    Style::new().yellow()
                } else {
                    Style::new().dim()
                };
                // Filled when it has changes, hollow when clean, so this
                // doesn't rest on the colour (or on the +N, which compact
                // sidebars drop). ✗ is kept for errors.
                let (icon, style) = if wt.prunable {
                    ("⊘", Style::new().red())
                } else if wt.is_main && dirty {
                    ("◆", shade)
                } else if wt.is_main {
                    ("◇", shade)
                } else if dirty {
                    ("●", shade)
                } else {
                    ("○", shade)
                };
                let label = if wt.is_main {
                    wt.branch.clone().unwrap_or_else(|| "(detached)".into())
                } else {
                    wt.name()
                };
                let plus = match wt.changed.filter(|_| dirty && !compact) {
                    Some(n) => format!(" +{n}"),
                    None if wt.prunable && !compact => " missing".into(),
                    None => String::new(),
                };
                // "  " icon badge " " label plus
                let label_room = room.saturating_sub(5 + plus.chars().count());
                let spans = vec![
                    Span::raw("  "),
                    Span::styled(icon, style),
                    badge(app, app.sessions.get(&wt.path)),
                    Span::raw(" "),
                    Span::raw(ellipsize_end(&label, label_room)),
                    Span::styled(plus, Style::new().dim()),
                ];
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    let focused = app.focus == Focus::Sidebar;
    let block = panel(focused).title(" Worktrees ".bold());

    if items.is_empty() {
        let p = Paragraph::new(vec![
            Line::from("No repositories yet."),
            Line::default(),
            Line::from(vec!["Press ".into(), "a".fg(ACCENT), " to add one,".into()]),
            Line::from("or launch from inside a repo."),
        ])
        .block(block)
        .wrap(Wrap { trim: false });
        f.render_widget(p, area);
        return;
    }

    // While the pane has the keys, the selection stays visible but quiet.
    let (highlight, symbol) = if focused {
        (Modifier::REVERSED | Modifier::BOLD, Span::raw("▌"))
    } else {
        (Modifier::BOLD, Span::styled("▌", Style::new().dim()))
    };
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(highlight))
        .highlight_symbol(symbol);
    f.render_stateful_widget(list, area, &mut app.list);
}

/// A main panel's frame. The focused one, which gets the keys, is drawn
/// thick and in the accent colour, so focus doesn't rest on colour alone;
/// the others recede.
fn panel(focused: bool) -> Block<'static> {
    let (border, style) = if focused {
        (BorderType::Thick, Style::new().fg(ACCENT))
    } else {
        (BorderType::Rounded, Style::new().dim())
    };
    Block::new()
        .borders(Borders::ALL)
        .border_type(border)
        .border_style(style)
}

/// The shown Claude session in a bordered terminal.
/// What a session's window title says it's about, for the pane's header.
/// Claude starts its title with a status glyph (a spinner while working),
/// which the header's state label already covers, and says just "Claude
/// Code" until it has a topic, which the header already says.
fn topic(title: &str) -> Option<&str> {
    let t = title
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end();
    (!t.is_empty() && t != "Claude Code").then_some(t)
}

fn draw_session(f: &mut Frame, app: &App, area: Rect) {
    let Some(s) = app.shown_session() else {
        return;
    };
    let focused = app.focus == Focus::Pane;
    let key = app.focus_key.label();
    let wt = app
        .repos
        .iter()
        .flat_map(|r| &r.worktrees)
        .find(|w| w.path == s.path);
    let history = s.history_len();
    let parser = s.lock();
    let screen = parser.screen();

    let mut title = format!("Claude · {}", crate::app::path_name(&s.path));
    if let Some(wt) = wt {
        if let Some(b) = &wt.branch
            && b != &wt.name()
        {
            title.push_str(&format!(" · {b}"));
        }
        if let Some(n) = wt.changed.filter(|&n| n > 0) {
            title.push_str(&format!(" +{n}"));
        }
    }
    if let Some(t) = parser.callbacks().title.as_deref().and_then(topic) {
        title.push_str(&format!(" — {t}"));
    }
    let (state, state_style) = session_state(app, s);
    let width = usize::from(area.width);
    // The state label gives way first when the title needs the room.
    let mut state = format!(" {state} ");
    let scrolled = screen.scrollback();
    let mut title_room = width.saturating_sub(state.chars().count() + 4);
    if title_room < 12 {
        state.clear();
        title_room = width.saturating_sub(3);
    }
    let back = format!("{} back", count(scrolled, "line"));
    let enter_or_key = format!("⏎ {key}");
    let hint: &[(&str, &str)] = match (&s.state, focused) {
        _ if scrolled > 0 => &[("↑", &back), ("⇧PgDn", "down"), ("⇧End", "live")],
        (State::Exited(_), true) => &[("⏎", "restart"), ("x", "close"), ("esc", "sidebar")],
        (_, true) => &[
            ("⌥H", "sidebar"),
            ("⌥J ⌥K", "switch"),
            ("⌥N", "new"),
            ("⌥?", "help"),
        ],
        (State::Running, false) => &[(&enter_or_key, "focus"), ("x", "stop")],
        (State::Stopping, false) => &[(key, "focus")],
        (State::Exited(_), false) => &[("⏎", "restart"), ("x", "close"), (key, "focus")],
    };
    let block = panel(focused)
        .title(Span::styled(
            ellipsize_end(&format!(" {title} "), title_room),
            Style::new().bold(),
        ))
        .title_top(Line::from(Span::styled(state, state_style)).right_aligned())
        .title_bottom(fit_line(hint_line(hint, true), width.saturating_sub(2)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if !fits(&inner) {
        let note =
            Paragraph::new("Too narrow for Claude — widen the window").wrap(Wrap { trim: true });
        f.render_widget(note, inner);
        return;
    }
    f.render_widget(
        PseudoTerminal::new(screen).cursor(Cursor::default().visibility(false)),
        inner,
    );
    if let Some(sel) = app.selection.filter(|sel| sel.session == s.id) {
        let buf = f.buffer_mut();
        for row in 0..inner.height {
            let line = i64::from(row) - scrolled as i64;
            for col in 0..inner.width {
                if sel.contains(line, col) {
                    let cell = &mut buf[(inner.x + col, inner.y + row)];
                    cell.modifier.toggle(Modifier::REVERSED);
                }
            }
        }
    }
    if scrolled > 0 {
        let mut bar = ScrollbarState::new(history + 1)
            .position(history - scrolled.min(history))
            .viewport_content_length(usize::from(inner.height));
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_style(Style::new().fg(ACCENT)),
            Rect {
                x: inner.x + inner.width,
                width: 1,
                ..inner
            },
            &mut bar,
        );
    }
    if focused && s.is_running() && scrolled == 0 && !screen.hide_cursor() {
        let (row, col) = screen.cursor_position();
        if row < inner.height && col < inner.width {
            f.set_cursor_position((inner.x + col, inner.y + row));
        }
    }
    if let State::Exited(info) = &s.state {
        // The keys are in the hint right below, which follows the focus.
        let mark = if info.success { "■" } else { "✗" };
        let banner = format!(" {mark} Claude {} ", info.describe());
        let last = Rect {
            y: inner.y + inner.height - 1,
            height: 1,
            ..inner
        };
        let style = if info.success {
            Style::new().reversed()
        } else {
            Style::new().on_red().white()
        };
        f.render_widget(Clear, last);
        f.render_widget(
            Paragraph::new(ellipsize_end(&banner, usize::from(inner.width))).style(style),
            last,
        );
    }
}

/// The pane's state label and its colour: what Claude is doing, or how
/// its last turn or the session ended.
fn session_state(app: &App, s: &PaneSession) -> (String, Style) {
    match &s.state {
        State::Running => match s.activity {
            Activity::Busy => (
                format!("{} working", SPINNER[app.spinner_frame() % SPINNER.len()]),
                Style::new().fg(ACCENT).bold(),
            ),
            Activity::Waiting => ("! needs you".into(), Style::new().yellow().bold()),
            Activity::Idle => match s.last_turn {
                Some(Outcome::Done) => ("✓ done".into(), Style::new().green().bold()),
                Some(Outcome::Error) => ("✗ error".into(), Style::new().red().bold()),
                None => ("ready".into(), Style::new().dim()),
            },
        },
        State::Stopping => ("◌ stopping…".into(), Style::new().dim()),
        State::Exited(info) if info.success => (info.describe(), Style::new().dim()),
        State::Exited(info) => (format!("✗ {}", info.describe()), Style::new().red().bold()),
    }
}

fn draw_details(f: &mut Frame, app: &mut App, area: Rect) {
    let block = panel(false)
        .title(" Details ".bold())
        .padding(Padding::horizontal(1));

    const LABEL: usize = 10;
    let label = |s: &'static str| Span::styled(format!("{s:<LABEL$}"), Style::new().dim());
    // Paths stay on one line next to their label, losing their start first.
    let path_width = usize::from(block.inner(area).width).saturating_sub(LABEL);
    let path = |p: &Path| Span::raw(ellipsize_start(&tilde(p), path_width));
    let mut lines: Vec<Line> = vec![];

    match app.selected_row() {
        None if app.repos.is_empty() => lines.push(Line::from(vec![
            "Add a repository with ".into(),
            "a".fg(ACCENT),
            ", then press ".into(),
            "n".fg(ACCENT),
            " to start a task.".into(),
        ])),
        None => {}
        Some(Row::Repo(r)) => {
            let repo = &app.repos[r];
            lines.push(Line::from(repo.name().bold().fg(ACCENT)));
            lines.push(Line::default());
            lines.push(Line::from(vec![label("path"), path(&repo.root)]));
            lines.push(Line::from(vec![
                label("worktrees"),
                Span::raw(repo.worktrees.len().to_string()),
            ]));
            if let Some(e) = &repo.error {
                lines.push(Line::default());
                lines.push(Line::from(format!("✗ {e}").red()));
            }
            lines.push(Line::default());
            lines.push(hint_line(&[("n", "new worktree from a prompt")], false));
            lines.push(hint_line(
                &[(
                    "⏎",
                    if app.open_in_window {
                        "open Claude in its main worktree, in a new Ghostty window"
                    } else {
                        "open Claude in its main worktree"
                    },
                )],
                false,
            ));
        }
        Some(Row::Worktree(r, w)) => {
            let wt = app.repos[r].worktrees[w].clone();
            let d = app.details(r, w);
            lines.push(Line::from(wt.name().bold().fg(ACCENT)));
            lines.push(Line::default());
            lines.push(Line::from(vec![
                label("branch"),
                Span::raw(wt.branch.clone().unwrap_or_else(|| "(detached)".into())),
            ]));
            lines.push(Line::from(vec![label("path"), path(&wt.path)]));
            lines.push(Line::from(vec![label("HEAD"), Span::raw(wt.head.clone())]));
            if let Some(c) = &d.last_commit {
                lines.push(Line::from(vec![label("commit"), Span::raw(c.clone())]));
            }
            let changes = match wt.changed {
                Some(0) => Span::styled("clean", Style::new().green()),
                Some(n) => Span::styled(count(n, "changed file"), Style::new().yellow()),
                None => Span::styled("unknown", Style::new().red()),
            };
            lines.push(Line::from(vec![label("status"), changes]));
            let mut flags = vec![];
            if wt.is_main {
                flags.push("main worktree");
            }
            if wt.locked {
                flags.push("locked");
            }
            if wt.prunable {
                flags.push("prunable (folder missing)");
            }
            if !flags.is_empty() {
                lines.push(Line::from(vec![
                    label("flags"),
                    Span::raw(flags.join(", ")),
                ]));
            }
            if let Some(prompt) = &d.prompt {
                lines.push(Line::default());
                lines.push(Line::from("Prompt".bold()));
                for l in prompt.lines() {
                    lines.push(Line::from(l.to_string()));
                }
            }
            lines.push(Line::default());
            if wt.prunable {
                // Claude can't start without the folder.
                lines.push(hint_line(
                    &[("d", "clean up: git forgets the missing folder")],
                    false,
                ));
            } else if app.open_in_window {
                lines.push(hint_line(
                    &[("⏎", "start Claude in a new Ghostty window")],
                    false,
                ));
            } else {
                lines.push(hint_line(&[("⏎", "start Claude in this pane")], false));
                lines.push(hint_line(
                    &[("o", "open Claude in a new Ghostty window")],
                    false,
                ));
            }
        }
    }

    f.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mode = if app.open_in_window { "window" } else { "pane" };
    let mut left = Line::from(" ");
    if let Some(msg) = &app.busy {
        left.push_span(Span::styled(
            SPINNER[app.spinner_frame() % SPINNER.len()],
            Style::new().fg(ACCENT),
        ));
        left.push_span(format!(" {msg}… "));
    }
    let status = &app.status;
    let (text, style) = if status.is_error {
        (format!("✗ {}", status.text), Style::new().red())
    } else {
        (status.text.clone(), Style::new())
    };
    let room = usize::from(area.width).saturating_sub(left.width());
    left.push_span(Span::styled(ellipsize_end(&text, room), style));

    // The hint makes way for messages that need the room.
    let opens = format!("opens: {mode}");
    let hint: &[(&str, &str)] = if app.focus == Focus::Pane {
        &[(app.focus_key.label(), "sidebar"), ("⌥?", "help")]
    } else {
        // Same words as `w` in the help.
        &[("⏎", &opens), ("?", "help")]
    };
    let right = hint_line(hint, true);
    let fits = left.width() + right.width() <= usize::from(area.width);
    f.render_widget(left, area);
    if fits {
        let [_, right_area] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(right.width() as u16)])
                .areas(area);
        f.render_widget(right, right_area);
    }
}

/// Cut `s` to at most `max` characters, ending with "…" if shortened.
fn ellipsize_end(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    if max > 0 {
        out.push('…');
    }
    out
}

/// Cut `s` to at most `max` characters, keeping its end and starting with
/// "…" if shortened. Used for paths, whose last part is the useful one.
fn ellipsize_start(s: &str, max: usize) -> String {
    let len = s.chars().count();
    if len <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::from("…");
    out.extend(s.chars().skip(len - (max - 1)));
    out
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(2));
    // Use the margin rather than cut off content on short screens.
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// A popup's frame. Its hint isn't dimmed: a popup has the keyboard, and
/// its keys (which confirm, which cancel) are what the user needs next.
fn popup_block<'a>(title: &'a str, hint: &[(&str, &str)]) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.bold())
        .title_bottom(hint_line(hint, true))
}

/// Key hints, "key action · key action": keys bold, actions in the
/// normal text colour and only the separators dim, so they stay legible on light themes too
/// (where dim text fades). A hint with no key is just its words. `pad`
/// adds a space at each end, for a border.
fn hint_line(hints: &[(&str, &str)], pad: bool) -> Line<'static> {
    // On a border, a title takes the border's style (dim, or the accent
    // colour) unless its spans say otherwise.
    let text = Style::new().fg(Color::Reset).not_dim();
    let mut spans = vec![];
    if pad {
        spans.push(Span::raw(" "));
    }
    for (i, &(key, action)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", Style::new().dim()));
        }
        if !key.is_empty() {
            spans.push(Span::styled(key.to_string(), text.bold()));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(action.to_string(), text));
    }
    if pad {
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

/// `line` cut to `max` columns, ending with "…" if shortened.
fn fit_line(line: Line<'static>, max: usize) -> Line<'static> {
    if line.width() <= max {
        return line;
    }
    let mut out = Line::default();
    let mut room = max;
    for span in line.spans {
        let w = span.content.chars().count();
        if w < room {
            room -= w;
            out.push_span(span);
        } else {
            out.push_span(Span::styled(ellipsize_end(&span.content, room), span.style));
            break;
        }
    }
    out
}

/// A popup's borders plus one column of padding on each side.
const POPUP_CHROME: u16 = 4;

/// The widest a popup gets on a screen `screen_width` wide.
fn popup_width(screen_width: u16) -> u16 {
    screen_width.saturating_sub(2).min(64)
}

/// The width of a popup for `lines` and `hint`, on a screen
/// `screen_width` wide: as wide as they are, within `popup_width`.
fn popup_fit_width(screen_width: u16, lines: &[Line], hint: &[(&str, &str)]) -> u16 {
    let content = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = content.max(hint_line(hint, false).width()) as u16 + POPUP_CHROME;
    width.min(popup_width(screen_width))
}

/// A popup sized to fit its content (wrapping on narrow screens), with key
/// hints on the bottom border.
fn draw_popup(f: &mut Frame, title: &str, lines: Vec<Line>, hint: &[(&str, &str)]) {
    let width = popup_fit_width(f.area().width, &lines, hint);
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let height = text.line_count(width.saturating_sub(POPUP_CHROME)) as u16 + 2;
    let area = centered(f.area(), width, height);
    f.render_widget(Clear, area);
    let block = popup_block(title, hint).padding(Padding::horizontal(1));
    f.render_widget(text.block(block), area);
}

/// A text input box that grows with its content up to 60% of the screen
/// height, scrolled so the cursor (at the end) stays visible. `error` is shown
/// in red under the input.
fn draw_input(
    f: &mut Frame,
    title: &str,
    label: &str,
    input: &str,
    error: Option<&str>,
    hint: &[(&str, &str)],
    min_height: u16,
) {
    let mut text = Text::from(
        input
            .split('\n')
            .map(|l| Line::from(l.to_string()))
            .collect::<Vec<_>>(),
    );
    if let Some(last) = text.lines.last_mut() {
        last.push_span(Span::styled("█", Style::new().fg(ACCENT)));
    }
    let text = Paragraph::new(text).wrap(Wrap { trim: false });
    let error = error.map(|e| Paragraph::new(format!("✗ {e}").red()).wrap(Wrap { trim: false }));

    let screen = f.area();
    // Borders plus one column of padding on each side.
    let inner_width = 70.min(screen.width.saturating_sub(2)).saturating_sub(4);
    let text_height = text.line_count(inner_width) as u16;
    let error_height = error
        .as_ref()
        .map_or(0, |e| e.line_count(inner_width) as u16);
    let max_height = (screen.height * 3 / 5).max(min_height);
    let height = (text_height + error_height + 4).clamp(min_height, max_height);

    let area = centered(screen, 70, height);
    f.render_widget(Clear, area);
    let block = popup_block(title, hint).padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [label_area, input_area, error_area] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(error_height),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(label), label_area);
    let scroll = text_height.saturating_sub(input_area.height);
    f.render_widget(text.scroll((scroll, 0)), input_area);
    if let Some(e) = error {
        f.render_widget(e, error_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsizes() {
        assert_eq!(ellipsize_end("hello", 5), "hello");
        assert_eq!(ellipsize_end("hello world", 6), "hello…");
        assert_eq!(ellipsize_end("hello", 0), "");
        assert_eq!(ellipsize_start("~/code/app", 10), "~/code/app");
        assert_eq!(
            ellipsize_start("~/code/app.worktrees/fix", 10),
            "…trees/fix"
        );
        assert_eq!(ellipsize_start("~/code", 0), "");
    }

    use crate::app::Repo;
    use crate::git::Worktree;
    use crate::pane::PaneSession;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    fn rect(w: u16, h: u16) -> Rect {
        Rect::new(0, 0, w, h)
    }

    #[test]
    fn layout_widths() {
        for (w, side) in [
            (12, 12),
            (30, 16),
            (50, 16),
            (60, 18),
            (79, 23),
            (80, 24),
            (120, 30),
            (200, 34),
        ] {
            let a = layout(rect(w, 20));
            assert_eq!(a.sidebar.width, side, "width {w}");
            assert_eq!(a.right.is_none(), w == 12, "width {w}");
            assert_eq!(a.status.height, 1);
        }
    }

    #[test]
    fn pane_fits_threshold() {
        assert!(!fits(&rect(19, 10)));
        assert!(fits(&rect(20, 10)));
        assert!(!fits(&rect(40, 2)));
    }

    const WT: &str = "/nonexistent/repo.worktrees/a-rather-long-worktree-name";

    fn app_with_session(text: &[u8]) -> App {
        let wt = |path: &str, is_main| Worktree {
            path: PathBuf::from(path),
            branch: Some(path.rsplit('/').next().unwrap().into()),
            head: String::new(),
            is_main,
            locked: false,
            prunable: false,
            changed: Some(0),
        };
        let mut app = App::with_repos(vec![Repo {
            root: PathBuf::from("/nonexistent/repo"),
            worktrees: vec![wt("/nonexistent/repo", true), wt(WT, false)],
            error: None,
        }]);
        let (s, _rx) = PaneSession::fake(1, PathBuf::from(WT));
        s.lock().process(text);
        app.sessions.insert(PathBuf::from(WT), s);
        app.list.select(Some(2));
        app
    }

    fn render(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let buf = t.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn render_session_and_sidebar() {
        let mut app = app_with_session(b"hello");
        let rows = render(&mut app, 100, 20);
        let inner = pane_inner(rect(100, 20)).unwrap();
        let first = &rows[usize::from(inner.y)];
        let right: String = first.chars().skip(usize::from(inner.x)).collect();
        assert!(right.starts_with("hello"), "{right:?}");
        assert!(rows[0].contains("Worktrees"));
        assert!(rows[0].contains("Claude · a-rather-long-worktree-name"));
    }

    #[test]
    fn render_narrow_keeps_sidebar() {
        let mut app = app_with_session(b"hello");
        let rows = render(&mut app, 30, 12);
        assert!(rows[0].starts_with("┏ Worktrees"), "{:?}", rows[0]);
        let all = rows.join("\n");
        assert!(all.contains("Too narrow"), "{all}");
        assert!(!all.contains("hello"));
    }

    #[test]
    fn badge_visible_in_compact_sidebar() {
        let mut app = app_with_session(b"");
        let rows = render(&mut app, 30, 12);
        let row = rows.iter().find(|r| r.contains('◉')).expect("badge shown");
        assert!(
            row.contains('…'),
            "long name is cut, not the badge: {row:?}"
        );
    }

    #[test]
    fn help_scrolls_on_a_short_screen() {
        let mut app = app_with_session(b"");
        app.mode = Mode::Help;
        let all = render(&mut app, 100, 60).join("\n");
        assert!(all.contains("any key closes"), "fits: {all}");
        assert_eq!(app.help_view.1, 0);

        let top = render(&mut app, 100, 20).join("\n");
        let (rows, max) = app.help_view;
        assert_eq!(rows, 16, "borders and a margin row above and below");
        assert!(max > 0);
        assert!(top.contains("↑↓ scroll · other keys close"), "{top}");
        assert!(top.contains("move · g G first / last"), "{top}");
        assert!(!top.contains("delete word"), "{top}");

        app.help_scroll = u16::MAX;
        let bottom = render(&mut app, 100, 20).join("\n");
        assert_eq!(app.help_scroll, max, "clamped");
        assert!(bottom.contains("delete word"), "{bottom}");
        assert!(!bottom.contains("first / last"), "{bottom}");
    }

    #[test]
    fn exit_state_beats_attention_badge() {
        use crate::pane::ExitInfo;
        let mut app = app_with_session(b"");
        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        s.attention = true;
        assert_eq!(badge(&app, app.sessions.get(Path::new(WT))).content, "!");
        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        s.state = State::Exited(ExitInfo {
            code: 1,
            signal: None,
            success: false,
        });
        assert_eq!(badge(&app, app.sessions.get(Path::new(WT))).content, "✗");
    }

    #[test]
    fn pane_header_shows_turn_state_and_scroll() {
        use crate::pane::Outcome;
        let mut app = app_with_session(b"");
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains(" ready "), "{}", rows[0]);

        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        s.activity = Activity::Busy;
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains(" working "), "{}", rows[0]);

        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        s.activity = Activity::Idle;
        s.last_turn = Some(Outcome::Error);
        s.unseen = true;
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains("✗ error"), "{}", rows[0]);
        assert!(rows.iter().any(|r| r.contains("○✗ a-rather")), "{rows:#?}");

        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        for i in 0..50 {
            s.lock().process(format!("line {i}\r\n").as_bytes());
        }
        s.scroll(4);
        let rows = render(&mut app, 100, 20);
        assert!(rows[18].contains("↑ 4 lines back"), "{}", rows[18]);
    }

    #[test]
    fn selection_is_highlighted() {
        use crate::app::Selection;
        let mut app = app_with_session(b"hello world");
        let id = app.sessions[Path::new(WT)].id;
        app.selection = Some(Selection {
            session: id,
            anchor: (0, 6),
            head: (0, 10),
            dragging: false,
        });
        let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let inner = pane_inner(rect(100, 20)).unwrap();
        let buf = t.backend().buffer();
        let reversed = |col: u16| {
            buf[(inner.x + col, inner.y)]
                .modifier
                .contains(Modifier::REVERSED)
        };
        assert!(!reversed(5));
        assert!((6..=10).all(reversed));
        assert!(!reversed(11));
    }

    #[test]
    fn stopping_pane_hint_offers_only_focus() {
        let mut app = app_with_session(b"");
        app.sessions.get_mut(Path::new(WT)).unwrap().state = State::Stopping;
        let rows = render(&mut app, 100, 20);
        let bottom = &rows[18];
        assert!(bottom.contains("⌃\\ focus"), "{bottom}");
        assert!(
            !bottom.contains("restart") && !bottom.contains("close"),
            "{bottom}"
        );
    }
    #[test]
    fn focused_panel_is_drawn_thick() {
        let mut app = app_with_session(b"");
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].starts_with("┏ Worktrees"), "{}", rows[0]);
        assert!(rows[0].contains("╭ Claude"), "{}", rows[0]);
        app.set_focus(Focus::Pane);
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].starts_with("╭ Worktrees"), "{}", rows[0]);
        assert!(rows[0].contains("┏ Claude"), "{}", rows[0]);
    }

    #[test]
    fn exited_pane_hint_follows_focus() {
        use crate::pane::ExitInfo;
        let mut app = app_with_session(b"");
        app.set_focus(Focus::Pane);
        app.sessions.get_mut(Path::new(WT)).unwrap().state = State::Exited(ExitInfo {
            code: 1,
            signal: None,
            success: false,
        });
        let rows = render(&mut app, 100, 20);
        // The banner states what happened; the keys are in the hint below.
        assert!(
            rows[17].contains("✗ Claude exited with code 1"),
            "{}",
            rows[17]
        );
        assert!(!rows[17].contains("sidebar"), "{}", rows[17]);
        assert!(
            rows[18].contains("⏎ restart · x close · esc sidebar"),
            "{}",
            rows[18]
        );
        app.set_focus(Focus::Sidebar);
        let rows = render(&mut app, 100, 20);
        assert!(
            rows[18].contains("⏎ restart · x close · ⌃\\ focus"),
            "{}",
            rows[18]
        );
    }

    #[test]
    fn repo_error_is_marked_with_a_symbol() {
        let mut app = app_with_session(b"");
        app.repos[0].error = Some("not a git repository".into());
        app.list.select(Some(0));
        let rows = render(&mut app, 100, 20);
        assert!(rows[1].contains("repo (2) ✗"), "{}", rows[1]);
        let all = rows.join("\n");
        assert!(all.contains("✗ not a git repository"), "{all}");
    }

    #[test]
    fn help_says_where_enter_starts_claude() {
        let text = |window| {
            help_lines("⌃\\", window)
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(false).contains("or start it in the pane"));
        assert!(text(true).contains("or start it in a Ghostty window"));
        // Within the popup (64 wide, less borders and padding): no wrapping.
        for window in [false, true] {
            assert!(help_lines("⌃\\", window).iter().all(|l| l.width() <= 60));
        }
        assert!(!text(true).contains("in the pane\n"));
    }

    #[test]
    fn icons_tell_states_apart_without_colour() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        app.repos[0].worktrees[0].changed = Some(3);
        app.repos[0].worktrees[1].prunable = true;
        app.repos[0].worktrees[1].changed = None;
        let rows = render(&mut app, 100, 20);
        assert!(rows[2].contains("◆  repo +3"), "{}", rows[2]);
        // Prunable isn't the error mark, and says what's wrong.
        assert!(rows[3].contains("⊘  a-rather"), "{}", rows[3]);
        assert!(rows[3].contains(" missing"), "{}", rows[3]);
        // Compact: no +N, but the main worktree's shape still shows it.
        let rows = render(&mut app, 40, 12);
        assert!(rows[2].contains("◆  repo"), "{}", rows[2]);
        app.repos[0].worktrees[0].changed = Some(0);
        let rows = render(&mut app, 40, 12);
        assert!(rows[2].contains("◇  repo"), "{}", rows[2]);
    }

    #[test]
    fn confirm_popups_state_their_keys() {
        let mut app = app_with_session(b"");
        app.mode = Mode::ConfirmStop {
            path: PathBuf::from(WT),
        };
        let all = render(&mut app, 100, 20).join("\n");
        assert!(all.contains("y stop · other keys cancel"), "{all}");

        app.list.select(Some(0));
        app.mode = Mode::ConfirmUntrack {
            root: PathBuf::from("/nonexistent/repo"),
        };
        let all = render(&mut app, 100, 20).join("\n");
        assert!(all.contains("Untrack repository"), "{all}");
        assert!(all.contains("y untrack · other keys cancel"), "{all}");
        assert!(!all.contains("Stop tracking"), "{all}");

        app.mode = Mode::ConfirmRemove {
            path: PathBuf::from(WT),
            error: None,
            removing: true,
        };
        let all = render(&mut app, 100, 20).join("\n");
        assert!(
            all.contains("Removing worktree a-rather-long-worktree-name…"),
            "{all}"
        );
    }

    #[test]
    fn too_soon_key_is_acknowledged_in_the_popup() {
        let mut app = app_with_session(b"");
        app.mode = Mode::ConfirmStop {
            path: PathBuf::from(WT),
        };
        let all = render(&mut app, 100, 20).join("\n");
        assert!(!all.contains("press it again"), "{all}");
        app.too_soon = Some('y');
        let all = render(&mut app, 100, 20).join("\n");
        assert!(
            all.contains("y came just as this opened; press it again."),
            "{all}"
        );
        assert!(all.contains("y stop · other keys cancel"), "{all}");
    }

    #[test]
    fn hint_keys_are_bold_and_not_dim() {
        let mut app = app_with_session(b"");
        let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer();
        let find = |y: u16, text: &str| {
            let row: String = (0..100).map(|x| buf[(x, y)].symbol()).collect();
            let col = row.find(text).unwrap_or_else(|| panic!("{text} in {row}"));
            // Byte offset to column: count the chars before it.
            row[..col].chars().count() as u16
        };
        // The pane's bottom border, and the status bar.
        for (y, key, action) in [(18, "x", " stop"), (19, "?", " help")] {
            let x = find(y, &format!("{key}{action}"));
            let k = &buf[(x, y)];
            assert!(k.modifier.contains(Modifier::BOLD), "{key} is bold");
            assert!(!k.modifier.contains(Modifier::DIM), "{key} isn't dim");
            let a = &buf[(x + 2, y)];
            assert!(!a.modifier.contains(Modifier::DIM), "{action} isn't dim");
        }
    }

    #[test]
    fn header_topic_drops_claude_status_glyph() {
        assert_eq!(topic("✳ Printing integers"), Some("Printing integers"));
        assert_eq!(topic("⠂ Fixing the build"), Some("Fixing the build"));
        assert_eq!(topic("✳ Claude Code"), None);
        assert_eq!(topic(""), None);
        assert_eq!(topic("vim"), Some("vim"));
    }

    #[test]
    fn help_has_a_legend() {
        let full = help_lines("⌃\\", false)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(full.contains("Icons and confirmations"), "{full}");
        for icon in ["●", "○", "◆", "◇", "⊘", "✗", "!", "✓", "◉", "■"] {
            assert!(full.contains(icon), "{icon} in the legend");
        }
        assert!(full.contains("other keys cancel"), "{full}");
        assert!(full.contains("In the Claude pane"), "{full}");
        assert!(full.lines().any(|l| l.starts_with("⌃\\")), "{full}");
    }

    #[test]
    fn help_fits_a_narrow_screen_with_its_hint() {
        let mut app = app_with_session(b"");
        app.mode = Mode::Help;
        for (w, h) in [(50, 40), (40, 24), (100, 16)] {
            let rows = render(&mut app, w, h);
            assert!(
                rows.iter().any(|r| r.contains("other keys close")),
                "{w}x{h}: the bottom border is on screen\n{}",
                rows.join("\n")
            );
        }
    }

    #[test]
    fn prunable_details_offer_clean_up_not_start() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        app.repos[0].worktrees[1].prunable = true;
        let all = render(&mut app, 100, 20).join("\n");
        assert!(all.contains("d clean up"), "{all}");
        assert!(all.contains("folder missing"), "{all}");
        assert!(!all.contains("start Claude"), "{all}");
        // In window mode ⏎ and o do the same, so only ⏎ is offered.
        app.repos[0].worktrees[1].prunable = false;
        app.open_in_window = true;
        let all = render(&mut app, 100, 20).join("\n");
        assert!(
            all.contains("⏎ start Claude in a new Ghostty window"),
            "{all}"
        );
        assert!(!all.contains("o open"), "{all}");
    }
}
