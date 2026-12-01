//! Rendering.

use crate::app::{App, Mode, Row};
use crate::config::tilde;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Wrap,
};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ACCENT: Color = Color::Cyan;

pub fn draw(f: &mut Frame, app: &mut App) {
    let [main, status] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
    if main.width < 70 {
        draw_sidebar(f, app, main);
    } else {
        let width = (main.width / 2).min(36);
        let [sidebar, detail] =
            Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).areas(main);
        draw_sidebar(f, app, sidebar);
        draw_details(f, app, detail);
    }
    draw_status(f, app, status);

    match &app.mode {
        Mode::NewWorktree { repo, input } => {
            let title = format!(" New worktree in {} ", app.repos[*repo].name());
            let hint = "⏎ create · ⌥⏎ newline · esc cancel";
            draw_input(f, &title, "What should Claude work on?", input, hint, 10);
        }
        Mode::AddRepo { input } => {
            let hint = "⏎ add · esc cancel";
            let label = "Path to a git repository:";
            draw_input(f, " Add repository ", label, input, hint, 7);
        }
        Mode::ConfirmRemove { repo, wt, error } => {
            let w = &app.repos[*repo].worktrees[*wt];
            let branch = w.branch.as_deref().unwrap_or("(detached)");
            let mut lines = vec![
                Line::from(vec!["Remove worktree ".into(), w.name().bold(), "?".into()]),
                Line::from(tilde(&w.path).dark_gray()),
                Line::default(),
                Line::from(format!("Branch {branch} is kept.")),
            ];
            if let Some(n) = w.changed.filter(|&n| n > 0) {
                lines.push(
                    format!("⚠ {n} changed file(s): y will refuse, f discards them.")
                        .yellow()
                        .into(),
                );
            }
            if let Some(e) = error {
                lines.push(Line::default());
                lines.push(format!("✗ {e}").red().into());
            }
            let hint = "y remove · f force · esc cancel";
            draw_popup(f, " Remove worktree ", lines, hint);
        }
        Mode::ConfirmUntrack { repo } => {
            let lines = vec![
                Line::from(vec![
                    "Stop tracking ".into(),
                    app.repos[*repo].name().bold(),
                    "?".into(),
                ]),
                Line::from("Nothing on disk is deleted."),
            ];
            draw_popup(f, " Stop tracking ", lines, "y stop tracking · esc cancel");
        }
        Mode::Help => draw_popup(f, " Keys ", help_lines(), "any key to close"),
        Mode::Normal => {}
    }
}

/// Key, description. An empty key starts a section heading.
const HELP: &[(&str, &str)] = &[
    ("j k  ↑ ↓", "move"),
    ("J K  ⇥ ⇧⇥", "next / previous repo"),
    ("g G", "first / last"),
    ("n", "new worktree from a prompt"),
    ("⏎", "open Claude here"),
    ("o", "open in a new Ghostty window"),
    ("w", "toggle inline / new window"),
    ("d", "remove worktree · untrack repo"),
    ("a", "add a repository"),
    ("r", "refresh"),
    ("q", "quit"),
    ("", "In a prompt"),
    ("⌥⏎", "newline"),
    ("⌃U", "clear"),
    ("⌃W  ⌥⌫", "delete word"),
];

fn help_lines() -> Vec<Line<'static>> {
    let mut lines = vec![];
    for &(key, desc) in HELP {
        if key.is_empty() {
            lines.push(Line::default());
            lines.push(Line::from(desc.bold()));
        } else {
            lines.push(Line::from(vec![
                Span::styled(format!("{key:<11}"), Style::new().fg(ACCENT)),
                Span::raw(desc),
            ]));
        }
    }
    lines
}

fn draw_sidebar(f: &mut Frame, app: &mut App, area: Rect) {
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| match *row {
            Row::Repo(r) => {
                let repo = &app.repos[r];
                let mut spans = vec![
                    Span::styled("▾ ", Style::new().fg(ACCENT)),
                    Span::styled(repo.name(), Style::new().fg(ACCENT).bold()),
                    Span::styled(
                        format!(" ({})", repo.worktrees.len()),
                        Style::new().dark_gray(),
                    ),
                ];
                if repo.error.is_some() {
                    spans.push(Span::styled(" !", Style::new().red().bold()));
                }
                ListItem::new(Line::from(spans))
            }
            Row::Worktree(r, w) => {
                let wt = &app.repos[r].worktrees[w];
                let dirty = wt.changed.is_some_and(|n| n > 0);
                let shade = if dirty {
                    Style::new().yellow()
                } else {
                    Style::new().dark_gray()
                };
                let (icon, style) = if wt.prunable {
                    ("✗", Style::new().red())
                } else if wt.is_main {
                    ("◆", shade)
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
                ListItem::new(Line::from(vec![
                    Span::raw("   "),
                    Span::styled(format!("{icon} "), style),
                    Span::raw(label),
                ]))
            }
        })
        .collect();

    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" Worktrees ".bold());

    if items.is_empty() {
        let p = Paragraph::new(
            "No repositories yet.\n\nPress `a` to add one,\nor launch from inside a repo.",
        )
        .block(block)
        .wrap(Wrap { trim: false })
        .dark_gray();
        f.render_widget(p, area);
        return;
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::new()
                .bg(Color::Indexed(237))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌");
    f.render_stateful_widget(list, area, &mut app.list);
}

