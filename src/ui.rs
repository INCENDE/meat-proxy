//! Rendering.

use crate::app::{App, Mode, Row};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ACCENT: Color = Color::Cyan;

pub fn draw(f: &mut Frame, app: &mut App) {
    let [main, status] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
    let [sidebar, detail] =
        Layout::horizontal([Constraint::Length(36), Constraint::Min(20)]).areas(main);

    draw_sidebar(f, app, sidebar);
    draw_details(f, app, detail);
    draw_status(f, app, status);

    match &app.mode {
        Mode::NewWorktree { repo, input } => {
            let title = format!(" New worktree in {} ", app.repos[*repo].name());
            let hint = "Enter: create & start Claude · Alt+Enter: newline · Esc: cancel";
            draw_input(f, &title, "What should Claude work on?", input, hint, 10);
        }
        Mode::AddRepo { input } => {
            draw_input(
                f,
                " Add repository ",
                "Path to a git repository:",
                input,
                "Enter: add · Esc: cancel",
                7,
            );
        }
        Mode::ConfirmRemove { repo, wt } => {
            let w = &app.repos[*repo].worktrees[*wt];
            let body = format!(
                "Remove worktree '{}'?\n{}\n\nThe branch is kept.\n\ny: remove   Y: force (discard changes)   any other key: cancel",
                w.name(),
                w.path.display()
            );
            draw_popup(f, " Confirm ", &body, 60, 9);
        }
        Mode::Help => draw_popup(f, " Keys ", HELP, 60, HELP.lines().count() as u16 + 2),
        Mode::Normal => {}
    }
}

const HELP: &str = "\
 j/k ↑/↓      move
 Tab/S-Tab    next / previous repository
 n            new worktree from a prompt (in selected repo)
 Enter        open Claude in worktree (resumes last session)
 o            open Claude in a new Ghostty window
 w            toggle: run Claude inline / in new Ghostty window
 d            remove worktree (on a repo: stop tracking it)
 a            add a repository
 r            refresh
 q            quit

 press any key to close";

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
                        format!(" {}", repo.worktrees.len()),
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
                let (icon, style) = if wt.is_main {
                    ("◆", Style::new().dark_gray())
                } else if wt.prunable {
                    ("✗", Style::new().red())
                } else {
                    ("●", Style::new().green())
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
            let changes = match d.changed {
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
    let left = match &app.busy {
        Some(msg) => Line::from(vec![
            Span::styled(
                format!(" {} ", SPINNER[app.tick % SPINNER.len()]),
                Style::new().fg(ACCENT),
            ),
            Span::raw(format!("{msg}…")),
        ]),
        None => Line::from(format!(" {}", app.status)),
    };
    let right = Line::from(format!("claude: {mode} · ? help "))
        .right_aligned()
        .dark_gray();
    f.render_widget(Paragraph::new(left), area);
    f.render_widget(Paragraph::new(right), area);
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

fn draw_popup(f: &mut Frame, title: &str, body: &str, w: u16, h: u16) {
    let area = centered(f.area(), w, h);
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.to_string().bold());
    f.render_widget(
        Paragraph::new(body.to_string())
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_input(f: &mut Frame, title: &str, label: &str, input: &str, hint: &str, h: u16) {
    let area = centered(f.area(), 70, h);
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.to_string().bold())
        .title_bottom(Line::from(format!(" {hint} ")).dark_gray());
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [label_area, input_area] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(inner);
    f.render_widget(Paragraph::new(label.to_string().dark_gray()), label_area);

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

/// Display a path with the home directory abbreviated to `~`.
fn tilde(path: &std::path::Path) -> String {
    if let Ok(home) = std::env::var("HOME")
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}
