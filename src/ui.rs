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
use std::path::Path;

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
        Mode::NewWorktree { repo, input, error } => {
            let title = format!(" New worktree in {} ", app.repos[*repo].name());
            let hint = "⏎ create · ⇧⏎ newline · ⌃U clear · esc cancel";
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
            let hint = "⏎ add · esc cancel";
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
        Mode::ConfirmRemove { repo, wt, error } => {
            let w = &app.repos[*repo].worktrees[*wt];
            let branch = w.branch.as_deref().unwrap_or("(detached)");
            let mut lines = vec![
                Line::from(vec!["Remove worktree ".into(), w.name().bold(), "?".into()]),
                Line::from(tilde(&w.path).dim()),
                Line::default(),
                Line::from(format!("Branch {branch} is kept.")),
            ];
            if let Some(n) = w.changed.filter(|&n| n > 0) {
                lines.push(
                    format!("⚠ {n} changed file(s) will be discarded.")
                        .yellow()
                        .into(),
                );
            }
            if let Some(e) = error {
                lines.push(Line::default());
                lines.push(format!("✗ {e}").red().into());
            }
            // Must match the keys accepted in `App::on_key`.
            let hint = if w.is_dirty() {
                "f discard changes & remove · esc cancel"
            } else if error.is_some() {
                "y remove · f discard & remove · esc cancel"
            } else {
                "y remove · esc cancel"
            };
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
        Mode::ConfirmQuit { running, creating } => {
            let mut text = format!("{running} Claude session(s) running");
            if *creating {
                text = if *running == 0 {
                    "A worktree is being created".into()
                } else {
                    format!("{text} · a worktree is being created")
                };
            }
            let lines = vec![Line::from(text), Line::from("Quit and stop them?")];
            draw_popup(f, " Quit ", lines, "y quit · esc cancel");
        }
        Mode::ConfirmStop { path } => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let lines = vec![Line::from(vec![
                "Stop Claude in ".into(),
                name.into_owned().bold(),
                "?".into(),
            ])];
            draw_popup(f, " Stop Claude ", lines, "y stop · esc cancel");
        }
        Mode::Help => {
            let lines = help_lines(f.area().height);
            draw_popup(f, " Keys ", lines, "any key to close");
        }
        Mode::Normal => {}
    }
}

/// Key, description.
const KEYS: &[(&str, &str)] = &[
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
];

const PROMPT_KEYS: &[(&str, &str)] = &[
    ("⇧⏎  \\⏎", "newline"),
    ("⌃U", "clear"),
    ("⌃W  ⌥⌫", "delete word"),
];

/// The help text, with the prompt keys squeezed onto one line when the
/// screen is too short for the full layout.
fn help_lines(screen_height: u16) -> Vec<Line<'static>> {
    let accent = Style::new().fg(ACCENT);
    let row = |&(key, desc): &(&str, &'static str)| {
        Line::from(vec![
            Span::styled(format!("{key:<11}"), accent),
            Span::raw(desc),
        ])
    };
    let mut lines: Vec<Line> = KEYS.iter().map(row).collect();
    // Blank line and heading, then borders and a margin row above and below.
    let full_height = KEYS.len() + 2 + PROMPT_KEYS.len() + 4;
    if usize::from(screen_height) >= full_height {
        lines.push(Line::default());
        lines.push(Line::from("In a prompt".bold()));
        lines.extend(PROMPT_KEYS.iter().map(row));
    } else {
        let mut spans = vec!["Prompt:".bold()];
        for (i, &(key, desc)) in PROMPT_KEYS.iter().enumerate() {
            spans.push(if i == 0 { " " } else { " · " }.into());
            spans.push(Span::styled(key, accent));
            spans.push(format!(" {desc}").into());
        }
        lines.push(Line::from(spans));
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
                    Span::styled(repo.name(), Style::new().fg(ACCENT).bold()),
                    Span::styled(format!(" ({})", repo.worktrees.len()), Style::new().dim()),
                ];
                if repo.error.is_some() {
                    spans.push(Span::styled(" !", Style::new().red().bold()));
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
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(format!("{icon} "), style),
                    Span::raw(label),
                ];
                if let Some(n) = wt.changed.filter(|_| dirty) {
                    spans.push(Span::styled(format!(" +{n}"), Style::new().dim()));
                }
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" Worktrees ".bold());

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

    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD))
        .highlight_symbol("▌");
    f.render_stateful_widget(list, area, &mut app.list);
}

fn draw_details(f: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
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
                lines.push(Line::from(e.clone().red()));
            }
            lines.push(Line::default());
            lines.push(Line::from("n start a new task in this repository".dim()));
            lines.push(Line::from("⏎ open Claude in its main worktree".dim()));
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
            lines.push(Line::from("⏎ open Claude here".dim()));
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
    let right = Line::from(format!(" claude: {mode} · ? help ")).dim();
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

fn popup_block<'a>(title: &'a str, hint: &'a str) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.bold())
        .title_bottom(Line::from(format!(" {hint} ")).dim())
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

/// A text input box that grows with its content up to 60% of the screen
/// height, scrolled so the cursor (at the end) stays visible. `error` is shown
/// in red under the input.
fn draw_input(
    f: &mut Frame,
    title: &str,
    label: &str,
    input: &str,
    error: Option<&str>,
    hint: &str,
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
    f.render_widget(Paragraph::new(label.dim()), label_area);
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
}