fn draw_details(f: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" Details ".bold());

    let label = |s: &'static str| Span::styled(format!("{s:<10}"), Style::new().dark_gray());
    let mut lines: Vec<Line> = vec![];

    match app.selected_row() {
        None => {}
        Some(Row::Repo(r)) => {
            let repo = &app.repos[r];
            lines.push(Line::from(repo.name().bold().fg(ACCENT)));
            lines.push(Line::default());
            lines.push(Line::from(vec![
                label("path"),
                Span::raw(tilde(&repo.root)),
            ]));
            lines.push(Line::from(vec![
                label("worktrees"),
                Span::raw(repo.worktrees.len().to_string()),
            ]));
            if let Some(e) = &repo.error {
                lines.push(Line::default());
                lines.push(Line::from(e.clone().red()));
            }
            lines.push(Line::default());
            lines.push(Line::from(
                "Press n to start a new task in this repository.".dark_gray(),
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
            lines.push(Line::from(vec![label("path"), Span::raw(tilde(&wt.path))]));
            lines.push(Line::from(vec![label("HEAD"), Span::raw(wt.head.clone())]));
            if let Some(c) = &d.last_commit {
                lines.push(Line::from(vec![label("commit"), Span::raw(c.clone())]));
            }
            let changes = match wt.changed {
                Some(0) => Span::styled("clean", Style::new().green()),
                Some(n) => Span::styled(format!("{n} changed file(s)"), Style::new().yellow()),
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
                flags.push("prunable (directory missing)");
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
            lines.push(Line::from("Enter: open Claude here".dark_gray()));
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
    let mode = if app.open_in_window {
        "window"
    } else {
        "inline"
    };
    let right = Line::from(format!(" claude: {mode} · ? help ")).dark_gray();
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(right.width() as u16)])
            .areas(area);

    let mut left = vec![Span::raw(" ")];
    if let Some(msg) = &app.busy {
        left.push(Span::styled(
            SPINNER[app.tick % SPINNER.len()],
            Style::new().fg(ACCENT),
        ));
        left.push(Span::raw(format!(" {msg}… ")));
    }
    let status = &app.status;
    if status.is_error {
        left.push(Span::styled(
            format!("✗ {}", status.text),
            Style::new().red(),
        ));
    } else {
        left.push(Span::raw(status.text.as_str()));
    }
    f.render_widget(Line::from(left), left_area);
    f.render_widget(right, right_area);
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(2));
    let h = height.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn popup_block<'a>(title: &'a str, hint: &'a str) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.bold())
        .title_bottom(Line::from(format!(" {hint} ")).dark_gray())
}

/// A popup sized to fit its content (wrapping on narrow screens), with key
/// hints on the bottom border.
fn draw_popup(f: &mut Frame, title: &str, lines: Vec<Line>, hint: &str) {
    // Borders plus one column of padding on each side.
    const CHROME: u16 = 4;
    let content = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = content.max(Line::from(hint).width()) as u16 + CHROME;
    let width = width.min(64).min(f.area().width.saturating_sub(2));

    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let height = text.line_count(width.saturating_sub(CHROME)) as u16 + 2;
    let area = centered(f.area(), width, height);
    f.render_widget(Clear, area);
    let block = popup_block(title, hint).padding(Padding::horizontal(1));
    f.render_widget(text.block(block), area);
}

fn draw_input(f: &mut Frame, title: &str, label: &str, input: &str, hint: &str, h: u16) {
    let area = centered(f.area(), 70, h);
    f.render_widget(Clear, area);
    let block = popup_block(title, hint);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [label_area, input_area] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(inner);
    f.render_widget(Paragraph::new(label.dark_gray()), label_area);

    let mut text = Text::from(
        input
            .split('\n')
            .map(|l| Line::from(l.to_string()))
            .collect::<Vec<_>>(),
    );
    if let Some(last) = text.lines.last_mut() {
        last.push_span(Span::styled("█", Style::new().fg(ACCENT)));
    }
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), input_area);
}
