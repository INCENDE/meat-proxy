//! Rendering.

use crate::app::{App, DetailsView, Focus, Mode, Panel, PrRow, Row, count, repo_note};
use crate::config::tilde;
use crate::forge::{self, Forge, PullRequest, RepoPrs};
use crate::input::TextInput;
use crate::pane::{Activity, Outcome, PaneSession, State};
use ratatui::Frame;
use ratatui::buffer::{Cell, CellDiffOption};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, HighlightSpacing, List, ListItem, ListState, Padding,
    Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::num::NonZeroU16;
use std::path::Path;
use std::time::{Instant, SystemTime};
use tui_term::widget::{Cursor, PseudoTerminal};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ACCENT: Color = Color::Cyan;
/// A session waiting at its prompt with nothing new to report, in the
/// sidebar and the pane's header alike.
const READY: Style = Style::new().fg(Color::Green);

/// The spinner's current frame.
fn spinner(app: &App) -> &'static str {
    SPINNER[app.spinner_frame() % SPINNER.len()]
}

/// The rail's width: a border, the marker's column, an icon's 3 columns
/// and a blank one right of it, a border.
const RAIL_WIDTH: u16 = 7;

/// A panel's rail icon, 3 columns by 2 rows of standard width-1 glyphs: a
/// list for Worktrees, arrows both ways for PRs/MRs. A terminal draws all
/// text at one size, so an icon of one glyph is as small as a letter; this
/// one is drawn from several.
fn rail_art(panel: Panel) -> [&'static str; 2] {
    match panel {
        Panel::Worktrees => ["●━━", "●━━"],
        Panel::Prs => ["━━►", "◄━━"],
    }
}

/// A panel's rail icon as one width-1 glyph: on a rail too short for
/// `rail_art`, and drawn at twice the size where the terminal scales text.
fn rail_icon(panel: Panel) -> &'static str {
    match panel {
        Panel::Worktrees => "≡",
        Panel::Prs => "⇄",
    }
}

/// Each panel's icon on `rail`, top to bottom: the rows it takes, from the
/// marker's column to the right border. Icons are 2 rows high with a blank
/// row between them; on a rail too short for that, 1 row each, the last
/// cut off where there's no room.
pub fn rail_icons(rail: Rect) -> Vec<(Panel, Rect)> {
    let inner = Block::bordered().inner(rail);
    let n = Panel::ALL.len() as u16;
    let big = inner.height >= 3 * n - 1;
    let (height, step) = if big { (2, 3) } else { (1, 1) };
    Panel::ALL
        .iter()
        .zip(0..)
        .map(|(&panel, i)| {
            let r = Rect::new(inner.x, inner.y + i * step, inner.width, height);
            (panel, r.intersection(inner))
        })
        .filter(|(_, r)| !r.is_empty())
        .collect()
}

/// The escape code that draws `icon` at twice the size, in a block of 2
/// by 2 cells (the kitty text sizing protocol, OSC 66).
fn scaled(icon: &str) -> String {
    format!("\x1b]66;s=2;{icon}\x07")
}

/// On the PRs/MRs panel the details are left out below this width, and the
/// sidebar takes their columns: narrower ones show too little to be read
/// (fields wrapped under their labels, a word to a line), and the list,
/// its rows cut to a few letters, needs them more. The Worktrees panel
/// keeps any right side of 3 or more, where Claude's pane says when it's
/// too small, so a session shown there is always drawn.
const MIN_RIGHT: u16 = 24;

/// The narrowest the PRs/MRs list gets beside the details: narrower, a
/// row's title is cut to a word or two, and the details go instead.
const MIN_PR_LIST: u16 = 24;

/// The widest the sidebar gets on the PRs/MRs panel, unless the details
/// would be wider than `MAX_PR_DETAILS`.
const MAX_PRS_SIDEBAR: u16 = 60;

/// The widest the PRs/MRs details get: wider lines are harder to read
/// (about 90 columns of text), and the list's titles need the columns more.
const MAX_PR_DETAILS: u16 = 94;

/// The screen's regions. The sidebar is always there; the right side
/// whenever it keeps 3 columns (`MIN_RIGHT` on the PRs/MRs panel), and the
/// rail whenever the right side would keep 3 after giving it up.
pub struct Areas {
    /// Left of the sidebar; its columns come out of the right side, so the
    /// sidebar's width is what it is without a rail.
    pub rail: Option<Rect>,
    pub sidebar: Rect,
    pub right: Option<Rect>,
    pub status: Rect,
}

/// The regions for `panel`. The Worktrees sidebar is a fifth of the width
/// (22 to 30 columns), or a quarter on a narrow screen (16 to 20), and
/// leaves the rest to Claude. The PRs/MRs panel has no Claude pane and its
/// rows are titles, so its sidebar is two fifths of the width, up to
/// `MAX_PRS_SIDEBAR`, and never narrower than the Worktrees one or, beside
/// the details, `MIN_PR_LIST`; on a wide screen it takes what the details
/// leave past `MAX_PR_DETAILS`.
pub fn layout(area: Rect, panel: Panel) -> Areas {
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    let w = main.width;
    let worktrees_w = if w >= 80 {
        (w / 5).clamp(22, 30)
    } else {
        (w / 4).clamp(16, 20).min(w)
    };
    let sidebar_w = match panel {
        Panel::Worktrees => worktrees_w,
        Panel::Prs => (w / 5 * 2)
            .clamp(worktrees_w, MAX_PRS_SIDEBAR.max(worktrees_w))
            .max(w.saturating_sub(RAIL_WIDTH + MAX_PR_DETAILS)),
    };
    // The rail shows only if the right side keeps its border and a cell
    // after giving it up.
    let rail_w = if w - sidebar_w >= RAIL_WIDTH + 3 {
        RAIL_WIDTH
    } else {
        0
    };
    // Beside details the list keeps `MIN_PR_LIST`; too narrow details go
    // to the sidebar.
    let sidebar_w = match panel {
        Panel::Prs if w - rail_w < sidebar_w.max(MIN_PR_LIST) + MIN_RIGHT => w - rail_w,
        Panel::Prs => sidebar_w.max(MIN_PR_LIST),
        Panel::Worktrees => sidebar_w,
    };
    let [rail, sidebar, right] = Layout::horizontal([
        Constraint::Length(rail_w),
        Constraint::Length(sidebar_w),
        Constraint::Min(0),
    ])
    .areas(main);
    Areas {
        rail: (rail_w > 0).then_some(rail),
        sidebar,
        right: (right.width >= 3).then_some(right),
        status,
    }
}

/// The terminal area inside the right side's border, where the Worktrees
/// panel shows Claude.
pub fn pane_inner(area: Rect) -> Option<Rect> {
    layout(area, Panel::Worktrees)
        .right
        .map(|r| Block::bordered().inner(r))
}

/// Big enough to run Claude in; smaller panes show a note instead and
/// sessions keep their last size.
pub fn fits(r: &Rect) -> bool {
    r.width >= 20 && r.height >= 3
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let areas = layout(f.area(), app.panel);
    if let Some(rail) = areas.rail {
        draw_rail(f, app, rail);
    }
    match app.panel {
        Panel::Worktrees => draw_sidebar(f, app, areas.sidebar),
        Panel::Prs => draw_prs(f, app, areas.sidebar),
    }
    if let Some(right) = areas.right {
        if app.panel == Panel::Prs {
            draw_pr_details(f, app, right);
        } else if app.shown_session().is_some() {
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
                error.as_deref().map(Below::Error),
                hint,
                8,
            );
        }
        Mode::AddRepo {
            input,
            error,
            matches,
        } => {
            let hint = &[("⏎", "add"), ("⇥", "complete"), ("esc", "cancel")];
            let label = "Path to a git repository:";
            draw_input(
                f,
                " Add repository ",
                label,
                input,
                // Typing clears both, and Tab the error.
                error
                    .as_deref()
                    .map(Below::Error)
                    .or((!matches.is_empty()).then_some(Below::Matches(matches))),
                hint,
                5,
            );
        }
        Mode::ConfirmRemove {
            path,
            removing: true,
            ..
        } => {
            let cleaning = app
                .find_worktree(path)
                .is_some_and(|(r, w)| app.repos[r].worktrees[w].prunable);
            let mut body = PopupBody::default();
            body.push(Line::from(vec![
                Span::styled(spinner(app), Style::new().fg(ACCENT)),
                if cleaning {
                    " Cleaning up "
                } else {
                    " Removing worktree "
                }
                .into(),
                crate::app::path_name(path).bold(),
                "…".into(),
            ]));
            draw_popup(
                f,
                if cleaning {
                    " Clean up worktree "
                } else {
                    " Remove worktree "
                },
                body,
                &[
                    vec![("", "please wait, git is at work")],
                    vec![("", "please wait")],
                ],
            );
        }
        // `App::apply_loaded` closes the popup if the worktree has gone.
        Mode::ConfirmRemove { path, error, .. } => {
            let Some((r, wi)) = app.find_worktree(path) else {
                return;
            };
            let w = &app.repos[r].worktrees[wi];
            // The path stays on one line, losing its start first.
            let room = usize::from(popup_width(f.area().width).saturating_sub(POPUP_CHROME));
            let mut body = PopupBody::default();
            // A missing folder's row is cleaned up (as the details say).
            body.push(Line::from(vec![
                if w.prunable {
                    "Clean up "
                } else {
                    "Remove worktree "
                }
                .into(),
                w.name().bold(),
                "?".into(),
            ]));
            body.spare(
                Line::from(ellipsize_start(&tilde(&w.path), room).dim()),
                Spare::Path,
            );
            // What removing it means, set apart from the path.
            body.gap();
            if w.prunable {
                body.spare(
                    Line::from("Its folder is already gone; git forgets it too."),
                    Spare::Detail,
                );
            }
            if let Some(branch) = &w.branch {
                body.spare(
                    Line::from(format!("Branch {branch} is kept.")),
                    Spare::Detail,
                );
            }
            if w.unreadable() {
                body.push(Line::styled(
                    "⚠ Its changes couldn't be read; git refuses to lose any.",
                    Style::new().yellow(),
                ));
            }
            if w.is_dirty() {
                body.push(Line::styled(
                    format!(
                        "⚠ Its uncommitted changes ({}) will be lost for good.",
                        w.changes_text()
                    ),
                    Style::new().yellow(),
                ));
            }
            if w.unkept {
                body.push(Line::styled(
                    format!(
                        "⚠ HEAD {} is on no branch: its commits will be lost.",
                        w.head
                    ),
                    Style::new().yellow(),
                ));
            }
            // Unless a refused y's ✗ line says so already.
            let explained = app.popup_explained && error.is_some() && !w.at_risk();
            if w.locked && !explained {
                body.push(Line::from(format!(
                    "It's locked, so only f will {}.",
                    w.remove_it()
                )));
            }
            if running_at(app, &w.path) {
                body.push(Line::from("Its Claude session will be stopped."));
            }
            body.feedback();
            if let Some(e) = error {
                body.gap();
                body.push(format!("✗ {e}").red().into());
            }
            if app.popup_changed {
                body.gap();
                body.push(Line::styled(
                    "↻ This changed since it opened; read it again.",
                    Style::new().bold(),
                ));
            }
            push_too_soon(&mut body, app);
            // Must match the keys accepted in `App::on_key`.
            let verb = w.remove_verb();
            let force = w.force_action();
            // Shorter: what it loses in a word, then just the removal.
            let force_short = if w.at_risk() {
                format!("discard & {verb}")
            } else {
                format!("force {verb}")
            };
            let f_says = [force.as_str(), force_short.as_str(), verb];
            let unreadable = w.unreadable();
            // y, the reflex key, explains why only f will do, so it is
            // named among the keys, never left among those that cancel.
            let keys: &[(&str, &[&str])] = if w.needs_force() && !unreadable {
                &[("f", &f_says), ("y", &["says why", "why"])]
            } else if error.is_some() && !unreadable {
                &[("y", &[verb]), ("f", &f_says)]
            } else {
                &[("y", &[verb])]
            };
            let title = if w.prunable {
                " Clean up worktree "
            } else {
                " Remove worktree "
            };
            draw_popup(f, title, body, &confirm_hints(keys));
        }
        Mode::ConfirmUntrack { root } => {
            let Some(repo) = app.repos.iter().find(|r| &r.root == root) else {
                return;
            };
            let mut body = PopupBody::default();
            body.push(Line::from(vec![
                "Untrack ".into(),
                repo.name().bold(),
                "?".into(),
            ]));
            body.spare(
                Line::from("It leaves the sidebar; nothing on disk is deleted."),
                Spare::Detail,
            );
            let mut paths: Vec<&Path> = repo.worktrees.iter().map(|w| w.path.as_path()).collect();
            if !paths.contains(&repo.root.as_path()) {
                paths.push(&repo.root);
            }
            match paths.iter().filter(|p| running_at(app, p)).count() {
                0 => {}
                1 => body.push(Line::from("Its Claude session will be stopped.")),
                n => body.push(Line::from(format!(
                    "Its {n} Claude sessions will be stopped."
                ))),
            }
            body.feedback();
            push_too_soon(&mut body, app);
            draw_popup(
                f,
                " Untrack repository ",
                body,
                &confirm_hints(&[("y", &["untrack"])]),
            );
        }
        Mode::ConfirmQuit => {
            // Read now: sessions start and end while it's open.
            let stakes = app.quit_stakes();
            let mut body = PopupBody::default();
            // The question first, as every confirmation has it, so a short
            // screen never loses it.
            body.push(Line::from(match stakes.running {
                0 => "Quit?".to_string(),
                n => format!("Quit and stop {}?", count(n, "Claude session")),
            }));
            if stakes.creating {
                body.push(Line::from("A worktree is being created."));
            }
            if stakes.draft {
                body.push(Line::from("A prompt draft will be lost."));
            }
            if stakes.is_none() {
                body.push(Line::from("Nothing is running any more."));
            }
            body.feedback();
            push_too_soon(&mut body, app);
            draw_popup(f, " Quit ", body, &confirm_hints(&[("y q", &["quit"])]));
        }
        Mode::ConfirmStop { path } => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut body = PopupBody::default();
            body.push(Line::from(vec![
                "Stop Claude in ".into(),
                name.into_owned().bold(),
                "?".into(),
            ]));
            body.feedback();
            push_too_soon(&mut body, app);
            draw_popup(
                f,
                " Stop Claude ",
                body,
                &confirm_hints(&[("y", &["stop"])]),
            );
        }
        // Drawn below: it notes in `app` how far it can scroll.
        Mode::Help | Mode::Normal => {}
    }
    if matches!(app.mode, Mode::Help) {
        draw_help(f, app);
    }
    if let Some(rail) = areas.rail {
        unscale_covered_rail(f, app, rail);
    }
}

/// The hint for "any other key cancels" on every confirmation popup.
const CANCEL: (&str, &str) = ("", "other keys cancel");

/// A confirmation's hints, longest first, for its `keys`, each with what
/// it does in ways from longest to shortest: every key, then that the
/// others cancel, each said shorter step by step. The last says that `esc`
/// cancels, which stays true where the border leaves out keys between the
/// first and it (see `fit_hints`), as "other keys" would not. On the
/// narrowest borders, `esc` and then the keys go without their words.
fn confirm_hints<'a>(keys: &[(&'a str, &[&'a str])]) -> Vec<Vec<(&'a str, &'a str)>> {
    let steps = keys.iter().map(|(_, says)| says.len()).max().unwrap_or(1);
    let at = |step: usize| -> Vec<(&'a str, &'a str)> {
        keys.iter()
            .map(|&(key, says)| (key, says[step.min(says.len() - 1)]))
            .collect()
    };
    let mut hints = vec![];
    for step in 0..steps {
        hints.push([at(step), vec![CANCEL]].concat());
        hints.push([at(step), vec![("", "others cancel")]].concat());
    }
    hints.push([at(steps - 1), vec![("esc", "cancel")]].concat());
    // Narrower, the keys alone, `esc` first, as it reads as cancel by
    // itself: on a narrow screen both ways out stay named.
    hints.push([at(steps - 1), vec![("esc", "")]].concat());
    let bare: Vec<_> = keys.iter().map(|&(key, _)| (key, "")).collect();
    hints.push([bare, vec![("esc", "")]].concat());
    hints
}

/// A confirmation popup ignored its key as too soon after opening: say so
/// in the popup, so the key press doesn't seem lost.
fn push_too_soon(body: &mut PopupBody, app: &App) {
    if let Some(c) = app.too_soon {
        body.gap();
        body.push(Line::from(vec![
            "⏸ ".into(),
            Span::styled(c.to_string(), Style::new().bold()),
            if app.popup_changed {
                " came just as this changed; press it again.".into()
            } else {
                " came just as this opened; press it again.".into()
            },
        ]));
    }
}

/// Key, description. `{key}` is replaced by the focus key, `{opens}` by
/// where Enter starts Claude. Keys that go with "·"-separated actions are
/// two spaces apart; alternatives for one action, one.
///
/// The keys both panels share, first in help, before the shown panel's own.
const MOVE_KEYS: &[(&str, &str)] = &[
    ("1  2", "show Worktrees · PRs/MRs (or click the rail)"),
    ("j k  ↑ ↓", "move · g G first / last"),
    ("J K  ⇥ ⇧⇥", "next / previous repository"),
];

/// The Worktrees panel's own keys.
const WORKTREES_KEYS: &[(&str, &str)] = &[
    ("⏎  l  →", "focus Claude, or start it {opens}"),
    ("{key}", "switch focus: sidebar ⇄ pane"),
    ("n", "new worktree from a prompt"),
    ("o", "open Claude in a new Ghostty window"),
    ("w", "⏎ opens: pane ⇄ Ghostty window"),
    ("x", "stop / close Claude here"),
    ("d", "remove worktree · untrack repository"),
    ("a  r", "add a repository · refresh"),
    ("PgUp PgDn", "scroll the Claude pane"),
    ("⇧Home End", "scroll it to its top · end"),
];

/// The PRs/MRs panel's own keys.
const PRS_KEYS: &[(&str, &str)] = &[
    ("⏎  l  →", "open in the browser"),
    ("a  r", "add a repository · read PRs/MRs again"),
    ("PgUp PgDn", "scroll the details"),
    ("⇧Home End", "scroll them to their top · end"),
    ("wheel", "move in the list · scroll the details"),
];

/// Last of the shown panel's keys.
const LEAVE_KEYS: &[(&str, &str)] = &[("?  q  ⌃C", "help · quit")];

const PROMPT_KEYS: &[(&str, &str)] = &[
    ("⇧⏎  ⌥⏎  \\⏎", "newline"),
    ("⌃U", "clear"),
    ("← → ↑ ↓", "move · ⌃A ⌃E line start / end"),
    ("⌃W  ⌥⌫", "delete word"),
    ("⇥", "complete a folder (repository path)"),
];

const PANE_KEYS: &[(&str, &str)] = &[
    ("⌥J  ⌥K", "next / previous worktree, past repo rows"),
    ("⌥⇧J  ⌥⇧K", "next / previous repository"),
    ("⌥ + key", "g G l n x d a r ? q, as in the list"),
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
    ("{rail}", "rail: Worktrees · PRs/MRs (▌ = shown)"),
    ("!  ✗  ✓", "on the rail: a Claude needs you · error · done"),
    ("● ○  ◆ ◇", "changes · clean (◆ ◇: main worktree)"),
    ("⊘  ✗", "folder missing · error"),
    ("✎  ⎇", "PR/MR: draft · a worktree is on its branch"),
    ("⠹  !  ◌", "working · needs you · stopping"),
    ("✓  ◉  ■", "turn done · ready · exited"),
    ("y", "confirm"),
    ("f", "remove anyway, losing what the popup lists"),
    ("y", "where only f confirms: says why"),
    ("q", "quit, on the quit popup"),
    ("", "any other key, or one with ⌥ ⌃, cancels"),
    ("", "⌃C and esc back out of any popup"),
    // A no-break space: the number and its unit stay on one line.
    ("", "y q f count after 0.4\u{a0}s"),
];

/// The width of the help's key column.
const HELP_KEY_WIDTH: usize = 12;

/// The help is in two columns where its descriptions get this many; on
/// narrower help each key goes on a line of its own, its description under
/// it, so descriptions aren't wrapped a word or two to a line.
const HELP_DESC_MIN: usize = 18;

/// The help text: the shown panel's keys, the other panel's own, the
/// pane's, the icons and the prompt's. Descriptions wider than `width`
/// less the key column wrap under themselves, keeping the two columns.
/// The rail's icons are named as `scaled_text` draws them.
fn help_lines(
    panel: Panel,
    focus_key: &str,
    open_in_window: bool,
    scaled_text: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let accent = Style::new().fg(ACCENT).bold();
    let rail = if scaled_text {
        Panel::ALL.map(rail_icon).join("  ")
    } else {
        Panel::ALL.map(|p| rail_art(p)[0]).join("  ")
    };
    let key_text = |key: &str| key.replace("{key}", focus_key).replace("{rail}", &rail);
    let opens = if open_in_window {
        "in a Ghostty window"
    } else {
        "in the pane"
    };
    let columns = width.saturating_sub(HELP_KEY_WIDTH) >= HELP_DESC_MIN;
    let rows = |&(key, desc): &(&str, &str)| {
        let desc = desc.replace("{opens}", opens);
        let key = key_text(key);
        if !columns {
            // The key, then its description indented under it.
            let indent = VALUE_INDENT;
            let desc_width = width.saturating_sub(indent.width()).max(1);
            let key = (!key.is_empty()).then(|| Line::from(Span::styled(key, accent)));
            return key
                .into_iter()
                .chain(
                    wrap_words(&desc, desc_width)
                        .into_iter()
                        .map(|part| Line::from(format!("{indent}{part}"))),
                )
                .collect::<Vec<_>>();
        }
        let desc_width = width.saturating_sub(HELP_KEY_WIDTH).max(1);
        let mut key = Some(format!("{key:<HELP_KEY_WIDTH$}"));
        wrap_words(&desc, desc_width)
            .into_iter()
            .map(|part| {
                let key = key.take().unwrap_or_else(|| " ".repeat(HELP_KEY_WIDTH));
                Line::from(vec![Span::styled(key, accent), Span::raw(part)])
            })
            .collect::<Vec<_>>()
    };
    let shown = |own| [MOVE_KEYS, own, LEAVE_KEYS].concat();
    let sections: [(&str, Vec<(&str, &str)>); 5] = match panel {
        Panel::Worktrees => [
            ("On Worktrees", shown(WORKTREES_KEYS)),
            ("In the Claude pane", PANE_KEYS.to_vec()),
            ("On PRs/MRs (press 2)", PRS_KEYS.to_vec()),
            ("Icons and confirmations", LEGEND.to_vec()),
            ("In a prompt", PROMPT_KEYS.to_vec()),
        ],
        Panel::Prs => [
            ("On PRs/MRs", shown(PRS_KEYS)),
            ("On Worktrees (press 1)", WORKTREES_KEYS.to_vec()),
            ("In the Claude pane", PANE_KEYS.to_vec()),
            ("Icons and confirmations", LEGEND.to_vec()),
            ("In a prompt", PROMPT_KEYS.to_vec()),
        ],
    };
    let mut lines: Vec<Line> = vec![];
    for (title, keys) in sections {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(title.bold()));
        lines.extend(keys.iter().flat_map(rows));
    }
    lines
}

/// `line` in lines of at most `width` columns, broken between words and
/// keeping its spans' styles. A word wider than a line is broken where it
/// reads best (see `break_word`) rather than wherever the line ends.
fn wrap_line(line: &Line, width: usize) -> Vec<Line<'static>> {
    wrap_hanging(line, width, 0)
}

/// `wrap_line` with the lines after the first `indent` columns in, under
/// the text after a mark such as `⚠ `.
fn wrap_hanging(line: &Line, width: usize, indent: usize) -> Vec<Line<'static>> {
    // Its words, each in styled pieces, as a word may run across spans.
    let mut words: Vec<Vec<Span<'static>>> = vec![vec![]];
    for span in &line.spans {
        for (i, part) in span.content.split(' ').enumerate() {
            if i > 0 {
                words.push(vec![]);
            }
            if !part.is_empty() {
                let word = words.last_mut().expect("never empty");
                word.push(Span::styled(part.to_string(), span.style));
            }
        }
    }
    let room = width.saturating_sub(indent).max(1);
    let mut lines: Vec<Vec<Span<'static>>> = vec![vec![]];
    // Columns used on the last line, and whether a word is on it yet (a
    // leading space is a word too, an empty one).
    let (mut used, mut started) = (0, false);
    for word in words.into_iter().flat_map(|w| break_spans(w, room)) {
        let w: usize = word.iter().map(Span::width).sum();
        if started && used + 1 + w > width {
            // Spaces never start a line: where they don't fit, they go.
            if w == 0 {
                continue;
            }
            lines.push(if indent > 0 {
                vec![Span::raw(" ".repeat(indent))]
            } else {
                vec![]
            });
            (used, started) = (indent, false);
        }
        let last = lines.last_mut().expect("never empty");
        if started {
            last.push(Span::raw(" "));
            used += 1;
        }
        last.extend(word);
        used += w;
        started = true;
    }
    lines
        .into_iter()
        .map(|spans| Line::from(spans).style(line.style))
        .collect()
}

/// A word in styled pieces, broken into words of at most `width` columns
/// as `break_word` breaks its text.
fn break_spans(word: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    let text: String = word.iter().map(|s| s.content.as_ref()).collect();
    if text.width() <= width {
        return vec![word];
    }
    // Each piece's spans: the parts of the word's spans in its byte range.
    let mut out = vec![];
    let mut start = 0;
    for piece in break_word(&text, width.max(1)) {
        let end = start + piece.len();
        let mut spans = vec![];
        let mut at = 0;
        for span in &word {
            let (from, to) = (at, at + span.content.len());
            at = to;
            let (a, b) = (from.max(start), to.min(end));
            if a < b {
                spans.push(Span::styled(
                    span.content[a - from..b - from].to_string(),
                    span.style,
                ));
            }
        }
        out.push(spans);
        start = end;
    }
    out
}

/// `text` in lines of at most `width` columns, broken between words. A
/// word wider than that gets a line of its own (and is cut when drawn).
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split(' ') {
        let line = lines.last_mut().expect("never empty");
        if line.is_empty() {
            line.push_str(word);
        } else if Line::from(format!("{line} {word}")).width() <= width {
            line.push(' ');
            line.push_str(word);
        } else if !word.is_empty() {
            // Spaces never start a line: where they don't fit, they go.
            lines.push(word.to_string());
        }
    }
    lines
}

/// The help popup, above the status bar with a margin row above and below.
/// On a screen too short for all of it, it scrolls (see
/// `App::help_scroll`) and shows a scrollbar on its right border.
fn draw_help(f: &mut Frame, app: &mut App) {
    let screen = f.area();
    let above_status = above_status(screen);
    let (panel, focus_key, window) = (app.panel, app.focus_key.label(), app.open_in_window);
    let scaled = app.scaled_text;
    let width = popup_fit_width(
        screen.width,
        &help_lines(panel, focus_key, window, scaled, usize::MAX),
        HELP_HINT,
    );
    let lines = help_lines(
        panel,
        focus_key,
        window,
        scaled,
        usize::from(width.saturating_sub(POPUP_CHROME)),
    );
    let total = lines.len() as u16;
    let text = Paragraph::new(lines);
    let height = (total + 2).min(above_status.height.saturating_sub(2));
    let rows = height.saturating_sub(2);
    let max = total.saturating_sub(rows);
    app.help_view = (rows, max);
    app.help_scroll = app.help_scroll.min(max);
    // Its longest hint that fits, so how to close it always shows.
    let hints: &[&[(&str, &str)]] = if max > 0 {
        &[HELP_SCROLL_HINT, HELP_SCROLL_HINT_SHORT, HELP_CLOSE_HINT]
    } else {
        &[HELP_HINT, HELP_CLOSE_HINT]
    };
    let area = centered(above_status, width, height);
    let hints: Vec<Vec<(&str, &str)>> = hints.iter().map(|h| h.to_vec()).collect();
    let hint = pick_hint(&hints, area.width);
    clear_popup(f, area);
    let block = popup_block(" Help ", &hint, area.width).padding(Padding::horizontal(1));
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
const HELP_SCROLL_HINT: &[(&str, &str)] = &[("↑↓ j k", "scroll"), ("", "other keys close")];
const HELP_SCROLL_HINT_SHORT: &[(&str, &str)] = &[("↑↓", "scroll"), ("", "other keys close")];
/// Where no other fits: how to close it, which matters most.
const HELP_CLOSE_HINT: &[(&str, &str)] = &[("esc", "close")];

/// A session at `path` is running (so removing it would stop Claude).
fn running_at(app: &App, path: &Path) -> bool {
    app.sessions.get(path).is_some_and(PaneSession::is_running)
}

/// The sidebar's one-cell version of `session_state`, which takes the
/// git icon's place. Two things differ: a bell rung while elsewhere
/// (`attention`) shows as "needs you" too, and a finished turn's ✓ or ✗
/// goes back to ◉ once seen, so the badge only calls for what's new. How
/// a session ended, or that it's working, comes first.
fn badge(app: &App, s: &PaneSession) -> Span<'static> {
    let ended = matches!(s.state, State::Exited(_));
    if s.attention && !ended && !s.working() {
        Span::styled("!", Style::new().yellow().bold())
    } else if s.is_running() && s.activity == Activity::Idle && !s.unseen {
        Span::styled("◉", READY)
    } else {
        let (glyph, _, style) = session_state(app, s);
        Span::styled(glyph, style)
    }
}

/// Marks the sidebar's selected row, a space after it; other rows get as
/// many spaces.
const SELECTED: &str = "▌";

fn draw_sidebar(f: &mut Frame, app: &mut App, area: Rect) {
    let compact = area.width < 22;
    // Borders, the highlight symbol and its space, and a column of gutter
    // on the right.
    let room = usize::from(area.width).saturating_sub(2 + SELECTED.width() + 1 + 1);
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| match *row {
            Row::Repo(r) => {
                let repo = &app.repos[r];
                let flag = if repo.error.is_some() { 2 } else { 0 };
                // A compact sidebar keeps the count where the name fits
                // whole beside it.
                let suffix = format!(" ({})", repo.worktrees.len());
                let suffix = if compact && repo.name().width() + suffix.width() + flag > room {
                    String::new()
                } else {
                    suffix
                };
                let name_room = room.saturating_sub(suffix.width() + flag);
                let mut spans = vec![
                    Span::styled(
                        ellipsize_end(&repo.name(), name_room),
                        Style::new().fg(ACCENT).bold(),
                    ),
                    Span::styled(suffix, Style::new().dim()),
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
                // sidebars drop unless a session badge hides the icon). ✗
                // is kept for errors.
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
                // One icon: Claude's state while it has a session, else git's.
                let session = app.sessions.get(&wt.path);
                // A badge hides the filled icon, so the +N stays to show
                // the changes.
                let show_plus = !compact || session.is_some();
                let suffix = match wt.changed.filter(|_| dirty && show_plus) {
                    Some(n) => format!(" +{n}"),
                    None if wt.prunable && !compact => " missing".into(),
                    None => String::new(),
                };
                let icon = match session {
                    Some(s) => badge(app, s),
                    None => Span::styled(icon, style),
                };
                let label_room = room.saturating_sub(2 + suffix.width());
                let spans = vec![
                    icon,
                    Span::raw(" "),
                    // The end often tells names apart (a "-2" suffix).
                    Span::raw(ellipsize_name(&label, label_room)),
                    Span::styled(suffix, Style::new().dim()),
                ];
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    draw_list(
        f,
        area,
        " Worktrees ",
        items,
        &mut app.list,
        app.focus == Focus::Sidebar,
    );
}

/// A sidebar panel's frame and rows: the shared look of the Worktrees and
/// PRs/MRs panels. Without rows it says there are no repositories.
fn draw_list(
    f: &mut Frame,
    area: Rect,
    title: &'static str,
    items: Vec<ListItem>,
    state: &mut ListState,
    focused: bool,
) {
    let block = panel(focused).title(title.bold());

    if items.is_empty() {
        let p = Paragraph::new(vec![
            Line::from("No repositories"),
            Line::default(),
            hint_line(&[("a", "add one")], false),
        ])
        .block(block.padding(Padding::horizontal(1)))
        .wrap(Wrap { trim: false });
        f.render_widget(p, area);
        return;
    }

    // While the pane has the keys, the selection stays visible but quiet.
    // The marker itself is never reversed, which would notch it.
    let (highlight, mark) = if focused {
        (
            Modifier::REVERSED | Modifier::BOLD,
            Style::new().not_reversed(),
        )
    } else {
        (Modifier::BOLD, Style::new().dim())
    };
    let symbol = Line::from(vec![Span::styled(SELECTED, mark), Span::raw(" ")]);
    // Always: rows keep their place whether or not one is selected.
    let len = items.len();
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(highlight))
        .highlight_symbol(symbol)
        .highlight_spacing(HighlightSpacing::Always);
    // The list only scrolls as far as it must to show the selection, so
    // after the window grows it would stay scrolled with room to spare
    // below: show as many rows as fit.
    let visible = usize::from(area.height.saturating_sub(2));
    let most = len.saturating_sub(visible);
    if state.offset() > most {
        *state.offset_mut() = most;
    }
    f.render_stateful_widget(list, area, state);
}

/// The rail: one icon per panel, the active one marked by `▌` beside it
/// and drawn reversed and bold, so it is told apart without colour. While
/// the PRs/MRs panel hides the sessions, the Worktrees icon has their news
/// beside it (`rail_news`).
fn draw_rail(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().dim());
    f.render_widget(block, area);
    for (panel, r) in rail_icons(area) {
        let shown = panel == app.panel;
        let style = if shown {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::new().dim()
        };
        // Beside the icon's top row: the marker, or the sessions' news.
        let mark = |row: u16| {
            if shown {
                Span::styled(SELECTED, Style::new().bold())
            } else if row == 0 && panel == Panel::Worktrees {
                rail_news(app).unwrap_or_else(|| Span::raw(" "))
            } else {
                Span::raw(" ")
            }
        };
        let big = r.height == 2;
        let lines: Vec<Line> = if big && app.scaled_text {
            (0..2).map(|row| Line::from(mark(row))).collect()
        } else if big {
            rail_art(panel)
                .into_iter()
                .zip(0..)
                .map(|(art, row)| Line::from(vec![mark(row), Span::styled(art, style)]))
                .collect()
        } else {
            vec![Line::from(vec![
                mark(0),
                Span::styled(rail_icon(panel), style),
            ])]
        };
        f.render_widget(Paragraph::new(lines), r);
        if big && app.scaled_text {
            // The terminal draws the 2x2 block from its top-left cell; the
            // diff writes that cell and passes over the rest.
            let buf = f.buffer_mut();
            let (x, y) = (r.x + 1, r.y);
            buf[(x, y)]
                .set_symbol(&scaled(rail_icon(panel)))
                .set_style(style)
                .set_diff_option(CellDiffOption::ForcedWidth(TWO));
            for x in x..x + 2 {
                buf[(x, y + 1)].set_diff_option(CellDiffOption::Skip);
            }
        }
    }
}

/// Puts back as blanks what is left of a scaled rail icon (see
/// `draw_rail`) where something drawn after the rail, a popup, covers part
/// of it: the terminal would draw the whole block over it otherwise, and a
/// popup's cells written into its lower row would land past it.
fn unscale_covered_rail(f: &mut Frame, app: &App, rail: Rect) {
    if !app.scaled_text {
        return;
    }
    let buf = f.buffer_mut();
    for (panel, r) in rail_icons(rail) {
        if r.height != 2 {
            continue;
        }
        let (x, y) = (r.x + 1, r.y);
        let top = &buf[(x, y)];
        let whole = top.symbol() == scaled(rail_icon(panel))
            && top.diff_option == CellDiffOption::ForcedWidth(TWO)
            && (x..x + 2).all(|x| buf[(x, y + 1)].diff_option == CellDiffOption::Skip);
        if whole {
            continue;
        }
        let ours = |c: &Cell| {
            matches!(
                c.diff_option,
                CellDiffOption::Skip | CellDiffOption::ForcedWidth(_)
            )
        };
        for (cx, cy) in [(x, y), (x, y + 1), (x + 1, y + 1)] {
            if ours(&buf[(cx, cy)]) {
                buf[(cx, cy)].reset();
            }
        }
    }
}

const TWO: NonZeroU16 = NonZeroU16::new(2).unwrap();

/// The Worktrees panel's badges that are news for the rail, the most
/// pressing first: needs you, error, done.
pub const RAIL_NEWS: [&str; 3] = ["!", "✗", "✓"];

/// The sessions' news: the most pressing of their badges in `RAIL_NEWS`;
/// `None` when there is none.
fn rail_news(app: &App) -> Option<Span<'static>> {
    app.sessions
        .values()
        .map(|s| badge(app, s))
        .filter_map(|b| Some((RAIL_NEWS.iter().position(|&g| b.content == g)?, b)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, b)| b)
}

/// The PRs/MRs panel: a header per tracked repository, its note when it
/// has one (a row of its own, never selected), then its PRs/MRs. A header whose read is running while an
/// earlier list is shown has a spinner after its count.
fn draw_prs(f: &mut Frame, app: &mut App, area: Rect) {
    // As the Worktrees panel's rows have it.
    let room = usize::from(area.width).saturating_sub(2 + SELECTED.width() + 1 + 1);
    // PRs/MRs' local marks line up just after the longest row, not at the
    // list's far edge, away from the titles they mark.
    let pr_room = app
        .pr_rows
        .iter()
        .filter_map(|row| match *row {
            PrRow::Pr(r, p) => app.pr(r, p).map(|pr| pr_item_width(pr) + LOCAL.width() + 1),
            _ => None,
        })
        .max()
        .unwrap_or(room)
        .min(room);
    let items: Vec<ListItem> = app
        .pr_rows
        .iter()
        .map(|row| match *row {
            PrRow::Repo(r) => {
                let repo = &app.repos[r];
                let result = app.prs.get(&repo.root);
                // A count only where there is a list to count: an empty
                // one's note says it.
                let count = match result {
                    Some(RepoPrs::Prs { prs, more, .. }) if !prs.is_empty() => {
                        format!(" ({}{})", prs.len(), if *more { "+" } else { "" })
                    }
                    _ => String::new(),
                };
                // A re-read's spinner takes the count's place (the note's
                // says it for a first read). The name gets the room left by
                // the wider of the two, so it isn't cut more while it shows.
                let spin = format!(" {}", spinner(app));
                let reserve = count.width().max(spin.width());
                let name_room = if repo.name().width() + reserve <= room {
                    room
                } else {
                    room - reserve.min(room)
                };
                let suffix = if result.is_some() && app.pr_read_pending(r) {
                    Span::styled(spin, Style::new().fg(ACCENT))
                } else {
                    Span::styled(count, Style::new().dim())
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        ellipsize_end(&repo.name(), name_room),
                        Style::new().fg(ACCENT).bold(),
                    ),
                    suffix,
                ]))
            }
            PrRow::Note(r) => {
                let result = app.prs.get(&app.repos[r].root);
                let failed = matches!(result, Some(RepoPrs::Failed(_)));
                let style = if failed {
                    Style::new().red()
                } else {
                    Style::new().dim()
                };
                let note = app.pr_note(r).unwrap_or_default();
                if result.is_none() && app.pr_read_pending(r) {
                    // A first read: its spinner where a PR's draft mark is.
                    let spin = format!("  {} ", spinner(app));
                    let room = room.saturating_sub(spin.width());
                    ListItem::new(Line::from(vec![
                        Span::styled(spin, Style::new().fg(ACCENT)),
                        Span::styled(ellipsize_end(&note, room), style),
                    ]))
                } else {
                    // A failure is marked as errors are everywhere, so it
                    // doesn't rest on red.
                    let mark = if failed { "✗ " } else { "" };
                    ListItem::new(Line::from(Span::styled(
                        ellipsize_end(&format!("  {mark}{note}"), room),
                        style,
                    )))
                }
            }
            PrRow::Pr(r, p) => match app.pr(r, p) {
                Some(pr) => pr_item(pr, is_local(app, r, pr), pr_room),
                None => ListItem::new(Line::default()),
            },
        })
        .collect();
    // The list scrolls only as far as the selection: a selected header
    // brings its note into view too.
    let visible = usize::from(area.height.saturating_sub(2));
    if let Some(i) = app.pr_list.selected()
        && matches!(app.pr_rows.get(i + 1), Some(PrRow::Note(_)))
        && visible >= 2
        && i + 2 > app.pr_list.offset() + visible
    {
        *app.pr_list.offset_mut() = i + 2 - visible;
    }
    draw_list(
        f,
        area,
        " PRs/MRs ",
        items,
        &mut app.pr_list,
        app.focus == Focus::Sidebar,
    );
}

/// The draft mark, a shape so it never rests on colour.
const DRAFT: &str = "✎";

/// A local worktree has the PR/MR's source branch.
const LOCAL: &str = "⎇";

/// A worktree of repo `r` is on `pr`'s source branch. A fork's branch is
/// never one: it only shares the name (typically `main`).
fn is_local(app: &App, r: usize, pr: &PullRequest) -> bool {
    pr.fork.is_none()
        && app.repos[r]
            .worktrees
            .iter()
            .any(|w| w.branch.as_deref() == Some(pr.source.as_str()))
}

/// A PR/MR's `#number ` (GitHub) or `!iid ` (GitLab), as its row has it.
fn pr_number(pr: &PullRequest) -> String {
    format!("{}{} ", pr.forge.sign(), pr.number)
}

/// The columns a PR/MR's row takes whole, without its local mark.
fn pr_item_width(pr: &PullRequest) -> usize {
    2 + pr_number(pr).width() + pr.shown_title().width()
}

/// A PR/MR's row within `room` columns: the draft mark (or a gap of the
/// same width, so numbers line up), `#number` (GitHub) or `!iid` (GitLab),
/// the title (without a draft's `Draft:`), and the local mark at the end of
/// the room, so the marks of rows given the same room line up. The title
/// keeps at least `MIN_TITLE` columns before the local mark, which gives
/// way first.
fn pr_item(pr: &PullRequest, local: bool, room: usize) -> ListItem<'static> {
    const MIN_TITLE: usize = 3;
    let number = pr_number(pr);
    let draft = if pr.draft { DRAFT } else { " " };
    let title_room = room.saturating_sub(2 + number.width());
    let mark = if local && title_room >= MIN_TITLE + 2 {
        format!(" {LOCAL}")
    } else {
        String::new()
    };
    let title_room = title_room - mark.width().min(title_room);
    let title = ellipsize_words(pr.shown_title(), title_room);
    let pad = if mark.is_empty() {
        String::new()
    } else {
        " ".repeat(title_room.saturating_sub(title.width()))
    };
    let title_style = if pr.draft {
        Style::new().dim()
    } else {
        Style::new()
    };
    ListItem::new(Line::from(vec![
        Span::raw(format!("{draft} ")),
        Span::styled(number, Style::new().dim()),
        Span::styled(title, title_style),
        Span::raw(pad),
        Span::styled(mark, Style::new().fg(ACCENT)),
    ]))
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

/// The pane's title within `room` columns: `name` and its `plus` (the
/// changed files) first, cutting the name if need be, then each of
/// `extras` after a "·" while they fit whole.
fn pane_title(name: &str, plus: &str, extras: &[String], room: usize) -> String {
    let plus_width = plus.width();
    // Cut the name rather than the +N, unless that leaves too little of it.
    let mut title = if name.width() + plus_width <= room || room < plus_width + 4 {
        ellipsize_name(&format!("{name}{plus}"), room)
    } else {
        format!("{}{plus}", ellipsize_name(name, room - plus_width))
    };
    for extra in extras {
        let part = format!(" · {extra}");
        if title.width() + part.width() > room {
            break;
        }
        title.push_str(&part);
    }
    title
}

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

/// The shown Claude session in a bordered terminal.
fn draw_session(f: &mut Frame, app: &App, area: Rect) {
    let Some(s) = app.shown_session() else {
        return;
    };
    let focused = app.focus == Focus::Pane;
    let wt = app
        .repos
        .iter()
        .flat_map(|r| &r.worktrees)
        .find(|w| w.path == s.path);
    let history = s.history_len();
    let parser = s.lock();
    let screen = parser.screen();

    let name = crate::app::path_name(&s.path);
    let plus = wt
        .and_then(|wt| wt.changed)
        .filter(|&n| n > 0)
        .map(|n| format!(" +{n}"))
        .unwrap_or_default();
    // Less important parts come later and are only shown whole.
    let mut extras = vec![];
    if let Some(b) = wt.and_then(|wt| wt.branch.as_ref()).filter(|&b| *b != name) {
        extras.push(b.clone());
    }
    if let Some(t) = parser.callbacks().title.as_deref().and_then(topic) {
        extras.push(t.to_string());
    }
    let scrolled = screen.scrollback();
    // While scrolled back, the label says how far; typing returns to live.
    let (glyph, label, state_style) = if scrolled > 0 {
        (
            "↑",
            format!("{} back", count(scrolled, "line")),
            Style::new().fg(ACCENT).bold(),
        )
    } else {
        session_state(app, s)
    };
    // The state label gives way when the title needs the room: to its
    // glyph, then entirely. The title gets the rest, less the corners, a
    // space either side of it and at least one ─ before the state.
    const HEADER_CHROME: usize = 2 + 2 + 1;
    const MIN_TITLE: usize = 12;
    let width = usize::from(area.width);
    let room = |state: &str| width.saturating_sub(HEADER_CHROME + state.width());
    let state = [format!(" {glyph} {label} "), format!(" {glyph} ")]
        .into_iter()
        .find(|state| room(state) >= MIN_TITLE)
        .unwrap_or_default();
    // No key hints on the border: the pane stays minimal, and the status
    // bar's help lists the keys.
    // Where it would be cut to a letter or two, there's no title at all.
    let mut block = panel(focused);
    if room(&state) >= 4 {
        let title = pane_title(&name, &plus, &extras, room(&state));
        block = block.title(Span::styled(format!(" {title} "), Style::new().bold()));
    }
    let block = block.title_top(Line::from(Span::styled(state, state_style)).right_aligned());
    let inner = block.inner(area);
    f.render_widget(block, area);

    if !fits(&inner) {
        f.render_widget(Paragraph::new(too_small(inner)), inner);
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
        let keys: &[(&str, &str)] = if focused {
            &[("⏎", "restart"), ("x", "close"), ("esc", "sidebar")]
        } else {
            &[("⏎", "restart"), ("x", "close")]
        };
        // Claude clears its screen when it exits normally: rather than an
        // empty pane, say what happened, with the keys underneath.
        if screen.contents().trim().is_empty() {
            let (glyph, label, style) = session_state(app, s);
            let lines = vec![
                Line::from(Span::styled(format!("{glyph} Claude {label}"), style)),
                Line::default(),
                hint_line(keys, false),
            ];
            let y = inner.y + inner.height.saturating_sub(lines.len() as u16) / 2;
            let area = Rect {
                y,
                height: (lines.len() as u16).min(inner.bottom() - y),
                ..inner
            };
            f.render_widget(Paragraph::new(lines).centered(), area);
            return;
        }
        // The header says how it ended; the pane has no key hints, so the
        // banner names what can be done now.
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
        // Patched onto each span, whose own colour would otherwise win.
        let mut banner = hint_line(keys, true);
        for span in &mut banner.spans {
            span.style = span.style.patch(style);
        }
        f.render_widget(Clear, last);
        f.render_widget(Paragraph::new(banner).style(style), last);
    }
}

/// What a pane too small for Claude says in `area`, in its longest form
/// that fits whole, a word never split: on one line, or its two parts
/// wrapped, or just "Too small"; nothing where even that doesn't fit.
fn too_small(area: Rect) -> Vec<Line<'static>> {
    let (width, height) = (usize::from(area.width), usize::from(area.height));
    let wrapped = |parts: &[&str]| -> Vec<String> {
        parts.iter().flat_map(|p| wrap_words(p, width)).collect()
    };
    [
        vec!["Too small - enlarge the window".to_string()],
        [
            vec!["Too small -".to_string()],
            wrapped(&["enlarge the window"]),
        ]
        .concat(),
        wrapped(&["Too small"]),
    ]
    .into_iter()
    .find(|lines| lines.len() <= height && lines.iter().all(|l| l.width() <= width))
    .unwrap_or_default()
    .into_iter()
    .map(Line::from)
    .collect()
}

/// The pane's state: a glyph, a label and their colour, for what Claude
/// is doing, or how its last turn or the session ended.
fn session_state(app: &App, s: &PaneSession) -> (&'static str, String, Style) {
    match &s.state {
        State::Running => match s.activity {
            Activity::Busy => (
                spinner(app),
                "working".into(),
                Style::new().fg(ACCENT).bold(),
            ),
            Activity::Waiting => ("!", "needs you".into(), Style::new().yellow().bold()),
            Activity::Idle => match s.last_turn {
                Some(Outcome::Done) => ("✓", "done".into(), Style::new().green().bold()),
                Some(Outcome::Error) => ("✗", "error".into(), Style::new().red().bold()),
                None => ("◉", "ready".into(), READY),
            },
        },
        State::Stopping => ("◌", "stopping…".into(), Style::new().dim()),
        State::Exited(info) if info.success => ("■", info.describe(), Style::new().dim()),
        State::Exited(info) => ("✗", info.describe(), Style::new().red().bold()),
    }
}

/// Width of the label column in both Details panels, so they line up.
const LABEL: usize = 10;

/// A dim label padded to the `LABEL` column.
fn label(s: &'static str) -> Span<'static> {
    Span::styled(format!("{s:<LABEL$}"), Style::new().dim())
}

fn draw_details(f: &mut Frame, app: &mut App, area: Rect) {
    let block = details_block(area.width);
    let room = usize::from(block.inner(area).width);
    // A field as the PRs/MRs details have them: beside its label, or under
    // it where that is too narrow, cut by `cut` where it fits neither way.
    let field = |name, value: &str, cut: fn(&str, usize) -> String, style: Style| {
        let mut lines = field_lines(name, &[value.to_string()], room, cut);
        if let Some(span) = lines.last_mut().and_then(|l| l.spans.last_mut()) {
            span.style = style;
        }
        lines
    };
    let mut lines: Vec<Line> = vec![];
    // What can be done here, kept in view under `lines`.
    let mut hints: Vec<(&str, &str)> = vec![];

    match app.selected_row() {
        None if app.repos.is_empty() => {
            // The sidebar offers `a`; this says what it leads to.
            lines.push(Line::from("Getting started".bold().fg(ACCENT)));
            lines.push(Line::default());
            lines.push(Line::from(
                "Add a repository (a), then press n to start a task.",
            ));
        }
        None => {}
        Some(Row::Repo(r)) => {
            let repo = &app.repos[r];
            lines.push(title_line(&repo.name()));
            lines.push(Line::default());
            lines.extend(field(
                "path",
                &tilde(&repo.root),
                ellipsize_start,
                Style::new(),
            ));
            lines.extend(field(
                "worktrees",
                &repo.worktrees.len().to_string(),
                ellipsize_end,
                Style::new(),
            ));
            if let Some(e) = &repo.error {
                lines.push(Line::default());
                lines.push(Line::from(format!("✗ {e}").red()));
            }
            hints.push(("n", "new worktree from a prompt"));
            hints.push((
                "⏎",
                if app.open_in_window {
                    "open Claude in its main worktree, in a new Ghostty window"
                } else {
                    "open Claude in its main worktree"
                },
            ));
        }
        Some(Row::Worktree(r, w)) => {
            let wt = app.repos[r].worktrees[w].clone();
            let d = app.details(r, w);
            lines.push(Line::from(
                ellipsize_name(&wt.name(), room).bold().fg(ACCENT),
            ));
            lines.push(Line::default());
            let plain = Style::new();
            lines.extend(field(
                "branch",
                wt.branch.as_deref().unwrap_or("(detached)"),
                ellipsize_end,
                plain,
            ));
            lines.extend(field("path", &tilde(&wt.path), ellipsize_start, plain));
            lines.extend(field("HEAD", &wt.head, ellipsize_end, plain));
            if let Some(c) = &d.last_commit {
                lines.extend(field("commit", c, ellipsize_end, plain));
            }
            let (changes, style) = match wt.changed {
                _ if wt.prunable => ("folder missing".into(), Style::new().dim()),
                Some(0) => ("clean".into(), Style::new().green()),
                Some(_) => (
                    format!("uncommitted: {}", wt.changes_text()),
                    Style::new().yellow(),
                ),
                None => ("unknown".into(), Style::new().red()),
            };
            lines.extend(field("status", &changes, ellipsize_end, style));
            let mut flags = vec![];
            if wt.is_main {
                flags.push("main worktree");
            }
            if wt.locked {
                flags.push("locked");
            }
            if wt.unkept {
                flags.push("commits on no branch");
            }
            if !flags.is_empty() {
                lines.extend(field("flags", &flags.join(", "), ellipsize_end, plain));
            }
            if let Some(prompt) = &d.prompt {
                lines.push(Line::default());
                lines.push(heading("Prompt"));
                for l in prompt.lines() {
                    lines.push(Line::from(l.to_string()));
                }
            }
            if wt.prunable {
                // Claude can't start without the folder.
                hints.push((
                    "d",
                    if wt.unkept {
                        "clean up: its commits on no branch are lost"
                    } else {
                        "clean up: git forgets the missing folder"
                    },
                ));
            } else if app.open_in_window {
                hints.push(("⏎", "start Claude in a new Ghostty window"));
            } else {
                hints.push(("⏎", "start Claude in this pane"));
                hints.push(("o", "open Claude in a new Ghostty window"));
            }
        }
    }

    render_details(f, block, area, lines, &hints);
}

/// Details narrower than this inside show nothing: a line would be cut to
/// a few letters, and words split across lines.
const MIN_DETAILS: u16 = 10;

/// A Details panel's frame for a right side `width` columns wide, titled
/// where it has room for content (see `MIN_DETAILS`).
fn details_block(width: u16) -> Block<'static> {
    let block = panel(false).padding(Padding::horizontal(1));
    if block.inner(Rect::new(0, 0, width, 3)).width >= MIN_DETAILS {
        block.title(" Details ".bold())
    } else {
        block
    }
}

/// Draw a Details panel: `lines` wrapped (cut with a note when they don't fit),
/// `hints` (key, action) kept in view under them.
fn render_details(
    f: &mut Frame,
    block: Block,
    area: Rect,
    lines: Vec<Line>,
    hints: &[(&str, &str)],
) {
    render_details_scrolled(f, block, area, lines, hints, None);
}

/// `render_details`, scrolled down `scroll` lines when it is `Some` (the
/// PRs/MRs details, which `PgUp`/`PgDn` scroll: the cut note says so).
/// Gives how many lines a page scrolls each way and how far it scrolls at
/// most (0 when it all fits).
fn render_details_scrolled(
    f: &mut Frame,
    block: Block,
    area: Rect,
    lines: Vec<Line>,
    hints: &[(&str, &str)],
    scroll: Option<u16>,
) -> DetailsView {
    let inner = block.inner(area);
    f.render_widget(block, area);
    let width = inner.width;
    if width < MIN_DETAILS {
        return DetailsView::default();
    }
    let wrap = Wrap { trim: false };
    // Each hint wrapped under its action's start; one with a word too wide
    // for that would be split mid-word, so it goes (they are all in help).
    let hints: Vec<Line> = hints
        .iter()
        .filter(|(key, action)| {
            let indent = if key.is_empty() { 0 } else { key.width() + 1 };
            action
                .split(' ')
                .all(|w| indent + w.width() <= usize::from(width))
        })
        .flat_map(|(key, action)| hint_lines(key, action, usize::from(width)))
        .collect();
    let hints = Paragraph::new(hints).wrap(wrap);
    let hints_height = match hints.line_count(width) as u16 {
        0 => 0,
        // A blank line above them.
        n => n + 1,
    };
    // Wrapped here, so a row is a line, and a word too long for one is
    // broken where it reads best.
    let mut lines: Vec<Line> = lines
        .iter()
        .flat_map(|l| wrap_line(l, usize::from(width)))
        .collect();
    // Details put their content first: on a short screen the key hints
    // (also in help) go rather than take over a quarter of the box from
    // text that doesn't fit.
    let hints_height =
        if lines.len() as u16 + hints_height > inner.height && hints_height * 4 > inner.height {
            0
        } else {
            hints_height
        };
    let room = inner.height.saturating_sub(hints_height);
    // Where leaving out blank lines between paragraphs, the lowest first,
    // lets it all fit, they go rather than what's after them.
    let blanks: Vec<usize> = (1..lines.len())
        .filter(|&i| lines[i].width() == 0)
        .collect();
    let over = (lines.len() as u16).saturating_sub(room);
    if over > 0 && usize::from(over) <= blanks.len() {
        for &i in blanks.iter().rev().take(usize::from(over)) {
            lines.remove(i);
        }
    }
    // Cut unscrolled, it is cut right after text: blank lines at the cut
    // (and above a heading or label the note covers) go, so the note on
    // the last row isn't set apart from the text it cuts. Scrolled details
    // keep them, so pages stay the same.
    let room_rows = usize::from(room);
    while scroll.is_none() && room_rows >= 2 && lines.len() > room_rows {
        let k = room_rows - 2;
        let blank = |i: usize| lines[i].width() == 0;
        let gap = if blank(k) {
            k
        } else if leads(&lines[k]) && k >= 1 && blank(k - 1) {
            k - 1
        } else {
            break;
        };
        if gap == 0 {
            break;
        }
        lines.remove(gap);
    }
    let full_height = lines.len() as u16;
    // The text's row `row` leads into the next.
    let ends_lead = |row: u16| lines.get(usize::from(row)).is_some_and(leads);
    let text = Paragraph::new(lines.clone());
    // A long prompt is cut, with a note saying so, rather than pushing the
    // keys out of view.
    let max_scroll = full_height.saturating_sub(room);
    let scrolled = scroll.unwrap_or(0).min(max_scroll);
    let text = text.scroll((scrolled, 0));
    let text_height = full_height - scrolled;
    let cut = text_height > room;
    let [text_area, hints_area] = Layout::vertical([
        Constraint::Length(text_height.min(room)),
        Constraint::Length(hints_height),
    ])
    .areas(inner);
    f.render_widget(text, text_area);
    // Scrolled down, the first line says what is above, as the last says
    // what is below, where that leaves a line between them.
    let above = scroll.is_some() && scrolled > 0 && text_area.height >= 3;
    // How many lines the bottom note covers.
    let mut covered = 0u16;
    // A single row shows a line rather than only a note about others.
    if cut && text_area.height >= 2 {
        // On the last row, where it ends the text as the hints' blank line
        // or the box's border would.
        let last = Rect {
            y: text_area.bottom() - 1,
            height: 1,
            ..text_area
        };
        f.render_widget(Clear, last);
        covered = 1;
        // It covers a heading or label whose text it cuts, as long as a
        // line above stays in view, leaving its row blank.
        let top = text_area.y + u16::from(above);
        let mut y = last.y;
        // Scrolled, it covers one such line at most, which paging allows
        // for.
        while y > top + 1
            && ends_lead(scrolled + y - 1 - text_area.y)
            && (scroll.is_none() || covered == 1)
        {
            y -= 1;
            covered += 1;
            f.render_widget(Clear, Rect { y, ..last });
        }
        let more = text_height - text_area.height + covered;
        f.render_widget(
            Paragraph::new(cut_note(more, scroll.is_some(), last.width)),
            last,
        );
    }
    if above {
        let first = Rect {
            height: 1,
            ..text_area
        };
        f.render_widget(Clear, first);
        f.render_widget(Paragraph::new(above_note(scrolled + 1, first.width)), first);
    }
    f.render_widget(
        hints,
        Rect {
            y: hints_area.y + 1,
            height: hints_area.height.saturating_sub(1),
            ..hints_area
        },
    );
    // Pages meet: a page down starts with the first line the bottom note
    // covered (the top note now covering the one before it), and a page up
    // ends with the line the top note covered. Its bottom note covers two
    // where that line is a heading or label it can (a line above stays in
    // view), which can't show above it: it shows the line after it again
    // instead.
    let page_up_covers_two = ends_lead(scrolled) && {
        let up = scrolled.saturating_sub(room.saturating_sub(2));
        room >= 3 + u16::from(up > 0 && room >= 3)
    };
    let mut page_down = room.saturating_sub(1 + covered.max(1)).max(1);
    let mut page_up = room
        .saturating_sub(2 + u16::from(page_up_covers_two))
        .max(1);
    // And no page shows only its notes and blank lines: a page down starts
    // past a blank line (under the top note), and a page up whose lines
    // would all be blank goes past them too (under the bottom note).
    let first_shown = |at: u16| at + u16::from(at > 0 && room >= 3);
    let blank_at = |row: u16| lines.get(usize::from(row)).is_some_and(|l| l.width() == 0);
    while scrolled + page_down < max_scroll && blank_at(first_shown(scrolled + page_down)) {
        page_down += 1;
    }
    while scrolled > page_up
        && (first_shown(scrolled - page_up)..(scrolled - page_up + room).saturating_sub(1))
            .all(blank_at)
    {
        page_up += 1;
    }
    DetailsView {
        page_down,
        page_up,
        max: max_scroll,
    }
}

/// A heading over the lines under it in a Details panel.
fn heading(text: &'static str) -> Line<'static> {
    Line::from(text.bold())
}

/// A field's label on a line of its own, over its value.
fn label_line(name: &'static str) -> Line<'static> {
    Line::from(name.dim())
}

/// `line` leads into the next one, as `heading` and `label_line` do: a cut
/// note never leaves it alone above itself.
fn leads(line: &Line) -> bool {
    [heading("x"), label_line("x")].iter().any(|like| {
        line.spans.len() == 1
            && line.spans[0].style == like.spans[0].style
            && line.style == like.style
    })
}

/// A scroll note: `text` dim, and the key that scrolls on in bold, as key
/// hints have it.
fn note_line(text: String, key: Option<&'static str>) -> Line<'static> {
    let mut line = Line::from(text.dim());
    if let Some(key) = key {
        line.push_span(Span::styled(", ", Style::new().dim()));
        line.push_span(Span::styled(key, Style::new().bold()));
    }
    line
}

/// The note for `more` lines cut, naming `PgDn` when it scrolls them into
/// view, in its longest form that fits `width` columns whole.
fn cut_note(more: u16, scrolls: bool, width: u16) -> Line<'static> {
    let lines = count(usize::from(more), "more line");
    let mut forms = vec![];
    if scrolls {
        forms.push((format!("… {lines}"), Some("PgDn")));
    }
    forms.extend([
        (format!("… {lines}"), None),
        (format!("… {more} more"), None),
        (format!("… {more}"), None),
        ("…".into(), None),
    ]);
    fit_note(forms, width)
}

/// The note for `above` lines scrolled out of view at the top, naming
/// `PgUp`, in its longest form that fits `width` columns whole.
fn above_note(above: u16, width: u16) -> Line<'static> {
    let lines = count(usize::from(above), "line");
    fit_note(
        vec![
            (format!("… {lines} above"), Some("PgUp")),
            (format!("… {lines} above"), None),
            (format!("… {above} above"), None),
            (format!("… {above}"), None),
            ("…".into(), None),
        ],
        width,
    )
}

/// The first of `forms` (longest first) whose note fits `width` columns,
/// else the last.
fn fit_note(forms: Vec<(String, Option<&'static str>)>, width: u16) -> Line<'static> {
    let mut notes = forms.into_iter().map(|(text, key)| note_line(text, key));
    let last = notes.next_back().expect("a last form");
    notes
        .find(|note| note.width() <= usize::from(width))
        .unwrap_or(last)
}

/// The right side while the PRs/MRs panel is shown: the selected PR/MR's
/// details, or the selected repository's state on its header. It scrolls
/// with `PgUp`/`PgDn` (`App::pr_details_scroll`); how far it can is noted
/// in `App::pr_details_view` for the keys.
fn draw_pr_details(f: &mut Frame, app: &mut App, area: Rect) {
    let block = details_block(area.width);
    let room = usize::from(block.inner(area).width);
    let mut lines: Vec<Line> = vec![];
    let mut hints: Vec<(&str, &str)> = vec![];
    match app.selected_pr_row() {
        None if app.repos.is_empty() => {
            lines.push(Line::from("Getting started".bold().fg(ACCENT)));
            lines.push(Line::default());
            lines.push(Line::from("Add a repository (a) to list its PRs/MRs."));
        }
        None => {}
        Some(PrRow::Repo(r) | PrRow::Note(r)) => {
            let repo = &app.repos[r];
            lines.push(title_line(&repo.name()));
            lines.push(Line::default());
            lines.extend(field_lines(
                "path",
                &[tilde(&repo.root)],
                room,
                ellipsize_start,
            ));
            // One row says what was read, whatever it was.
            let result = app.prs.get(&repo.root);
            let pending = app.pr_read_pending(r);
            let spin = Span::styled(spinner(app), Style::new().fg(ACCENT));
            let dim = Style::new().dim();
            let red = Style::new().red();
            let (mark, open, style) = match result {
                Some(RepoPrs::Prs { prs, more, .. }) if !prs.is_empty() => {
                    let open = if *more {
                        format!("{}+ (the first {} are listed)", prs.len(), prs.len())
                    } else {
                        prs.len().to_string()
                    };
                    (vec![], open, Style::new())
                }
                Some(RepoPrs::Prs { .. }) => (vec![], "none".into(), Style::new()),
                // A first read, with the spinner a re-read has.
                None if pending => (vec![spin.clone(), Span::raw(" ")], "reading…".into(), dim),
                Some(RepoPrs::Failed(line)) => (vec![Span::styled("✗ ", red)], line.clone(), red),
                // The words the list has under the header.
                None | Some(RepoPrs::NoForge) => {
                    (vec![], repo_note(result).unwrap_or_default(), dim)
                }
            };
            let mut open = labelled("open", mark, &open, style, room);
            // A re-read keeps what the last one found, the spinner after it.
            if pending
                && result.is_some()
                && let Some(last) = open.last_mut()
            {
                last.push_span(Span::raw(" "));
                last.push_span(spin);
            }
            lines.extend(open);
            // "again" once a read is in.
            let read = if result.is_some() {
                "read PRs/MRs again"
            } else {
                "read PRs/MRs"
            };
            hints.push(("r", read));
        }
        Some(PrRow::Pr(r, p)) => {
            if let Some(pr) = app.pr(r, p) {
                pr_lines(pr, SystemTime::now(), room, &mut lines);
                hints.push(("⏎", "open in the browser"));
                hints.push(("r", "read PRs/MRs again"));
            }
        }
    }
    app.pr_details_view =
        render_details_scrolled(f, block, area, lines, &hints, Some(app.pr_details_scroll()));
}

/// `name`'s label and `text` after `mark` (a spinner, a ✗), wrapped under
/// the text's start: beside the label, or under it where beside would
/// leave the text under `MIN_VALUE` columns and it doesn't fit whole.
fn labelled(
    name: &'static str,
    mark: Vec<Span<'static>>,
    text: &str,
    style: Style,
    room: usize,
) -> Vec<Line<'static>> {
    let width = mark.iter().map(Span::width).sum::<usize>() + text.width();
    let beside = room.saturating_sub(LABEL);
    if beside >= MIN_VALUE || width <= beside {
        hanging([vec![label(name)], mark].concat(), text, style, room)
    } else {
        let mut lines = vec![label_line(name)];
        let first = [vec![Span::raw(VALUE_INDENT)], mark].concat();
        lines.extend(hanging(first, text, style, room));
        lines
    }
}

/// A PR/MR's details within `room` columns: its title and description,
/// wrapped, and its fields, one line each, or two on narrow details (a
/// long URL or branch is cut: wrapped, it would leave its label alone on a
/// line). `now` dates `updated`.
fn pr_lines(pr: &PullRequest, now: SystemTime, room: usize, lines: &mut Vec<Line<'static>>) {
    lines.push(title_line(pr.shown_title()));
    lines.push(Line::default());
    let mut field = |name, values: &[String]| {
        // A URL's end names the PR/MR: it is cut in the middle. Branches
        // keep where they go.
        let cut = match name {
            "url" => ellipsize_middle,
            "branch" => ellipsize_source,
            _ => ellipsize_end,
        };
        lines.extend(field_lines(name, values, room, cut));
    };
    field("number", &[format!("{}{}", pr.forge.sign(), pr.number)]);
    // Only open ones are listed: a draft is the state worth telling.
    field("state", &[if pr.draft { "draft" } else { "open" }.into()]);
    field("author", std::slice::from_ref(&pr.author));
    field(
        "branch",
        &[format!("{} → {}", pr.source_shown(), pr.target)],
    );
    if let Some(review) = &pr.review {
        // GitHub's review decision; GitLab's merge status, which covers
        // more than reviews (CI, threads, conflicts).
        let name = match pr.forge {
            Forge::GitHub => "review",
            Forge::GitLab => "merge",
        };
        field(name, std::slice::from_ref(review));
    }
    // Without its local time where that would be cut.
    let updated = updated_text(&pr.updated, now);
    let ago = updated.split_once(" (").map(|(ago, _)| ago.to_string());
    let updated: Vec<String> = std::iter::once(updated).chain(ago).collect();
    field("updated", &updated);
    field("url", std::slice::from_ref(&pr.url));
    lines.push(Line::default());
    lines.push(heading("Description"));
    if pr.description.trim().is_empty() {
        lines.push(Line::from("(no description)".dim()));
    } else {
        for line in pr.description.lines() {
            match list_marker(line) {
                Some(at) => {
                    let (mark, text) = line.split_at(at);
                    lines.extend(hanging(
                        vec![Span::raw(mark.to_string())],
                        text,
                        Style::new(),
                        room,
                    ));
                }
                None => lines.push(Line::from(line.to_string())),
            }
        }
    }
}

/// The fewest columns a value of the PRs/MRs details gets beside its
/// label; with fewer, it goes under the label.
const MIN_VALUE: usize = 16;

/// How far a value under its label is indented.
const VALUE_INDENT: &str = "  ";

/// A field of the PRs/MRs details within `room` columns: `name`'s label
/// and the first of `values` (ways to say it, longest first) that fits
/// whole beside it, else the first that fits whole on a line of its own
/// under the label. Where none does, the last is cut by `cut` beside the
/// label, or under it where beside would leave it under `MIN_VALUE`
/// columns.
fn field_lines(
    name: &'static str,
    values: &[String],
    room: usize,
    cut: fn(&str, usize) -> String,
) -> Vec<Line<'static>> {
    let fitting = |room| values.iter().find(|v| v.width() <= room).cloned();
    let last = values.last().map_or("", String::as_str);
    let beside = room.saturating_sub(LABEL);
    let under = room.saturating_sub(VALUE_INDENT.width());
    let beside_line = |value| vec![Line::from(vec![label(name), Span::raw(value)])];
    let under_lines = |value| {
        vec![
            label_line(name),
            Line::from(vec![Span::raw(VALUE_INDENT), Span::raw(value)]),
        ]
    };
    if let Some(value) = fitting(beside) {
        beside_line(value)
    } else if let Some(value) = fitting(under) {
        under_lines(value)
    } else if beside >= MIN_VALUE {
        beside_line(cut(last, beside))
    } else {
        under_lines(cut(last, under))
    }
}

/// Where the text of a markdown list item starts (after `- `, `* `, `+ `
/// or `1. `, and any indent before them), so its wrapped lines go under it.
fn list_marker(line: &str) -> Option<usize> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[indent..];
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let mark = match digits {
        0 => rest.starts_with(['-', '*', '+']).then_some(1)?,
        _ => (rest[digits..].starts_with('.')).then_some(digits + 1)?,
    };
    rest[mark..].starts_with(' ').then_some(indent + mark + 1)
}

/// A Details panel's title (a repository's name, a PR/MR's title), whole:
/// the details wrap it as any line (see `wrap_line`).
fn title_line(text: &str) -> Line<'static> {
    Line::from(text.to_string().bold().fg(ACCENT))
}

/// `text` wrapped by words to `room` columns, after `first` on its first
/// line and under its end on the others (a hanging indent), in `style`.
/// Where that leaves too little room, it is one line for the details to
/// wrap as any other.
fn hanging(first: Vec<Span<'static>>, text: &str, style: Style, room: usize) -> Vec<Line<'static>> {
    let indent = first.iter().map(Span::width).sum::<usize>();
    let rest = room.saturating_sub(indent);
    if rest < 8 {
        let mut line = Line::from(first);
        line.push_span(Span::styled(text.to_string(), style));
        return vec![line];
    }
    // A word wider than the room (a URL) is broken across lines, as the
    // details would, but each piece goes under the text too.
    let text = text
        .split(' ')
        .map(|word| break_word(word, rest).join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![];
    for (i, part) in wrap_words(&text, rest).into_iter().enumerate() {
        let mut spans = if i == 0 {
            first.clone()
        } else {
            vec![Span::raw(" ".repeat(indent))]
        };
        spans.push(Span::styled(part, style));
        lines.push(Line::from(spans));
    }
    lines
}

/// `word` in pieces of at most `room` columns. A break goes where a URL
/// reads best, just after the last `/`, `.`, `-`, `_`, `?`, `&`, `=` or `#`
/// in the piece's second half that a letter, digit or wide character (an
/// emoji) follows; else where the room ends, moved back to before one if
/// it can be, so a line doesn't start with `).`. The last break moves back
/// further where it would leave the last piece under a quarter of the
/// room, so a line isn't left with a letter or two. A character wider than
/// the room is a piece of its own (and is cut when drawn).
fn break_word(word: &str, room: usize) -> Vec<String> {
    // A letter or digit, or a wide character such as an emoji.
    let starts_word =
        |g: &str| g.chars().next().is_some_and(char::is_alphanumeric) || g.width() > 1;
    let separator = |g: &str| matches!(g, "/" | "." | "-" | "_" | "?" | "&" | "=" | "#");
    let mut pieces = vec![];
    let mut left = word;
    while left.width() > room {
        let graphemes: Vec<(usize, &str)> = left.grapheme_indices(true).collect();
        // How many graphemes fit (at least one, so it moves on).
        let mut width = 0;
        let fit = graphemes
            .iter()
            .take_while(|(_, g)| {
                width += g.width();
                width <= room
            })
            .count()
            .max(1);
        if fit == graphemes.len() {
            break;
        }
        // Breaks before grapheme `k`: before a letter or digit, best after
        // a separator.
        let starts = |k: usize| starts_word(graphemes[k].1);
        let after_separator = |k: usize| starts(k) && separator(graphemes[k - 1].1);
        let rest = |k: usize| left[graphemes[k].0..].width();
        // Pieces of at least half the room never fit two to a line, so the
        // spaces put between them never show.
        let half = fit.div_ceil(2);
        let mut at = (half..=fit)
            .rev()
            .find(|&k| after_separator(k))
            .or_else(|| (half..=fit).rev().find(|&k| starts(k)))
            .unwrap_or(fit);
        // The last two pieces are wider than the room together, so either
        // may be under half of it, as long as the piece before can't take
        // the first one beside it.
        let quarter = room.div_ceil(4);
        if rest(at) < quarter {
            let alone = |k: usize| {
                pieces
                    .last()
                    .is_none_or(|p: &String| p.width() + 1 + left[..graphemes[k].0].width() > room)
            };
            let even = |k: &usize| (quarter..=room).contains(&rest(*k)) && alone(*k);
            if let Some(k) = (1..at)
                .rev()
                .filter(even)
                .find(|&k| after_separator(k))
                .or_else(|| (1..at).rev().filter(even).find(|&k| starts(k)))
            {
                at = k;
            }
        }
        let (piece, rest) = left.split_at(graphemes[at].0);
        pieces.push(piece.to_string());
        left = rest;
    }
    pieces.push(left.to_string());
    pieces
}

/// When a PR/MR was updated, as of `now`: how long ago, then the local
/// date and time, e.g. `3 hours ago (2026-12-03 00:08)`. A timestamp that
/// doesn't parse is shown as the forge gave it.
fn updated_text(stamp: &str, now: SystemTime) -> String {
    let Some(then) = forge::epoch_seconds(stamp) else {
        return stamp.to_string();
    };
    let now = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let ago = age(now - then);
    match local_time(then) {
        Some(local) => format!("{ago} ({local})"),
        None => ago,
    }
}

/// `seconds` as a rough age: `just now`, `5 minutes ago`, `3 hours ago`,
/// `2 days ago`, `4 months ago`, `2 years ago`. A time ahead (a clock
/// off) is `just now`.
fn age(seconds: i64) -> String {
    const MIN: i64 = 60;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;
    let n = |unit: i64| usize::try_from(seconds / unit).unwrap_or(0);
    if seconds < MIN {
        "just now".into()
    } else if seconds < HOUR {
        format!("{} ago", count(n(MIN), "minute"))
    } else if seconds < DAY {
        format!("{} ago", count(n(HOUR), "hour"))
    } else if seconds < 30 * DAY {
        format!("{} ago", count(n(DAY), "day"))
    } else if seconds < 365 * DAY {
        format!("{} ago", count(n(30 * DAY), "month"))
    } else {
        format!("{} ago", count(n(365 * DAY), "year"))
    }
}

/// `seconds` since the epoch as the local `YYYY-MM-DD HH:MM`.
#[cfg(unix)]
fn local_time(seconds: i64) -> Option<String> {
    let t = libc::time_t::try_from(seconds).ok()?;
    // SAFETY: `tm` is plain data that `localtime_r` fills; both pointers
    // are valid for the call, and the reentrant form shares no state.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    ))
}

#[cfg(not(unix))]
fn local_time(_seconds: i64) -> Option<String> {
    None
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mut left = Line::from(" ");
    if let Some(msg) = &app.busy {
        left.push_span(Span::styled(spinner(app), Style::new().fg(ACCENT)));
        left.push_span(format!(" {msg}… "));
    }
    let (text, style) = match app.shown_status(Instant::now()) {
        None => (String::new(), Style::new()),
        Some((text, true)) => (format!("✗ {text}"), Style::new().red()),
        Some((text, false)) => (text.to_string(), Style::new()),
    };
    // After the busy spinner's own message, a separate one.
    let text = if app.busy.is_some() && !text.is_empty() {
        format!("· {text}")
    } else {
        text
    };
    let room = usize::from(area.width).saturating_sub(left.width());
    left.push_span(Span::styled(ellipsize_keeping_key(&text, room), style));

    // Only offered where it opens help: popups and inputs take `?`
    // themselves. The PRs/MRs panel names its way back too, as nothing
    // else there names the rail's keys, unless the message already says
    // to press it. They make way for messages that need the room, the way
    // back first. With no message the hints' own leading space is the
    // margin.
    let used = if left.width() > 1 { left.width() } else { 0 };
    let hint: &[(&str, &str)] = if app.focus == Focus::Pane {
        &[("⌥?", "help")]
    } else if app.panel == Panel::Prs && !app.status.says_press_1(Instant::now()) {
        &[("1", "Worktrees"), ("?", "help")]
    } else {
        &[("?", "help")]
    };
    let right = [hint, &hint[hint.len() - 1..]]
        .into_iter()
        .map(|hint| hint_line(hint, true))
        .find(|right| used + right.width() <= usize::from(area.width));
    f.render_widget(left, area);
    if let Some(right) = right
        && matches!(app.mode, Mode::Normal)
    {
        f.render_widget(right.right_aligned(), area);
    }
}

/// Cut `s` to at most `max` columns, ending with "…" if shortened.
fn ellipsize_end(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = take_width(s.graphemes(true), max - 1);
    out.push('…');
    out
}

/// Cut a status message to at most `max` columns like [`ellipsize_words`],
/// but keeping a closing "press X..." whole where that leaves a few words
/// before it: the key it asks for is what the message is for.
fn ellipsize_keeping_key(s: &str, max: usize) -> String {
    const MIN_HEAD: usize = 8;
    if s.width() <= max {
        return s.to_string();
    }
    match s.rfind("press ").map(|i| s.split_at(i)) {
        Some((head, tail)) if !head.trim().is_empty() && max >= tail.width() + 1 + MIN_HEAD => {
            format!(
                "{} {tail}",
                ellipsize_words(head.trim_end(), max - tail.width() - 1)
            )
        }
        _ => ellipsize_words(s, max),
    }
}

/// Cut `s` to at most `max` columns, keeping its start and its end (the
/// longer part) around a "…" if shortened.
fn ellipsize_middle(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let head = take_width(s.graphemes(true), (max - 1) / 2);
    let tail: String = take_width(s.graphemes(true).rev(), max - 1 - head.width())
        .graphemes(true)
        .rev()
        .collect();
    format!("{head}…{tail}")
}

/// Cut a PR/MR's `source → target` to at most `max` columns, cutting the
/// source and keeping ` → target` whole where it leaves a few letters of
/// the source.
fn ellipsize_source(s: &str, max: usize) -> String {
    const ARROW: &str = " → ";
    match s.rsplit_once(ARROW) {
        Some((source, target)) if max >= ARROW.width() + target.width() + 4 => format!(
            "{}{ARROW}{target}",
            ellipsize_end(source, max - ARROW.width() - target.width())
        ),
        _ => ellipsize_end(s, max),
    }
}

/// Cut `s` like [`ellipsize_end`], without a space left before the "…".
fn ellipsize_words(s: &str, max: usize) -> String {
    let cut = ellipsize_end(s, max);
    match cut.strip_suffix('…') {
        Some(kept) if cut != s => format!("{}…", kept.trim_end()),
        _ => cut,
    }
}

/// Cut a worktree name to at most `max` columns like [`ellipsize_end`],
/// but keeping a "-2"-style suffix, which is what tells apart names made
/// from the same prompt.
fn ellipsize_name(s: &str, max: usize) -> String {
    let digits = s.len() - s.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let stem = &s[..s.len() - digits];
    if s.width() <= max || digits == 0 || !stem.ends_with('-') || stem.len() == 1 {
        return ellipsize_end(s, max);
    }
    let suffix = &s[stem.len() - 1..];
    // Keep at least two columns of the stem, and the "…".
    if max < suffix.width() + 3 {
        return ellipsize_end(s, max);
    }
    format!(
        "{}…{suffix}",
        take_width(
            stem[..stem.len() - 1].graphemes(true),
            max - 1 - suffix.width()
        )
    )
}

/// Cut `s` to at most `max` columns, keeping its end and starting with
/// "…" if shortened. Used for paths, whose last part is the useful one.
fn ellipsize_start(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let end: String = take_width(s.graphemes(true).rev(), max - 1)
        .graphemes(true)
        .rev()
        .collect();
    format!("…{end}")
}

/// The leading `graphemes` that fit in `max` columns, measured as the
/// terminal draws them (⚠️ takes two).
fn take_width<'a>(graphemes: impl Iterator<Item = &'a str>, max: usize) -> String {
    let mut width = 0;
    graphemes
        .take_while(|g| {
            width += g.width();
            width <= max
        })
        .collect()
}

/// A popup's text, line by line, with what each may give up on a screen
/// too short for all of it.
#[derive(Default)]
struct PopupBody<'a> {
    lines: Vec<(Line<'a>, Option<Spare>)>,
    /// Where what a key press just did starts (a refusal, a key too
    /// soon): from there on, lines that come and go don't move the popup.
    feedback: Option<usize>,
}

/// A line a popup leaves out where it doesn't fit, the highest first. All
/// others always show: the question, what will be lost, what a key did.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Spare {
    /// Reassurance, such as that the branch is kept.
    Detail,
    /// A blank line setting parts apart.
    Gap,
    /// A worktree's path, which its details show.
    Path,
}

impl<'a> PopupBody<'a> {
    fn push(&mut self, line: Line<'a>) {
        self.lines.push((line, None));
    }

    fn spare(&mut self, line: Line<'a>, spare: Spare) {
        self.lines.push((line, Some(spare)));
    }

    /// A blank line, where it sets something apart: never first, or after
    /// another.
    fn gap(&mut self) {
        if self.lines.last().is_some_and(|(l, _)| l.width() > 0) {
            self.spare(Line::default(), Spare::Gap);
        }
    }

    /// The lines after this are what a key press did.
    fn feedback(&mut self) {
        self.feedback = Some(self.lines.len());
    }
}

/// `area`'s middle `width` columns, `height` rows from `top` (within it).
fn placed(area: Rect, width: u16, top: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: top.clamp(area.y, area.bottom() - h),
        width: w,
        height: h,
    }
}

/// `area`'s middle, `width` by `height`, within it.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let h = height.min(area.height);
    placed(area, width, area.y + (area.height - h) / 2, h)
}

/// The screen above the status bar, where popups go, so what the status
/// bar says stays in view.
fn above_status(screen: Rect) -> Rect {
    Rect {
        height: screen.height.saturating_sub(1),
        ..screen
    }
}

/// A popup's frame, `width` columns wide. Its hint isn't dimmed: a popup
/// has the keyboard, and its keys (which confirm, which cancel) are what
/// the user needs next. A hint too wide for the border loses entries (see
/// `fit_hints`).
fn popup_block<'a>(title: &'a str, hint: &[(&str, &str)], width: u16) -> Block<'a> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.bold());
    let hint = fit_hints(hint, usize::from(width.saturating_sub(2)));
    if hint.is_empty() {
        block
    } else {
        block.title_bottom(hint_line(&hint, true))
    }
}

/// The first of `hints` (longest first) that fits on a border `width`
/// columns wide, else as much of the last as fits (see `fit_hints`).
fn pick_hint<'a>(hints: &[Vec<(&'a str, &'a str)>], width: u16) -> Vec<(&'a str, &'a str)> {
    let room = usize::from(width.saturating_sub(2));
    hints
        .iter()
        .find(|hint| hint_line(hint, true).width() <= room)
        .or(hints.last())
        .map_or_else(Vec::new, |hint| fit_hints(hint, room))
}

/// The entries of `hints` that fit on a border `width` columns wide, each
/// whole: all of them, else the first and last (confirm and cancel) with
/// as many middle ones as fit, else just the first.
fn fit_hints<'a>(hints: &[(&'a str, &'a str)], width: usize) -> Vec<(&'a str, &'a str)> {
    let mut kept = hints.to_vec();
    while kept.len() > 2 && hint_line(&kept, true).width() > width {
        kept.remove(kept.len() - 2);
    }
    if hint_line(&kept, true).width() > width {
        kept.truncate(1);
    }
    kept
}

/// Key hints, "key action · key action": keys bold, actions in the
/// normal text colour and only the separators dim, so they stay legible on
/// light themes too (where dim text fades). A hint with no key is just its
/// words, and one with no action just its key. `pad` adds a space at each
/// end, for a border.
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
        }
        if !key.is_empty() && !action.is_empty() {
            spans.push(Span::raw(" "));
        }
        if !action.is_empty() {
            spans.push(Span::styled(action.to_string(), text));
        }
    }
    if pad {
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

/// A key hint, as `hint_line` draws one, wrapped to `room` columns with
/// its action's lines under the action's start.
fn hint_lines(key: &str, action: &str, room: usize) -> Vec<Line<'static>> {
    let line = hint_line(&[(key, action)], false);
    let (first, text) = line.spans.split_at(line.spans.len() - 1);
    hanging(first.to_vec(), action, text[0].style, room)
}

/// A popup's borders plus one column of padding on each side.
const POPUP_CHROME: u16 = 4;

/// The widest a popup gets, on any screen.
const POPUP_MAX: u16 = 72;

/// The widest a popup gets on a screen `screen_width` wide.
fn popup_width(screen_width: u16) -> u16 {
    // Popups are only as wide as their lines (see `popup_fit_width`), up
    // to a width that reads as one block, not a band across the screen; a
    // worktree's path loses its start rather than widen it. A margin keeps
    // it off the panels' borders, where there's room.
    let margin = if screen_width >= 70 { 6 } else { 2 };
    screen_width.saturating_sub(margin).min(POPUP_MAX)
}

/// The width of a popup for `lines` and `hint`, on a screen
/// `screen_width` wide: as wide as they are, within `popup_width`.
fn popup_fit_width(screen_width: u16, lines: &[Line], hint: &[(&str, &str)]) -> u16 {
    let content = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = content.max(hint_line(hint, false).width()) as u16 + POPUP_CHROME;
    width.min(popup_width(screen_width))
}

/// A popup sized to fit its `body` (wrapping on narrow screens) above the
/// status bar, with the first of `hints` that fits on its bottom border:
/// every one of a confirmation's hints names all its keys, shorter step by
/// step. On a short screen it gives up its margin rows and its spare lines
/// (see `Spare`) as it must, then its margin columns and then its padding,
/// so lines wrap less. Where even that leaves it too tall, it keeps its
/// question (its first line) and what a key press did, and shows as much
/// of the rest as fits, ending what it leaves out with "…". It is placed
/// by what it says before its feedback, so a refusal or a key too soon
/// grows it downward rather than moving its question.
fn draw_popup(f: &mut Frame, title: &str, mut body: PopupBody, hints: &[Vec<(&str, &str)>]) {
    // Nothing to set apart at the end.
    while body
        .lines
        .last()
        .is_some_and(|(_, s)| *s == Some(Spare::Gap))
    {
        body.lines.pop();
    }
    let area = above_status(f.area());
    let longest = hints.first().map_or(&[][..], Vec::as_slice);
    let all: Vec<Line> = body.lines.iter().map(|(l, _)| l.clone()).collect();
    let feedback = body.feedback.unwrap_or(all.len()).min(all.len());
    // The spare lines in the order they go: the least needed first, the
    // last of a kind before the others.
    let mut spare: Vec<(Spare, usize)> = body
        .lines
        .iter()
        .enumerate()
        .filter_map(|(i, (_, s))| s.map(|s| (s, i)))
        .collect();
    spare.sort_by(|a, b| b.cmp(a));
    // Each line's rows, `width` columns wide with `pad` columns of padding
    // each side.
    let wrap = |width: u16, pad: u16| -> Vec<Vec<Line<'static>>> {
        let text_width = usize::from(width.saturating_sub(2 + 2 * pad));
        all.iter().map(|l| wrap_popup_line(l, text_width)).collect()
    };
    // How many spare lines go for `wrapped` to fit in `max` rows, if it
    // can.
    let to_drop = |wrapped: &[Vec<Line>], max: u16| {
        let rows = |i: usize| wrapped[i].len() as u16;
        let mut height = (0..wrapped.len()).map(rows).sum::<u16>() + 2;
        for (n, &(_, i)) in spare.iter().enumerate() {
            if height <= max {
                return Some(n);
            }
            height -= rows(i);
        }
        (height <= max).then_some(spare.len())
    };
    let padded = popup_fit_width(f.area().width, &all, longest);
    let content = all.iter().map(Line::width).max().unwrap_or(0);
    // Without padding or margin columns.
    let bare = (content.max(hint_line(longest, false).width()) as u16 + 2)
        .min(POPUP_MAX)
        .min(area.width);
    // Width, padding and rows, roomiest first: with margin rows, without
    // them, without margin columns, and without padding either.
    let tries = [
        (padded, 1, area.height.saturating_sub(2)),
        (padded, 1, area.height),
        ((bare + 2).min(POPUP_MAX).min(area.width), 1, area.height),
        (bare, 0, area.height),
    ];
    let (width, pad, wrapped, n) = tries
        .iter()
        .find_map(|&(width, pad, max)| {
            let wrapped = wrap(width, pad);
            to_drop(&wrapped, max).map(|n| (width, pad, wrapped, n))
        })
        .unwrap_or_else(|| (bare, 0, wrap(bare, 0), spare.len()));
    let dropped: Vec<usize> = spare[..n].iter().map(|&(_, i)| i).collect();
    let kept = |i: &usize| !dropped.contains(i);
    let rows = |i: usize| wrapped[i].len() as u16;
    let height = (0..all.len()).filter(kept).map(rows).sum::<u16>() + 2;
    let stable = (0..feedback).filter(kept).map(rows).sum::<u16>() + 2;
    let top = area.y + area.height.saturating_sub(stable) / 2;
    // Off the panels' borders, where it has the rows to spare.
    let bounds = if height + 2 <= area.height {
        Rect {
            y: area.y + 1,
            height: area.height - 2,
            ..area
        }
    } else {
        area
    };
    let popup = placed(bounds, width, top, height);
    // Each row, with the line it is part of.
    let rows: Vec<(usize, Line)> = wrapped
        .into_iter()
        .enumerate()
        .filter(|(i, _)| kept(i))
        .flat_map(|(i, l)| l.into_iter().map(move |l| (i, l)))
        .collect();
    let text_width = usize::from(popup.width.saturating_sub(2 + 2 * pad));
    let lines = cut_popup(rows, feedback, popup.height.saturating_sub(2), text_width);
    clear_popup(f, popup);
    let hint = pick_hint(hints, popup.width);
    let block = popup_block(title, &hint, popup.width).padding(Padding::horizontal(pad));
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

/// A popup line in rows of at most `width` columns, those after the first
/// under the text after its mark (`⚠ `, `✗ `, a spinner...) where that
/// leaves a usable width.
fn wrap_popup_line(line: &Line, width: usize) -> Vec<Line<'static>> {
    let text = line.to_string();
    let indent = match text.split_once(' ') {
        Some((mark, _))
            if mark.graphemes(true).count() == 1
                && !mark.is_ascii()
                && !mark.chars().any(char::is_alphanumeric)
                && width >= mark.width() + 1 + 8 =>
        {
            mark.width() + 1
        }
        _ => 0,
    };
    wrap_hanging(line, width, indent)
}

/// A popup's `rows` (each with the line it is part of) in at most `max`
/// rows `width` wide: all of them where they fit, else its question (line
/// 0) and what a key did (lines from `feedback` on) first, then as many of
/// the others as fit. A row followed by any left out ends with "…".
fn cut_popup(
    rows: Vec<(usize, Line<'static>)>,
    feedback: usize,
    max: u16,
    width: usize,
) -> Vec<Line<'static>> {
    let max = usize::from(max);
    if rows.len() <= max {
        return rows.into_iter().map(|(_, l)| l).collect();
    }
    let rank = |line: usize| match line {
        0 => 0,
        _ if line >= feedback => 1,
        _ => 2,
    };
    let mut order: Vec<usize> = (0..rows.len()).collect();
    // Stable: in each rank, the first rows first.
    order.sort_by_key(|&r| rank(rows[r].0));
    let mut shown = vec![false; rows.len()];
    for &r in order.iter().take(max) {
        shown[r] = true;
    }
    let mut out = vec![];
    for (r, (_, line)) in rows.into_iter().enumerate() {
        if !shown[r] {
            continue;
        }
        let cut_after = shown.get(r + 1) == Some(&false);
        out.push(if cut_after {
            ellipsized(line, width)
        } else {
            line
        });
    }
    out
}

/// `line` ending with "…" within `width` columns, cut as it must be.
fn ellipsized(line: Line<'static>, width: usize) -> Line<'static> {
    let text = line.to_string();
    let mut keep = take_width(text.graphemes(true), width.saturating_sub(1)).len();
    // A word cut short goes whole, where a word comes before it.
    if keep < text.len() && !text[keep..].starts_with(' ') {
        let indent = text.len() - text.trim_start().len();
        if let Some(space) = text[..keep].rfind(' ').filter(|&i| i > indent) {
            keep = space;
        }
    }
    // No space left before the "…".
    let keep = text[..keep].trim_end().len();
    let mut spans: Vec<Span> = vec![];
    let mut at = 0;
    for span in &line.spans {
        let (from, to) = (at, at + span.content.len());
        at = to;
        if from < keep {
            spans.push(Span::styled(
                span.content[..to.min(keep) - from].to_string(),
                span.style,
            ));
        }
    }
    let style = spans.last().map_or(Style::new(), |s| s.style);
    spans.push(Span::styled("…", style));
    Line::from(spans).style(line.style)
}

/// Clear `area` for a popup, and blank a wide character just left of it
/// whose second half is the popup's first column: the terminal would draw
/// it over the popup's left border, which ratatui then never sends, as it
/// skips the cell after a wide one.
fn clear_popup(f: &mut Frame, area: Rect) {
    f.render_widget(Clear, area);
    let Some(x) = area.x.checked_sub(1) else {
        return;
    };
    let buf = f.buffer_mut();
    for y in area.top()..area.bottom() {
        let cell = &mut buf[(x, y)];
        if cell.symbol().width() > 1 {
            cell.set_symbol(" ");
        }
    }
}

/// An input's width, near `POPUP_MAX` whatever it holds: inputs don't fit
/// their content, and a prompt wraps less in a wider box.
const INPUT_WIDTH: u16 = 70;

/// An input box's width on a screen `screen_width` wide.
fn input_width(screen_width: u16) -> u16 {
    INPUT_WIDTH.min(popup_width(screen_width))
}

/// The room for text inside an input box.
fn input_inner_width(screen_width: u16) -> u16 {
    input_width(screen_width).saturating_sub(POPUP_CHROME)
}

/// What an input shows under itself.
enum Below<'a> {
    /// Why it was refused.
    Error(&'a str),
    /// The folders Tab couldn't choose between.
    Matches(&'a [String]),
}

/// Tab's `matches` laid out whole, two spaces apart, in at most `rows`
/// rows `width` wide; when they don't all fit, the last row ends saying
/// how many more there are, after as many as fit before that.
fn matches_note(matches: &[String], width: u16, rows: u16) -> Vec<Line<'static>> {
    const GAP: &str = "  ";
    let width = usize::from(width);
    let rows = usize::from(rows);
    let join = |row: &str, entry: &str| {
        if row.is_empty() {
            entry.to_string()
        } else {
            format!("{row}{GAP}{entry}")
        }
    };
    // Each row and how many entries it holds.
    let mut laid: Vec<(String, usize)> = vec![];
    for m in matches {
        let entry = ellipsize_end(m, width);
        match laid.last_mut() {
            Some((row, n)) if join(row, &entry).width() <= width => {
                *row = join(row, &entry);
                *n += 1;
            }
            _ => laid.push((entry, 1)),
        }
    }
    if laid.len() > rows {
        laid.truncate(rows.saturating_sub(1));
        let mut shown: usize = laid.iter().map(|(_, n)| n).sum();
        if rows > 0 {
            let more = |shown: usize| format!("… {} more", matches.len() - shown);
            let mut row = String::new();
            for m in &matches[shown..] {
                let with = join(&row, &ellipsize_end(m, width));
                if join(&with, &more(shown + 1)).width() > width {
                    break;
                }
                row = with;
                shown += 1;
            }
            laid.push((ellipsize_end(&join(&row, &more(shown)), width), 0));
        }
    }
    laid.into_iter()
        .map(|(row, _)| Line::from(row.dim()))
        .collect()
}

/// A text input box above the status bar that grows with its content up
/// to the screen's height, scrolled so the cursor stays visible, with
/// `below` (an error, or Tab's choices) under the input. Where it doesn't
/// all fit, it gives up first the blank line under its label, then rows
/// of the input past its cursor's, then Tab's choices past their first
/// row, then the label past its first, always keeping a row each for the
/// input, what's below and the label, and an error whole.
fn draw_input(
    f: &mut Frame,
    title: &str,
    label: &str,
    input: &TextInput,
    below: Option<Below>,
    hint: &[(&str, &str)],
    min_height: u16,
) {
    let screen = f.area();
    let area = above_status(screen);
    let width = input_width(screen.width);
    let inner_width = input_inner_width(screen.width);
    // The input wraps itself, one column short of the box: a row may end
    // in the space it broke at, or the cursor after a line's end.
    let cols = usize::from(inner_width.saturating_sub(1));
    let rows = input.rows(cols);
    let text_height = rows.len() as u16;
    let label_lines = wrap_line(&Line::from(label.to_string()), usize::from(inner_width));
    let error = matches!(below, Some(Below::Error(_)));
    let below_lines = match below {
        Some(Below::Error(e)) => wrap_popup_line(
            &Line::from(format!("✗ {e}").red()),
            usize::from(inner_width),
        ),
        Some(Below::Matches(m)) => matches_note(m, inner_width, u16::MAX),
        None => vec![],
    };
    let (label_full, below_full) = (label_lines.len() as u16, below_lines.len() as u16);
    // Borders, the label with a blank line under it, the input and what's
    // below.
    let height = (label_full + 1 + text_height + below_full + 2)
        .max(min_height)
        .min(area.height);
    // Its rows, shared out as they matter.
    let mut room = height.saturating_sub(2);
    let mut take = |want: u16| {
        let t = want.min(room);
        room -= t;
        t
    };
    let mut input_rows = take(1);
    let mut below_rows = take(below_full.min(1));
    let mut label_rows = take(label_full.min(1));
    if error {
        below_rows += take(below_full - below_rows);
    }
    label_rows += take(label_full - label_rows);
    input_rows += take(text_height.min(3).saturating_sub(input_rows));
    below_rows += take(below_full - below_rows);
    // The input's own area takes what the others leave.
    take(text_height.saturating_sub(input_rows));
    let gap = take(1);
    // `rows` lines of `lines`, the last ending with "…" if any are left out.
    let cut = |mut lines: Vec<Line<'static>>, rows: u16| {
        let rows = usize::from(rows);
        if lines.len() > rows {
            lines.truncate(rows);
            if let Some(last) = lines.pop() {
                lines.push(ellipsized(last, usize::from(inner_width)));
            }
        }
        lines
    };
    let label_lines = cut(label_lines, label_rows);
    let below_lines = match below {
        Some(Below::Matches(m)) => matches_note(m, inner_width, below_rows),
        _ => cut(below_lines, below_rows),
    };

    let area = centered(area, width, height);
    clear_popup(f, area);
    let block = popup_block(title, hint, area.width).padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [label_area, input_area, below_area] = Layout::vertical([
        Constraint::Length(label_rows + gap),
        Constraint::Min(1),
        Constraint::Length(below_rows),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(label_lines), label_area);

    // The cursor is a block: over the character it's on, or after the
    // line's end.
    let text = input.text();
    let (cursor_row, _) = input.locate(&rows);
    let scroll = input.scroll(&rows, cols, usize::from(input_area.height));
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(scroll)
        .take(usize::from(input_area.height))
        .map(|(r, row)| {
            if r != cursor_row {
                return Line::from(text[row.range.clone()].to_string());
            }
            let p = input.cursor();
            let rest = &text[p..row.range.end];
            let mut spans = vec![Span::raw(text[row.range.start..p].to_string())];
            match rest.graphemes(true).next() {
                Some(g) => {
                    spans.push(Span::styled(
                        g.to_string(),
                        Style::new().fg(ACCENT).reversed(),
                    ));
                    spans.push(Span::raw(rest[g.len()..].to_string()));
                }
                None => spans.push(Span::styled("█", Style::new().fg(ACCENT))),
            }
            Line::from(spans)
        })
        .collect();
    f.render_widget(Paragraph::new(lines), input_area);
    f.render_widget(Paragraph::new(below_lines), below_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::Forge;

    #[test]
    fn ellipsizes() {
        assert_eq!(
            ellipsize_name("tidy-footer-links-2", 17),
            "tidy-footer-li…-2"
        );
        assert_eq!(ellipsize_name("tidy-footer-links", 16), "tidy-footer-lin…");
        assert_eq!(ellipsize_name("short-2", 17), "short-2");
        assert_eq!(ellipsize_name("abcdef-12", 5), "abcd…");
        // ⚠️ (with its variation selector) takes two columns, and is
        // never split.
        assert_eq!(ellipsize_end("a⚠️⚠️b", 4), "a⚠️…");
        assert_eq!(ellipsize_start("a⚠️⚠️b", 4), "…⚠️b");
        assert_eq!(ellipsize_end("a⚠️⚠️b", 3), "a…");
        assert_eq!(ellipsize_end("hello", 5), "hello");
        assert_eq!(ellipsize_end("hello world", 6), "hello…");
        assert_eq!(ellipsize_end("hello", 0), "");
        assert_eq!(ellipsize_start("~/code/app", 10), "~/code/app");
        assert_eq!(
            ellipsize_start("~/code/app.worktrees/fix", 10),
            "…trees/fix"
        );
        assert_eq!(ellipsize_start("~/code", 0), "");
        // Wide characters count two columns each.
        assert_eq!(ellipsize_end("日本語の名前", 6), "日本…");
        assert_eq!(ellipsize_end("日本語の名前", 7), "日本語…");
        assert_eq!(ellipsize_start("~/日本語/名前", 7), "…/名前");
    }

    use crate::app::Repo;
    use crate::git::Worktree;
    use crate::pane::{ExitInfo, PaneSession};
    use crate::testutil::{TempDir, fake_script};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;
    use std::time::Duration;

    fn rect(w: u16, h: u16) -> Rect {
        Rect::new(0, 0, w, h)
    }

    #[test]
    fn layout_widths() {
        // Width, the sidebar's width on Worktrees and on PRs/MRs, and
        // whether the rail is there: it is when the right side keeps 3
        // columns after giving up its 7. On PRs/MRs, details under 24
        // columns go to the sidebar; Worktrees keeps its right side.
        for (w, side, prs_side, rail) in [
            (12, 12, 12, false),
            (25, 16, 25, false),
            (26, 16, 19, true),
            (29, 16, 22, true),
            (30, 16, 23, true),
            (50, 16, 43, true),
            (51, 16, 44, true),
            (54, 16, 47, true),
            (55, 16, 24, true),
            (60, 16, 24, true),
            (79, 19, 30, true),
            (80, 22, 32, true),
            (120, 24, 48, true),
            (150, 30, 60, true),
            (160, 30, 60, true),
            (200, 30, 99, true),
        ] {
            for (panel, side) in [(Panel::Worktrees, side), (Panel::Prs, prs_side)] {
                let a = layout(rect(w, 20), panel);
                assert_eq!(a.sidebar.width, side, "width {w} {panel:?}");
                assert_eq!(a.status.height, 1);
                let rail_w = if rail { RAIL_WIDTH } else { 0 };
                assert_eq!(
                    a.rail.map(|r| (r.x, r.width)),
                    rail.then_some((0, RAIL_WIDTH))
                );
                assert_eq!(a.sidebar.x, rail_w, "width {w}");
                assert_eq!(a.right.is_none(), rail_w + side == w, "width {w}");
                if let Some(right) = a.right {
                    assert_eq!(right.x, rail_w + side, "width {w}");
                    assert_eq!(right.width, w - rail_w - side, "width {w}");
                    let min = if panel == Panel::Prs { MIN_RIGHT } else { 3 };
                    assert!(right.width >= min, "width {w}");
                }
            }
        }
    }

    #[test]
    fn the_rail_marks_the_active_panel_without_colour() {
        let mut app = app_with_session(b"");
        // The rail's rows as plain text, so the marker can't be a colour.
        let rail = |app: &mut App, w, h| -> Vec<String> {
            render(app, w, h)
                .iter()
                .take(7)
                .map(|row| row.chars().take(usize::from(RAIL_WIDTH)).collect())
                .collect()
        };
        let worktrees = [
            "╭─────╮",
            "│▌●━━ │",
            "│▌●━━ │",
            "│     │",
            "│ ━━► │",
            "│ ◄━━ │",
            "│     │",
        ];
        assert_eq!(rail(&mut app, 100, 12), worktrees);
        assert_eq!(rail(&mut app, 26, 12), worktrees);
        // Each icon is 3 columns of width-1 glyphs, so each row is as wide
        // as the rail.
        for p in Panel::ALL {
            assert!(rail_art(p).iter().all(|row| row.width() == 3), "{p:?}");
            assert_eq!(rail_icon(p).width(), 1, "{p:?}");
        }

        app.panel = Panel::Prs;
        assert_eq!(
            rail(&mut app, 100, 12),
            [
                "╭─────╮",
                "│ ●━━ │",
                "│ ●━━ │",
                "│     │",
                "│▌━━► │",
                "│▌◄━━ │",
                "│     │"
            ]
        );

        // The active icon is also reversed and bold, all of it.
        let mut t = Terminal::new(TestBackend::new(100, 12)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer();
        for (x, y) in [(2, 4), (4, 4), (2, 5), (4, 5)] {
            let m = buf[(x, y)].modifier;
            assert!(m.contains(Modifier::REVERSED | Modifier::BOLD), "{x},{y}");
        }
        assert!(!buf[(2, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(5, 4)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_short_rail_has_one_row_icons() {
        let mut app = app_with_session(b"");
        let rail = |app: &mut App, h| -> Vec<String> {
            render(app, 100, h)
                .iter()
                .take(usize::from(h) - 1)
                .map(|row| row.chars().take(usize::from(RAIL_WIDTH)).collect())
                .collect()
        };
        // 8 rows leave the icons their 5: 2 each and one between.
        assert_eq!(rail(&mut app, 8)[4], "│ ━━► │");
        assert_eq!(
            rail(&mut app, 7),
            [
                "╭─────╮",
                "│▌≡   │",
                "│ ⇄   │",
                "│     │",
                "│     │",
                "╰─────╯"
            ]
        );
        assert_eq!(rail(&mut app, 4), ["╭─────╮", "│▌≡   │", "╰─────╯"]);
        assert_eq!(rail_icons(Rect::new(0, 0, 7, 3)).len(), 1);
        assert!(rail_icons(Rect::new(0, 0, 7, 2)).is_empty());
    }

    #[test]
    fn where_the_terminal_scales_text_the_rail_icons_are_drawn_twice_the_size() {
        let mut app = app_with_session(b"");
        app.scaled_text = true;
        let mut t = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let buf = t.draw(|f| draw(f, &mut app)).unwrap().buffer.clone();
        // The top-left cell of each 2x2 block draws it, and the diff passes
        // over the rest.
        let top = &buf[(2, 1)];
        assert_eq!(top.symbol(), "\x1b]66;s=2;≡\x07");
        assert_eq!(top.diff_option, CellDiffOption::ForcedWidth(TWO));
        assert!(top.modifier.contains(Modifier::REVERSED | Modifier::BOLD));
        for (x, y) in [(2, 2), (3, 2), (2, 5), (3, 5)] {
            assert_eq!(buf[(x, y)].diff_option, CellDiffOption::Skip, "{x},{y}");
        }
        let other = &buf[(2, 4)];
        assert_eq!(other.symbol(), "\x1b]66;s=2;⇄\x07");
        assert!(other.modifier.contains(Modifier::DIM));
        // The marker stays beside it, on both rows.
        assert_eq!((buf[(1, 1)].symbol(), buf[(1, 2)].symbol()), ("▌", "▌"));
        // Nothing else of the rail is drawn by the terminal.
        assert_eq!(buf[(4, 1)].symbol(), " ");
        // What reaches the terminal: the escape code, and nothing written
        // in the rest of the block.
        let sent = t.backend().buffer();
        assert_eq!(sent[(2, 1)].symbol(), "\x1b]66;s=2;≡\x07");
        assert_eq!(sent[(1, 2)].symbol(), "▌");

        // Where a popup covers part of a block, what's left of it is drawn
        // as blanks: here one cell of the lower row.
        let buf = &t
            .draw(|f| {
                draw(f, &mut app);
                let rail = layout(f.area(), app.panel).rail.unwrap();
                f.buffer_mut()[(3, 2)].reset();
                f.buffer_mut()[(3, 2)].set_symbol("x");
                unscale_covered_rail(f, &app, rail);
            })
            .unwrap()
            .buffer;
        assert_eq!(buf[(2, 1)].symbol(), " ");
        assert_eq!(buf[(2, 1)].diff_option, CellDiffOption::None);
        assert_eq!(buf[(2, 2)].diff_option, CellDiffOption::None);
        assert_eq!(buf[(3, 2)].symbol(), "x");
        // The other block is whole, so it stays.
        assert_eq!(buf[(2, 4)].diff_option, CellDiffOption::ForcedWidth(TWO));
    }

    #[test]
    fn on_the_prs_panel_the_worktrees_icon_has_the_sessions_news() {
        let mut app = app_with_session(b"");
        // The Worktrees icon's top row.
        let rail = |app: &mut App| -> String {
            render(app, 100, 12)[1]
                .chars()
                .take(usize::from(RAIL_WIDTH))
                .collect()
        };
        let set = |app: &mut App, f: &dyn Fn(&mut PaneSession)| {
            f(app.sessions.get_mut(Path::new(WT)).unwrap());
        };
        app.panel = Panel::Prs;
        // Nothing new: no mark.
        assert_eq!(rail(&mut app), "│ ●━━ │");
        // Its turn ended unseen, done or with an error, as its badge says.
        set(&mut app, &|s| {
            s.last_turn = Some(Outcome::Done);
            s.unseen = true;
        });
        assert_eq!(rail(&mut app), "│✓●━━ │");
        set(&mut app, &|s| s.last_turn = Some(Outcome::Error));
        assert_eq!(rail(&mut app), "│✗●━━ │");
        // Needs you: `!`, over any other's news, in its badge's style.
        let (mut other, _rx) = PaneSession::fake(2, PathBuf::from("/nonexistent/repo"));
        other.last_turn = Some(Outcome::Done);
        other.unseen = true;
        app.sessions
            .insert(PathBuf::from("/nonexistent/repo"), other);
        set(&mut app, &|s| s.activity = Activity::Waiting);
        assert_eq!(rail(&mut app), "│!●━━ │");
        let mut t = Terminal::new(TestBackend::new(100, 12)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let cell = &t.backend().buffer()[(1, 1)];
        assert_eq!((cell.symbol(), cell.fg), ("!", Color::Yellow));
        assert!(cell.modifier.contains(Modifier::BOLD));
        // Working: not news yet.
        set(&mut app, &|s| s.activity = Activity::Busy);
        app.sessions.remove(Path::new("/nonexistent/repo"));
        assert_eq!(rail(&mut app), "│ ●━━ │");
        // Exited with an error or stopped from outside: `✗` until closed,
        // as its badge says; a clean exit or a stop under way: none.
        let exited = |code, signal: Option<&str>| {
            State::Exited(ExitInfo {
                code,
                signal: signal.map(String::from),
                success: code == 0 && signal.is_none(),
            })
        };
        set(&mut app, &|s| {
            s.activity = Activity::Idle;
            s.attention = true;
            s.state = exited(3, None);
        });
        assert_eq!(rail(&mut app), "│✗●━━ │");
        set(&mut app, &|s| s.state = exited(1, Some("SIGKILL")));
        assert_eq!(rail(&mut app), "│✗●━━ │");
        set(&mut app, &|s| s.state = exited(0, None));
        assert_eq!(rail(&mut app), "│ ●━━ │");
        set(&mut app, &|s| {
            s.state = State::Stopping;
            s.attention = false;
        });
        assert_eq!(rail(&mut app), "│ ●━━ │");
        set(&mut app, &|s| s.state = State::Running);
        // The Worktrees panel's rail is as ever: the badges are on its rows.
        set(&mut app, &|s| s.activity = Activity::Waiting);
        app.panel = Panel::Worktrees;
        assert_eq!(rail(&mut app), "│▌●━━ │");
    }

    #[test]
    fn no_rail_where_the_right_side_would_be_left_with_too_little() {
        let mut app = app_with_session(b"");
        for w in [12, 22] {
            let rows = render(&mut app, w, 12);
            assert!(rows[0].starts_with("┏ Worktrees"), "{w}: {:?}", rows[0]);
            assert!(!rows.iter().any(|r| r.contains('≡')), "{w}");
        }
    }

    #[test]
    fn the_prs_panel_lists_each_repository_and_names_the_selected_path() {
        let mut app = app_with_session(b"hello");
        app.repos.push(Repo {
            root: PathBuf::from("/nonexistent/other"),
            worktrees: vec![],
            error: None,
        });
        app.rebuild_rows();
        app.panel = Panel::Prs;
        // Under each header, its "reading…" note.
        app.pr_list.select(Some(2));
        let rows = render(&mut app, 100, 12);
        let side = layout(rect(100, 12), Panel::Prs).sidebar;
        let sidebar: Vec<String> = rows
            .iter()
            .map(|r| {
                r.chars()
                    .skip(usize::from(side.x))
                    .take(usize::from(side.width))
                    .collect()
            })
            .collect();
        assert!(sidebar[0].starts_with("┏ PRs/MRs"), "{sidebar:?}");
        assert!(sidebar[1].contains("repo"), "{sidebar:?}");
        assert!(sidebar[3].starts_with("┃▌ other"), "{sidebar:?}");
        let all = rows.join("\n");
        assert!(all.contains("Details"), "{all}");
        assert!(all.contains("/nonexistent/other"), "{all}");
        assert!(!all.contains("hello"), "the session is hidden: {all}");
        assert!(!all.contains("a-rather-long"), "no worktrees: {all}");
    }

    /// A GitHub list of `prs`.
    fn listed(prs: Vec<PullRequest>) -> RepoPrs {
        RepoPrs::Prs {
            forge: Forge::GitHub,
            prs,
            more: false,
        }
    }

    /// A PR/MR with the fields a row shows.
    fn pull(number: u64, title: &str, source: &str, draft: bool, forge: Forge) -> PullRequest {
        PullRequest {
            number,
            title: title.into(),
            draft,
            author: "ana".into(),
            source: source.into(),
            target: "main".into(),
            fork: None,
            review: None,
            updated: "2026-12-02T14:43:59Z".into(),
            url: format!("https://example.com/{number}"),
            description: String::new(),
            forge,
        }
    }

    /// The PRs/MRs panel's lines at width 150 (a sidebar of 30), borders cut
    /// off.
    fn pr_panel(app: &mut App) -> Vec<String> {
        app.panel = Panel::Prs;
        let side = layout(rect(150, 14), Panel::Prs).sidebar;
        render(app, 150, 14)
            .iter()
            .skip(1)
            .take(12)
            .map(|r| {
                let line: String = r
                    .chars()
                    .skip(usize::from(side.x))
                    .take(usize::from(side.width))
                    .collect();
                let line = line.trim_start_matches('┃').trim_end_matches('┃');
                line.trim_end().to_string()
            })
            .collect()
    }

    #[test]
    fn a_header_on_the_last_row_shows_and_only_it_is_selected() {
        let mut app = app_with_session(b"");
        for name in ["other", "third"] {
            app.repos.push(Repo {
                root: PathBuf::from(format!("/nonexistent/{name}")),
                worktrees: vec![],
                error: None,
            });
        }
        app.rebuild_rows();
        app.panel = Panel::Prs;
        // Five rows: `repo`, its note, `other`, its note, `third`; the
        // last note is cut, not its header.
        let rows = pr_panel_rows(&mut app, 8);
        assert_eq!(
            rows[1..6],
            [
                "▌ repo",
                "    reading…",
                "  other",
                "    reading…",
                "  third"
            ],
            "{rows:?}"
        );
        // The selection is the header's line alone.
        let mut t = Terminal::new(TestBackend::new(100, 8)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer();
        let x = RAIL_WIDTH + 4;
        assert!(buf[(x, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(x, 2)].modifier.contains(Modifier::REVERSED));
        // Selecting the last header scrolls its note into view.
        app.pr_list.select(Some(4));
        let rows = pr_panel_rows(&mut app, 8);
        assert_eq!(rows[4..6], ["▌ third", "    reading…"], "{rows:?}");
    }

    /// The PRs/MRs sidebar's rows at 100 columns and `h` lines, inside its
    /// border and without trailing spaces.
    fn pr_panel_rows(app: &mut App, h: u16) -> Vec<String> {
        let side = layout(rect(100, h), Panel::Prs).sidebar;
        render(app, 100, h)
            .iter()
            .map(|r| {
                let row: String = r
                    .chars()
                    .skip(usize::from(side.x) + 1)
                    .take(usize::from(side.width - 2))
                    .collect();
                row.trim_end().to_string()
            })
            .collect()
    }

    /// How wide a terminal draws `symbol`, as tmux does: as wide as its
    /// first character, whatever follows it (a variation selector, an
    /// emoji joined to it, an accent).
    fn drawn_width(symbol: &str) -> usize {
        symbol.chars().next().map_or(1, |c| {
            unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
        })
    }

    /// What a terminal shows after it is sent the updates ratatui sends to
    /// draw `prev` on a blank screen and then turn it into `next`, as the
    /// crossterm backend sends them: a cursor move only where an update
    /// isn't the cell right after the last one, and each symbol moving the
    /// cursor by the width the terminal draws it ([`drawn_width`]). One
    /// string a row, cells under a wide symbol left out.
    fn terminal_after(prev: &Buffer, next: &Buffer) -> Vec<String> {
        let blank = Buffer::empty(prev.area);
        let mut screen = blank.clone();
        for (from, to) in [(&blank, prev), (prev, next)] {
            let (mut cursor, mut last) = ((0, 0), None);
            for (x, y, cell) in from.diff(to) {
                if last != Some((x.wrapping_sub(1), y)) {
                    cursor = (x, y);
                }
                last = Some((x, y));
                let width = drawn_width(cell.symbol()).max(1) as u16;
                if cursor.0 < screen.area.width {
                    screen[cursor] = cell.clone();
                    for k in 1..width {
                        if let Some(c) = screen.cell_mut((cursor.0 + k, cursor.1)) {
                            c.reset();
                        }
                    }
                }
                cursor.0 += width;
            }
        }
        rows_of(&screen, drawn_width)
    }

    /// `buf`'s rows as ratatui means them: cells under a wide symbol left
    /// out.
    fn shown_rows(buf: &Buffer) -> Vec<String> {
        rows_of(buf, |s| s.width())
    }

    /// `buf`'s rows, a symbol covering as many cells as `width` says.
    fn rows_of(buf: &Buffer, width: fn(&str) -> usize) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                let (mut row, mut covered) = (String::new(), 0);
                for x in 0..buf.area.width {
                    if covered > 0 {
                        covered -= 1;
                        continue;
                    }
                    let symbol = buf[(x, y)].symbol();
                    row.push_str(symbol);
                    covered = width(symbol).saturating_sub(1);
                }
                row
            })
            .collect()
    }

    /// An app on the PRs/MRs panel listing `titles` (each its PR's body
    /// too) read the way the app reads `gh`'s output.
    fn app_listing(titles: &[&str]) -> App {
        let tmp = TempDir::new("ui-emoji");
        let json = titles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                format!(
                    r#"{{"number":{},"title":"{t}","author":{{"login":"ana"}},"headRefName":"b{i}","baseRefName":"main","updatedAt":"2026-12-02T14:43:59Z","url":"https://github.com/o/r/pull/{i}","body":"{t} {t} {t}"}}"#,
                    201 + i
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let gh = fake_script(tmp.path(), "gh", &format!("cat <<'EOF'\n[{json}]\nEOF"));
        let read = forge::read(tmp.path(), Forge::GitHub, &gh, Duration::from_secs(30));
        assert!(
            matches!(&read, RepoPrs::Prs { prs, .. } if prs.len() == titles.len()),
            "{read:?}"
        );
        let mut app = app_with_session(b"");
        app.prs.insert(PathBuf::from("/nonexistent/repo"), read);
        app.rebuild_rows();
        app.panel = Panel::Prs;
        app
    }

    /// Every selection after every other, on a list short enough to
    /// scroll, and the help over each: each redraw shows what a full draw
    /// does.
    fn assert_redraws_match(app: &mut App, width: u16) {
        let rows = app.pr_rows.len();
        let frame = |app: &mut App, i, mode| {
            app.pr_list.select(Some(i));
            app.mode = mode;
            let mut t = Terminal::new(TestBackend::new(width, 10)).unwrap();
            t.draw(|f| draw(f, app)).unwrap();
            t.backend().buffer().clone()
        };
        for from in 0..rows {
            for to in 0..rows {
                let prev = frame(app, from, Mode::Normal);
                let next = frame(app, to, Mode::Normal);
                assert_eq!(
                    terminal_after(&prev, &next),
                    shown_rows(&next),
                    "from row {from} to row {to}"
                );
            }
            let prev = frame(app, from, Mode::Normal);
            let next = frame(app, from, Mode::Help);
            assert_eq!(
                terminal_after(&prev, &next),
                shown_rows(&next),
                "help over row {from}"
            );
            assert_eq!(
                terminal_after(&next, &prev),
                shown_rows(&prev),
                "help closed over row {from}"
            );
        }
    }

    #[test]
    fn emoji_titles_redraw_as_a_full_draw_shows_them() {
        // Gitmoji titles, with the emoji selector U+FE0F, as `gh` gives
        // them.
        let mut app = app_listing(&[
            "♻\u{fe0f} refactor the config loader",
            "⚡\u{fe0f} speed up the parser ⚡\u{fe0f} speed up the parser",
            "✏\u{fe0f} fix typos in README",
            "🏷\u{fe0f} add types",
            "plain title here",
        ]);
        assert_redraws_match(&mut app, 90);
    }

    #[test]
    fn emoji_ratatui_and_terminals_measure_apart_redraw_as_a_full_draw() {
        // The text selector U+FE0E after an emoji (ratatui 1 cell, a
        // terminal 2) and emoji joined with U+200D around a U+FE0F
        // (ratatui 3 cells once the selector goes, a terminal 1 or 2),
        // beside what both already measure alike.
        let mut app = app_listing(&[
            "thumbs 👍\u{fe0e} up here ok",
            "watch ⌚\u{fe0e} on wrist here",
            "bug 🐛\u{fe0e} text ✅\u{fe0e} here",
            "check ✔\u{fe0e} only here ok",
            "rainbow 🏳\u{fe0f}\u{200d}🌈 flag ok here",
            "fire ❤\u{fe0f}\u{200d}🔥 heart ok here",
            "beard 🧔\u{200d}♂\u{fe0f} man ok here",
            "shrug 🤷\u{200d}♀\u{fe0f} woman ok here",
            "eye 👁\u{fe0f}\u{200d}🗨\u{fe0f} bubble ok here",
            "accent e\u{301} a\u{301}\u{302} ก\u{e49} here",
            "skin 👋🏽 astro 🧑🏽\u{200d}🚀 coder 👨\u{200d}💻",
            "family 👨\u{200d}👩\u{200d}👧\u{200d}👦 keycap #\u{fe0f}\u{20e3} 1\u{fe0f}\u{20e3}",
            "zw a\u{200b}b\u{200c}c\u{200d}d here ok",
        ]);
        for width in [90, 120] {
            assert_redraws_match(&mut app, width);
        }
    }

    #[test]
    fn the_prs_panel_lists_each_repository_with_its_count_and_rows() {
        let mut app = app_with_session(b"");
        let root = PathBuf::from("/nonexistent/repo");
        app.prs.insert(
            root,
            listed(vec![
                pull(12, "Add the thing", "ana-thing", false, Forge::GitHub),
                pull(
                    13,
                    "WIP",
                    "a-rather-long-worktree-name",
                    true,
                    Forge::GitHub,
                ),
                pull(7, "Do it", "feat", false, Forge::GitLab),
            ]),
        );
        app.rebuild_rows();
        app.pr_list.select(Some(0));
        let lines = pr_panel(&mut app);
        assert_eq!(lines[0], "▌ repo (3)", "{lines:?}");
        assert_eq!(lines[1], "    #12 Add the thing", "{lines:?}");
        // A draft has its mark; a worktree on the branch has its own,
        // just past the longest title, so marks line up near the titles.
        assert_eq!(
            lines[2],
            format!("  ✎ #13 WIP{}⎇", " ".repeat(11)),
            "{lines:?}"
        );
        assert_eq!(lines[3], "    !7 Do it", "{lines:?}");
    }

    /// The right side's lines at width 150 and height 24, its borders cut
    /// off and trailing blanks trimmed.
    fn pr_details(app: &mut App) -> Vec<String> {
        pr_details_at(app, 150, 24)
    }

    /// `pr_details` at width `w` and height `h`.
    fn pr_details_at(app: &mut App, w: u16, h: u16) -> Vec<String> {
        app.panel = Panel::Prs;
        let right = layout(rect(w, h), Panel::Prs).right.unwrap();
        render(app, w, h)
            .iter()
            .skip(1)
            .take(usize::from(right.height).saturating_sub(2))
            .map(|r| {
                let line: String = r
                    .chars()
                    .skip(usize::from(right.x) + 2)
                    .take(usize::from(right.width).saturating_sub(4))
                    .collect();
                line.trim_end().to_string()
            })
            .collect()
    }

    #[test]
    fn the_details_of_a_pr_show_its_fields_and_description() {
        let mut app = app_with_session(b"");
        let mut pr = pull(12, "Draft: Add the thing", "ana-thing", true, Forge::GitHub);
        pr.review = Some("approved".into());
        pr.description = "First line.\r\nSecond line.".into();
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let lines = pr_details(&mut app);
        // The draft marker is left to `state`.
        assert_eq!(lines[0], "Add the thing", "{lines:?}");
        assert_eq!(lines[2], "number    #12", "{lines:?}");
        assert_eq!(lines[3], "state     draft", "{lines:?}");
        assert_eq!(lines[4], "author    ana", "{lines:?}");
        assert_eq!(lines[5], "branch    ana-thing → main", "{lines:?}");
        assert_eq!(lines[6], "review    approved", "{lines:?}");
        // How long ago, then the local time (`updated_text` has the cases).
        assert!(lines[7].starts_with("updated   "), "{lines:?}");
        assert!(lines[7].contains(" ago (20"), "{lines:?}");
        assert_eq!(lines[8], "url       https://example.com/12", "{lines:?}");
        assert_eq!(lines[10], "Description", "{lines:?}");
        assert_eq!(lines[11], "First line.", "{lines:?}");
        assert_eq!(lines[12], "Second line.", "{lines:?}");
    }

    #[test]
    fn a_gitlab_mr_shows_its_merge_status_and_a_fork_its_owner() {
        let mut app = app_with_session(b"");
        let mut mr = pull(7, "Do it", "main", false, Forge::GitLab);
        mr.review = Some("CI must pass".into());
        mr.fork = Some(String::new());
        let mut pr = pull(8, "From a fork", "main", false, Forge::GitHub);
        pr.fork = Some("someone".into());
        let mut own = pull(9, "Ours", "main", false, Forge::GitHub);
        own.review = Some("required".into());
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![mr, pr, own]),
        );
        // The main worktree is on `main`, as both forks' branches are named.
        app.repos[0].worktrees[0].branch = Some("main".into());
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let lines = pr_details(&mut app);
        assert_eq!(lines[5], "branch    main (fork) → main", "{lines:?}");
        assert_eq!(lines[6], "merge     CI must pass", "{lines:?}");
        app.pr_list.select(Some(2));
        let lines = pr_details(&mut app);
        assert_eq!(lines[5], "branch    someone:main → main", "{lines:?}");
        app.pr_list.select(Some(3));
        let lines = pr_details(&mut app);
        assert_eq!(lines[5], "branch    main → main", "{lines:?}");
        assert_eq!(lines[6], "review    required", "{lines:?}");
        // Only the repository's own branch has the local mark.
        let rows = pr_panel(&mut app);
        assert_eq!(rows[1], "    !7 Do it", "{rows:?}");
        assert_eq!(rows[2], "    #8 From a fork", "{rows:?}");
        // Just after the longest title, not at the list's far edge.
        assert_eq!(
            rows[3],
            format!("▌   #9 Ours{}⎇", " ".repeat(8)),
            "{rows:?}"
        );
    }

    #[test]
    fn a_long_field_is_cut_on_its_line() {
        let mut app = app_with_session(b"");
        let mut pr = pull(7, "Do it", "feat", false, Forge::GitLab);
        pr.url = format!(
            "https://gitlab.example/{}/-/merge_requests/7",
            "group/".repeat(20)
        );
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let lines = pr_details(&mut app);
        assert!(
            lines[7].starts_with("url       https://gitlab.example/group/"),
            "{lines:?}"
        );
        // In the middle, so the end that names it shows.
        assert!(lines[7].ends_with("/-/merge_requests/7"), "{lines:?}");
        assert!(lines[7].contains('…'), "{lines:?}");
        assert_eq!(lines[8], "", "{lines:?}");
        assert_eq!(ellipsize_middle("abcdefghij", 7), "abc…hij");
        assert_eq!(ellipsize_middle("abcdefghij", 6), "ab…hij");
        assert_eq!(ellipsize_middle("abc", 3), "abc");
    }

    #[test]
    fn a_drafts_row_drops_the_forges_draft_marker() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![pull(
                989,
                "Draft: feat: add logs",
                "x",
                true,
                Forge::GitLab,
            )]),
        );
        app.rebuild_rows();
        let rows = pr_panel(&mut app);
        assert_eq!(rows[1], "  ✎ !989 feat: add logs", "{rows:?}");
    }

    #[test]
    fn updated_is_an_age_and_the_local_time() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let stamp = "2026-12-02T14:43:59Z";
        let then = 1_796_222_639;
        let local = local_time(then as i64).unwrap();
        assert_eq!(local.len(), "2026-12-02 14:43".len(), "{local}");
        for (after, ago) in [
            (0, "just now"),
            (59, "just now"),
            (60, "1 minute ago"),
            (5 * 60 + 59, "5 minutes ago"),
            (3600, "1 hour ago"),
            (3 * 3600 + 5, "3 hours ago"),
            (86_400, "1 day ago"),
            (2 * 86_400, "2 days ago"),
            (45 * 86_400, "1 month ago"),
            (800 * 86_400, "2 years ago"),
        ] {
            assert_eq!(
                updated_text(stamp, at(then + after)),
                format!("{ago} ({local})"),
                "{after}"
            );
        }
        // A clock behind the forge's.
        assert!(updated_text(stamp, at(then - 30)).starts_with("just now"));
        // What doesn't parse is shown as it came.
        assert_eq!(updated_text("yesterday", at(then)), "yesterday");
    }

    #[test]
    fn a_long_description_scrolls_and_its_note_says_how() {
        let mut app = app_with_session(b"");
        let mut pr = pull(1, "Long", "x", false, Forge::GitHub);
        pr.description = (1..=40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let lines = pr_details(&mut app);
        assert_eq!(lines[10], "line 1", "{lines:?}");
        // Under the room's last line, the cut note names the key.
        let note = lines.iter().find(|l| l.starts_with('…')).unwrap();
        assert!(note.ends_with("more lines, PgDn"), "{lines:?}");
        let view = app.pr_details_view;
        assert!(view.page_down > 0 && view.max > 0, "{view:?}");

        // Scrolled to the end: the last line shown, and the first says
        // how much is above.
        app.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::SHIFT));
        let lines = pr_details(&mut app);
        assert!(lines.iter().any(|l| l == "line 40"), "{lines:?}");
        assert!(lines[0].ends_with(" lines above, PgUp"), "{lines:?}");
        assert!(!lines[1..].iter().any(|l| l.starts_with('…')), "{lines:?}");
        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        let lines = pr_details(&mut app);
        assert!(!lines.iter().any(|l| l == "line 40"), "{lines:?}");
        // Another row starts at its top.
        assert!(app.pr_details_scroll() > 0);
        app.on_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(app.pr_details_scroll(), 0);
    }

    #[test]
    fn paging_the_details_shows_every_line_and_the_note_stays_on_the_last_row() {
        let is_note = |l: &String| l.starts_with("… ");
        let is_hint = |l: &String| l.contains("read PRs/MRs") || l.contains("in the browser");
        // With the hints under the details (150x24) and without (100x12).
        for (w, h) in [(150, 24), (100, 12), (100, 11)] {
            let mut app = app_with_session(b"");
            let mut pr = pull(1, "Long", "x", false, Forge::GitHub);
            pr.review = Some("approved".into());
            pr.description = (1..=40)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n\n");
            app.prs
                .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
            app.rebuild_rows();
            app.pr_list.select(Some(1));
            let all: Vec<String> = pr_details_at(&mut app, w, 200)
                .into_iter()
                .filter(|l| !l.is_empty() && !is_hint(l))
                .collect();
            assert!(all.contains(&"url       https://example.com/1".to_string()));
            let seen_on = |app: &mut App| {
                let rows = pr_details_at(app, w, h);
                // The bottom note is on the last row of the text, or on a
                // heading's just above it: under it at most a blank row
                // for that, the blank line and the hints.
                if let Some(at) = rows.iter().rposition(|l| is_note(l) && l.contains("more")) {
                    let under = &rows[at + 1..];
                    let blank = under.iter().take_while(|l| l.is_empty()).count();
                    assert!(
                        blank <= 2 && under[blank..].iter().all(is_hint),
                        "{w}x{h}: {rows:?}"
                    );
                }
                rows.into_iter()
                    .filter(|l| !l.is_empty() && !is_note(l) && !is_hint(l))
                    .collect::<Vec<_>>()
            };
            for (key, start) in [
                (KeyCode::PageDown, KeyCode::Home),
                (KeyCode::PageUp, KeyCode::End),
            ] {
                app.on_key(KeyEvent::new(start, KeyModifiers::SHIFT));
                let mut seen: Vec<String> = seen_on(&mut app);
                loop {
                    let before = app.pr_details_scroll();
                    app.on_key(KeyEvent::new(key, KeyModifiers::NONE));
                    if app.pr_details_scroll() == before {
                        break;
                    }
                    let page = seen_on(&mut app);
                    let ends = [0, app.pr_details_view.max].contains(&app.pr_details_scroll());
                    // Pages meet: none shows a line of the one before,
                    // but the first or last page, which stops at the end,
                    // and a page up ending in a heading the page before's
                    // top note covered, which shows the line after it again.
                    let again: Vec<&String> = page.iter().filter(|l| seen.contains(l)).collect();
                    let after_heading = key == KeyCode::PageUp
                        && again.len() == 1
                        && page.len() >= 2
                        && page[page.len() - 2] == "Description"
                        && again[0] == &page[page.len() - 1];
                    assert!(
                        ends || again.is_empty() || after_heading,
                        "{w}x{h} {key:?}: {page:?} after {seen:?}"
                    );
                    seen.extend(page);
                }
                for l in &all {
                    assert!(seen.contains(l), "{w}x{h} {key:?}: {l} never shown");
                }
            }
        }
    }

    #[test]
    fn short_details_keep_their_lines_for_the_content_not_the_hints() {
        let mut app = app_with_session(b"");
        app.panel = Panel::Prs;
        let mut pr = pull(1, "Long", "x", false, Forge::GitHub);
        pr.description = "words ".repeat(200);
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let hinted = |app: &mut App, w, h| {
            render(app, w, h)
                .iter()
                .any(|r| r.contains("open in the browser"))
        };
        // The hints would take three of nine lines, or most of them on a
        // narrow screen: the content gets them.
        for (w, h) in [(200, 12), (55, 12)] {
            assert!(!hinted(&mut app, w, h), "{w}x{h}");
            let all = render(&mut app, w, h).join("\n");
            assert!(all.contains("… "), "the cut note stays: {all}");
        }
        assert!(hinted(&mut app, 200, 16));
        assert!(hinted(&mut app, 120, 40));
        // Content that fits whole keeps them: a header's four lines and
        // its hint in seven.
        app.pr_list.select(Some(0));
        let rows = render(&mut app, 200, 10);
        assert!(
            rows.iter().any(|r| r.contains("r read PRs/MRs again")),
            "{rows:#?}"
        );
    }

    #[test]
    fn short_worktree_details_keep_their_lines_for_the_content_too() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        let hinted = |rows: &[String]| rows.iter().any(|r| r.contains("start Claude"));
        // 90x10: six lines of facts and two hints (and a blank) in eight
        // rows.
        let rows = render(&mut app, 90, 10);
        assert!(!hinted(&rows), "{rows:#?}");
        assert!(
            rows.iter().any(|r| r.contains("status    clean")),
            "{rows:#?}"
        );
        assert!(!rows.iter().any(|r| r.contains("more line")), "{rows:#?}");
        // With room, the hints are back.
        assert!(hinted(&render(&mut app, 90, 20)));
    }

    #[test]
    fn narrow_details_drop_their_title_and_split_no_word() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        let all = |app: &mut App, w| render(app, w, 30).join("\n");
        // 39 wide: inner 12 columns, titled, values under their labels,
        // hints wrapped under their action.
        let shown = all(&mut app, 39);
        assert!(shown.contains("╭ Details ─────╮"), "{shown}");
        assert!(shown.contains("│ branch       │"), "{shown}");
        assert!(shown.contains("│   a-rather-… │"), "{shown}");
        assert!(shown.contains("│ ⏎ start      │"), "{shown}");
        assert!(shown.contains("│   Claude in  │"), "{shown}");
        // 37 wide, inner 10: a hint with a word too wide for that goes
        // whole.
        app.open_in_window = true;
        app.list.select(Some(0));
        let shown = all(&mut app, 37);
        assert!(shown.contains("╭ Details ───╮"), "{shown}");
        assert!(shown.contains("│ n new      │"), "{shown}");
        assert!(!shown.contains("⏎"), "{shown}");
        // Narrower, an empty frame: no title run into the corner, no
        // words a few letters to a line.
        for w in [33, 29, 26] {
            let shown = all(&mut app, w);
            assert!(!shown.contains("Det"), "{w}: {shown}");
            assert!(!shown.contains("⏎"), "{w}: {shown}");
            assert!(!shown.contains("branch"), "{w}: {shown}");
        }
    }

    #[test]
    fn wrapped_details_lines_go_under_their_text() {
        let text =
            |lines: Vec<Line>| -> Vec<String> { lines.iter().map(ToString::to_string).collect() };
        assert_eq!(
            text(hanging(
                vec![Span::raw("✗ ")],
                "HTTP 401: Bad credentials. Try gh auth login",
                Style::new(),
                20
            )),
            ["✗ HTTP 401: Bad", "  credentials. Try", "  gh auth login"]
        );
        assert_eq!(
            text(hanging(
                vec![Span::raw("✗ ")],
                "at (https://api.github.com/graphql).",
                Style::new(),
                20
            )),
            ["✗ at (https://api.", "  github.com/", "  graphql)."]
        );
        // A line doesn't start with the punctuation after a word that just
        // misses the room: the break goes after its last `/`.
        assert_eq!(
            text(hanging(
                vec![Span::raw("✗ ")],
                "Bad credentials (https://api.github.com/graphql). Try gh",
                Style::new(),
                34
            )),
            [
                "✗ Bad credentials",
                "  (https://api.github.com/",
                "  graphql). Try gh"
            ]
        );
        // At any width, no line is too wide or starts with a piece's `.`,
        // `)` or `/`.
        let line = "HTTP 401: Bad credentials (https://api.github.com/graphql). Try it";
        for room in 10..60 {
            for l in text(hanging(vec![Span::raw("✗ ")], line, Style::new(), room)) {
                assert!(l.width() <= room, "{room}: {l}");
                let text: String = l.chars().skip(2).collect();
                assert!(!text.starts_with(['.', ')', '/']), "{room}: {l}");
            }
        }
        // Else before a letter.
        assert_eq!(break_word("abcdefghij..", 10), ["abcdefghi", "j.."]);
        assert_eq!(break_word("abcdefghijklm", 10), ["abcdefghij", "klm"]);
        // With no letter to break before, it fills the line.
        assert_eq!(break_word("a)))))))))))", 10), ["a)))))))))", "))"]);
        assert_eq!(
            text(hanging(
                vec![label("open")],
                "50+ (the first 50 are listed)",
                Style::new(),
                22
            )),
            [
                "open      50+ (the",
                "          first 50 are",
                "          listed)"
            ]
        );
        assert_eq!(list_marker("- item"), Some(2));
        assert_eq!(list_marker("  * item"), Some(4));
        assert_eq!(list_marker("12. item"), Some(4));
        assert_eq!(list_marker("**bold**"), None);
        assert_eq!(list_marker("-1 is less"), None);
        assert_eq!(list_marker("plain"), None);

        // In the details: a failure line and a list item.
        let mut app = app_with_session(b"");
        app.panel = Panel::Prs;
        let mut pr = pull(1, "T", "x", false, Forge::GitHub);
        pr.description = "- A folder has one invite link that anyone may open".into();
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let all = render(&mut app, 63, 24).join("\n");
        assert!(all.contains("│ - A folder has one invite    │"), "{all}");
        assert!(all.contains("│   link that anyone may open  │"), "{all}");
    }

    #[test]
    fn the_cut_note_is_never_cut_itself() {
        assert_eq!(
            cut_note(146, true, 40).to_string(),
            "… 146 more lines, PgDn"
        );
        assert_eq!(cut_note(146, true, 16).to_string(), "… 146 more lines");
        assert_eq!(cut_note(3, false, 8).to_string(), "… 3 more");
        assert_eq!(cut_note(3, false, 6).to_string(), "… 3");
        assert_eq!(cut_note(300, false, 2).to_string(), "…");
        assert_eq!(above_note(1, 40).to_string(), "… 1 line above, PgUp");
        assert_eq!(above_note(12, 16).to_string(), "… 12 lines above");
        assert_eq!(above_note(12, 10).to_string(), "… 12 above");
        assert_eq!(above_note(12, 2).to_string(), "…");
    }

    #[test]
    fn the_prs_panel_says_more_past_the_limit() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            RepoPrs::Prs {
                forge: Forge::GitHub,
                prs: vec![pull(1, "A", "a", false, Forge::GitHub)],
                more: true,
            },
        );
        app.rebuild_rows();
        app.pr_list.select(Some(0));
        assert_eq!(pr_panel(&mut app)[0], "▌ repo (1+)");
        let lines = pr_details(&mut app);
        assert_eq!(
            lines[3], "open      1+ (the first 1 are listed)",
            "{lines:?}"
        );
    }

    #[test]
    fn an_empty_gitlab_list_says_mrs() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            RepoPrs::Prs {
                forge: Forge::GitLab,
                prs: vec![],
                more: false,
            },
        );
        app.rebuild_rows();
        let rows = pr_panel(&mut app);
        assert_eq!(rows[1], "    no open MRs", "{rows:?}");
    }

    #[test]
    fn a_header_being_read_again_has_a_spinner() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![pull(1, "A", "a", false, Forge::GitHub)]),
        );
        app.rebuild_rows();
        app.pr_list.select(Some(0));
        assert_eq!(pr_panel(&mut app)[0], "▌ repo (1)");
        app.mark_pr_read_pending(Path::new("/nonexistent/repo"));
        // In the count's place, so a long name is cut no more while it
        // shows (see `a_header_keeps_its_name_while_read_again`).
        let row = &pr_panel(&mut app)[0];
        assert!(row.starts_with("▌ repo "), "{row}");
        assert!(SPINNER.iter().any(|s| row.ends_with(s)), "{row}");
        assert!(!row.contains("(1)"), "{row}");
        // The details say it too, after the count it keeps meanwhile.
        let lines = pr_details(&mut app);
        let open = lines.iter().find(|l| l.starts_with("open ")).unwrap();
        assert!(open.starts_with("open      1 "), "{lines:?}");
        assert!(SPINNER.iter().any(|s| open.ends_with(s)), "{lines:?}");
    }

    #[test]
    fn a_narrow_right_side_goes_to_the_sidebar() {
        let mut app = app_with_session(b"");
        app.panel = Panel::Prs;
        // 28 columns: a rail of 7 and a right side of 5 would leave 1 to
        // read; the sidebar takes them.
        let rows = render(&mut app, 28, 10);
        assert!(rows[0].ends_with("┓"), "{rows:?}");
        assert!(!rows.iter().any(|r| r.contains("Details")), "{rows:?}");
    }

    #[test]
    fn the_prs_panel_without_repositories_says_how_to_list_some() {
        let mut app = App::with_repos(vec![]);
        app.panel = Panel::Prs;
        let all = render(&mut app, 100, 12).join("\n");
        assert!(all.contains("Getting started"), "{all}");
        assert!(
            all.contains("Add a repository (a) to list its PRs/MRs."),
            "{all}"
        );
    }

    #[test]
    fn a_first_read_has_a_spinner_and_its_hint_says_read_not_again() {
        let mut app = app_with_session(b"");
        app.rebuild_rows();
        app.pr_list.select(Some(0));
        // Unread and not being read: the plain note.
        assert_eq!(pr_panel(&mut app)[1], "    reading…");
        let lines = pr_details(&mut app);
        assert_eq!(lines[3], "open      reading…", "{lines:?}");
        assert!(lines.iter().any(|l| l == "r read PRs/MRs"), "{lines:?}");
        app.mark_pr_read_pending(Path::new("/nonexistent/repo"));
        // Its spinner where a PR's draft mark is, in the accent colour.
        let row = &pr_panel(&mut app)[1];
        let spin: String = row.chars().skip(4).take(1).collect();
        assert!(SPINNER.contains(&spin.as_str()), "{row}");
        assert!(
            row.starts_with("    ") && row.ends_with(" reading…"),
            "{row}"
        );
        let mut t = Terminal::new(TestBackend::new(150, 24)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer();
        let cell = (0..150)
            .map(|x| &buf[(x, 2)])
            .find(|c| SPINNER.contains(&c.symbol()))
            .unwrap();
        assert_eq!(cell.fg, ACCENT);
        // In the details, on the row the count takes once read.
        let lines = pr_details(&mut app);
        let reading = lines[3].strip_prefix("open      ").unwrap();
        assert!(reading.ends_with(" reading…"), "{lines:?}");
        assert!(SPINNER.iter().any(|s| reading.starts_with(s)), "{lines:?}");
        assert!(lines.iter().any(|l| l == "r read PRs/MRs"), "{lines:?}");
        // Once read, "again".
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![]));
        let lines = pr_details(&mut app);
        assert!(
            lines.iter().any(|l| l == "r read PRs/MRs again"),
            "{lines:?}"
        );
    }

    #[test]
    fn narrow_details_put_a_value_under_its_label() {
        let mut app = app_with_session(b"");
        let mut pr = pull(7, "Do it", "feature/branch-1", false, Forge::GitHub);
        pr.review = Some("changes requested".into());
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        // 55 wide, the narrowest details: 10 columns beside the label, too
        // few for most values; one that fits whole stays beside it.
        let lines = pr_details_at(&mut app, 55, 30);
        assert!(lines.iter().any(|l| l == "state     open"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "number    #7"), "{lines:?}");
        let review = lines.iter().position(|l| l == "review").unwrap();
        assert_eq!(lines[review + 1], "  changes requested", "{lines:?}");
        let url = lines.iter().position(|l| l == "url").unwrap();
        assert!(lines[url + 1].ends_with("/7"), "{lines:?}");
        assert!(lines[url + 1].len() > "  ht…l/7".len(), "{lines:?}");
        // The header's fields too.
        app.pr_list.select(Some(0));
        let lines = pr_details_at(&mut app, 55, 30);
        assert_eq!(lines[2], "path", "{lines:?}");
        assert_eq!(lines[3], "  /nonexistent/repo", "{lines:?}");
        assert_eq!(lines[4], "open      1", "{lines:?}");
        assert_eq!(lines[6], "r read PRs/MRs again", "{lines:?}");
        // `updated` drops its local time rather than cut it, beside or
        // under its label.
        app.pr_list.select(Some(1));
        let ago = |lines: &[String]| {
            lines
                .iter()
                .find(|l| l.contains(" ago"))
                .cloned()
                .unwrap_or_default()
        };
        let lines = pr_details_at(&mut app, 55, 30);
        assert!(ago(&lines).ends_with(" ago"), "{lines:?}");
        let lines = pr_details_at(&mut app, 61, 30);
        assert!(
            ago(&lines).starts_with("updated   ") && ago(&lines).ends_with(" ago"),
            "{lines:?}"
        );
        let lines = pr_details(&mut app);
        assert!(ago(&lines).ends_with(')'), "whole where it fits: {lines:?}");
        // A value too long beside the label goes whole under it where it
        // fits there (61 wide: 16 columns beside, 24 under), rather than
        // cut beside it.
        let branch = |lines: &[String]| {
            let at = lines.iter().position(|l| l.starts_with("branch")).unwrap();
            lines[at..at + 2].to_vec()
        };
        for w in [60, 61, 63] {
            let lines = pr_details_at(&mut app, w, 30);
            assert_eq!(
                branch(&lines),
                ["branch", "  feature/branch-1 → main"],
                "{w}: {lines:?}"
            );
            assert!(lines.iter().any(|l| l == "state     open"), "{lines:?}");
        }
        // One too long for both is cut beside the label from 16 columns
        // there (61 wide), else under it.
        let long = "feature/a-much-longer-branch-name";
        if let Some(RepoPrs::Prs { prs, .. }) = app.prs.values_mut().next() {
            prs[0].source = long.into();
        }
        let lines = pr_details_at(&mut app, 61, 30);
        // The source is cut: where it goes stays.
        assert_eq!(branch(&lines)[0], "branch    feature/… → main", "{lines:?}");
        let lines = pr_details_at(&mut app, 60, 30);
        assert_eq!(branch(&lines)[0], "branch", "{lines:?}");
        assert!(branch(&lines)[1].starts_with("  feature/a-"), "{lines:?}");
    }

    #[test]
    fn a_pr_offers_enter_to_open_it_and_a_header_does_not() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![pull(7, "Do it", "feat", false, Forge::GitLab)]),
        );
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let lines = pr_details(&mut app);
        assert!(
            lines.iter().any(|l| l == "⏎ open in the browser"),
            "{lines:?}"
        );
        app.pr_list.select(Some(0));
        let lines = pr_details(&mut app);
        assert!(lines.iter().all(|l| !l.contains("⏎")), "{lines:?}");
    }

    #[test]
    fn a_pr_without_review_or_description_says_so() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![pull(7, "Do it", "feat", false, Forge::GitLab)]),
        );
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let lines = pr_details(&mut app);
        assert_eq!(lines[2], "number    !7", "{lines:?}");
        assert_eq!(lines[3], "state     open", "{lines:?}");
        // No review line: the next field follows the branch.
        assert_eq!(lines[5], "branch    feat → main", "{lines:?}");
        assert!(lines[6].starts_with("updated   "), "{lines:?}");
        assert_eq!(lines[9], "Description", "{lines:?}");
        assert_eq!(lines[10], "(no description)", "{lines:?}");
    }

    #[test]
    fn a_header_shows_its_count_note_or_whole_failure_line() {
        let mut app = app_with_session(b"");
        let root = PathBuf::from("/nonexistent/repo");
        app.prs.insert(
            root.clone(),
            listed(vec![
                pull(1, "A", "a", false, Forge::GitHub),
                pull(2, "B", "b", false, Forge::GitHub),
            ]),
        );
        app.rebuild_rows();
        app.pr_list.select(Some(0));
        let lines = pr_details(&mut app);
        assert_eq!(lines[2], "path      /nonexistent/repo", "{lines:?}");
        assert_eq!(lines[3], "open      2", "{lines:?}");

        // Whatever the read found takes the same row.
        app.prs.insert(root.clone(), RepoPrs::NoForge);
        let lines = pr_details(&mut app);
        assert_eq!(lines[3], "open      no GitHub/GitLab remote", "{lines:?}");

        // No open ones: `none`, not `open 0`.
        app.prs.insert(root.clone(), listed(vec![]));
        let lines = pr_details(&mut app);
        assert_eq!(lines[3], "open      none", "{lines:?}");

        // A failure line far wider than the right side is shown whole,
        // wrapped under its start.
        let line = "gh: HTTP 401: Bad credentials, run gh auth login to authenticate with your \
                    account and try again, then press r to read the pull requests once more";
        app.prs.insert(root, RepoPrs::Failed(line.into()));
        let lines = pr_details(&mut app);
        let shown = lines[3..].join(" ");
        let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(shown.starts_with(&format!("open ✗ {line}")), "{lines:?}");
        assert!(lines[4].starts_with(&" ".repeat(LABEL + 2)), "{lines:?}");
    }

    /// The header's details begin with the repository name.
    #[test]
    fn a_header_names_its_repository_on_the_right() {
        let mut app = app_with_session(b"");
        app.pr_list.select(Some(0));
        let lines = pr_details(&mut app);
        assert_eq!(lines[0], "repo", "{lines:?}");
        // A long name wraps, as a title does, rather than being cut.
        let long = "a-really-extraordinarily-long-repository-name-for-testing";
        app.repos[0].root = PathBuf::from(format!("/nonexistent/{long}"));
        let lines = pr_details_at(&mut app, 60, 12);
        assert_eq!(lines[..3].concat(), long, "{lines:?}");
    }

    #[test]
    fn a_long_title_is_cut_before_the_local_mark() {
        let mut app = app_with_session(b"");
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![pull(
                1,
                "A title far longer than the sidebar is wide, even on the PRs/MRs panel",
                "a-rather-long-worktree-name",
                false,
                Forge::GitHub,
            )]),
        );
        app.rebuild_rows();
        let lines = pr_panel(&mut app);
        assert_eq!(
            lines[1], "    #1 A title far longer than the sidebar is wide, ev… ⎇",
            "{lines:?}"
        );
    }

    #[test]
    fn a_cut_title_has_no_space_before_its_ellipsis_and_keeps_a_few_letters() {
        let mut app = app_with_session(b"");
        app.panel = Panel::Prs;
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(vec![
                pull(14, "Fix thing 2", "elsewhere", false, Forge::GitHub),
                pull(
                    1144,
                    "Add things",
                    "a-rather-long-worktree-name",
                    false,
                    Forge::GitHub,
                ),
            ]),
        );
        app.rebuild_rows();
        // 16 columns: a 16-column sidebar, 11 for a row.
        let rows = render(&mut app, 16, 8);
        assert!(rows[2].contains("   #14 Fix…  ┃"), "{rows:?}");
        // Too little room for both: the title stays, the local mark goes.
        assert!(rows[3].contains("   #1144 Ad… ┃"), "{rows:?}");
        assert_eq!(ellipsize_words("Fix thing 2", 5), "Fix…");
        assert_eq!(ellipsize_words("Fix thing", 9), "Fix thing");
    }

    #[test]
    fn a_header_counts_only_a_list_and_says_why_it_has_none() {
        let mut app = app_with_session(b"");
        for name in ["empty", "bare", "broken"] {
            app.repos.push(Repo {
                root: PathBuf::from(format!("/nonexistent/{name}")),
                worktrees: vec![],
                error: None,
            });
        }
        app.prs
            .insert(PathBuf::from("/nonexistent/empty"), listed(vec![]));
        app.prs
            .insert(PathBuf::from("/nonexistent/bare"), RepoPrs::NoForge);
        app.prs.insert(
            PathBuf::from("/nonexistent/broken"),
            RepoPrs::Failed("gh not found (is it installed?)".into()),
        );
        app.rebuild_rows();
        let lines = pr_panel(&mut app);
        // `repo` has no result yet: reading, no count.
        assert_eq!(lines[0], "▌ repo", "{lines:?}");
        assert_eq!(lines[1], "    reading…", "{lines:?}");
        // An empty list's note says it: no `(0)` as well.
        assert_eq!(lines[2], "  empty", "{lines:?}");
        assert_eq!(lines[3], "    no open PRs", "{lines:?}");
        assert_eq!(lines[4], "  bare", "{lines:?}");
        assert_eq!(lines[5], "    no GitHub/GitLab remote", "{lines:?}");
        assert_eq!(lines[6], "  broken", "{lines:?}");
        // A failure has the error mark, so it does not rest on red.
        assert_eq!(
            lines[7], "    ✗ gh not found (is it installed?)",
            "{lines:?}"
        );
    }

    #[test]
    fn the_prs_panel_without_repositories_says_so() {
        let mut app = App::with_repos(vec![]);
        app.panel = Panel::Prs;
        let all = render(&mut app, 100, 12).join("\n");
        assert!(all.contains("PRs/MRs"), "{all}");
        assert!(all.contains("No repositories"), "{all}");
        assert!(all.contains(" a add one"), "{all}");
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
            changes: vec![],
            unkept: false,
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

    /// The screen's rows as a terminal shows them: a wide character hides
    /// the cell after it.
    fn render(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let buf = t.backend().buffer();
        (0..h)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < w {
                    let symbol = buf[(x, y)].symbol();
                    row.push_str(symbol);
                    x += symbol.width().max(1) as u16;
                }
                row
            })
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
    }

    #[test]
    fn render_narrow_keeps_sidebar() {
        let mut app = app_with_session(b"hello");
        let rows = render(&mut app, 40, 12);
        assert!(rows[0].contains("┏ Worktrees"), "{:?}", rows[0]);
        let all = rows.join("\n");
        assert!(all.contains("Too small"), "{all}");
        assert!(!all.contains("hello"));
    }

    #[test]
    fn a_focused_session_on_a_narrow_screen_is_drawn() {
        // Where the PRs/MRs panel leaves its details out, the Worktrees
        // panel still draws Claude's pane, focused and saying it's too
        // small, rather than a sidebar with the keyboard gone elsewhere.
        let mut app = app_with_session(b"hello");
        app.set_focus(Focus::Pane);
        for w in [26, 33, 38] {
            let rows = render(&mut app, w, 12);
            assert!(rows[0].contains("╭ Worktrees"), "{w}: {rows:?}");
            assert!(rows[0].ends_with("┓"), "{w}: {rows:?}");
            // Its words whole, or none where the pane is too narrow for
            // them.
            let all = rows.join("\n");
            assert_eq!(all.contains("Too"), w > 26, "{w}: {rows:?}");
            assert!(!all.contains("┃T┃"), "{w}: {rows:?}");
        }
    }

    #[test]
    fn status_message_fades_but_an_error_stays() {
        let mut app = app_with_session(b"");
        let long_ago = Instant::now() - crate::app::STATUS_FOR;
        app.info("Created a");
        assert!(render(&mut app, 100, 20)[19].contains("Created a"));
        app.status.at = long_ago;
        assert!(!render(&mut app, 100, 20)[19].contains("Created a"));

        app.error("Couldn't create worktree");
        app.status.at = long_ago;
        assert!(render(&mut app, 100, 20)[19].contains("✗ Couldn't create worktree"));
    }

    #[test]
    fn cleared_exited_pane_says_so_in_the_middle() {
        use crate::pane::ExitInfo;
        let mut app = app_with_session(b"");
        app.sessions.get_mut(Path::new(WT)).unwrap().state = State::Exited(ExitInfo {
            code: 0,
            signal: None,
            success: true,
        });
        let rows = render(&mut app, 100, 20);
        let inner = pane_inner(rect(100, 20)).unwrap();
        let mid = usize::from(inner.y + (inner.height - 3) / 2);
        assert!(rows[mid].contains("■ Claude exited"), "{rows:#?}");
        assert!(rows[mid + 2].contains("⏎ restart · x close"), "{rows:#?}");
        let last = &rows[usize::from(inner.bottom() - 1)];
        assert!(!last.contains("restart"), "no banner as well: {last}");
    }

    #[test]
    fn sidebar_scrolls_back_when_the_window_grows() {
        let mut app = app_with_session(b"");
        app.list.select(Some(2));
        let rows = render(&mut app, 100, 4);
        assert!(!rows[1].contains("repo ("), "scrolled: {rows:#?}");
        let rows = render(&mut app, 100, 20);
        assert!(rows[1].contains("repo (2)"), "{rows:#?}");
    }

    #[test]
    fn prompt_cursor_stays_visible_anywhere_in_wrapped_text() {
        let mut app = app_with_session(b"");
        let words: Vec<String> = (0..80).map(|i| format!("w{i:02}xxxxxxxx")).collect();
        let text = words.join(" ");
        // Every position, including the spaces rows break at.
        for at in [0, 11, 12, 600, 603, text.len() / 2, text.len()] {
            let mut input = TextInput::new(text.clone());
            input.home();
            for _ in 0..at {
                input.right();
            }
            app.mode = Mode::NewWorktree {
                repo: 0,
                input,
                error: None,
            };
            let mut t = Terminal::new(TestBackend::new(80, 24)).unwrap();
            for _ in 0..2 {
                t.draw(|f| draw(f, &mut app)).unwrap();
            }
            let buf = t.backend().buffer();
            let cursor = buf.content().iter().position(|c| {
                c.modifier.contains(Modifier::REVERSED) && c.fg == ACCENT
                    || c.symbol() == "█" && c.fg == ACCENT
            });
            let Some(i) = cursor else {
                panic!("no cursor at {at}");
            };
            let expected = text[at..]
                .chars()
                .next()
                .map_or("█".to_string(), String::from);
            assert_eq!(buf.content()[i].symbol(), expected, "at {at}");
        }
    }

    #[test]
    fn tab_matches_are_laid_out_whole() {
        let names: Vec<String> = ["AWD", "Address Book Plug-Ins", "Colors", "CoreServices"]
            .iter()
            .map(|n| n.to_string())
            .collect();
        let text =
            |lines: Vec<Line>| -> Vec<String> { lines.iter().map(ToString::to_string).collect() };
        assert_eq!(
            text(matches_note(&names, 30, 3)),
            ["AWD  Address Book Plug-Ins", "Colors  CoreServices"],
            "no leading gap"
        );
        // Short of room: the last row says how many aren't shown, after
        // as many as fit before that.
        assert_eq!(text(matches_note(&names, 20, 2)), ["AWD", "… 3 more"]);
        assert_eq!(text(matches_note(&names, 30, 1)), ["AWD  … 3 more"]);
        assert_eq!(
            text(matches_note(&names, 40, 1)),
            ["AWD  Address Book Plug-Ins  … 2 more"]
        );
        assert_eq!(text(matches_note(&names, 8, 1)), ["… 4 more"]);
        assert_eq!(text(matches_note(&names, 30, 0)), Vec::<String>::new());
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
    fn a_popup_keeps_its_left_border_over_wide_characters() {
        // CJK titles under the help popup, one shifted by a column, so on
        // one row or the other a character's second half is the column of
        // the popup's left border.
        let mut app = app_with_session(b"");
        let title = "中文".repeat(30);
        app.prs.insert(
            PathBuf::from("/nonexistent/repo"),
            listed(
                (0..20)
                    .map(|i| {
                        let t = if i % 2 == 0 {
                            title.clone()
                        } else {
                            format!("x{title}")
                        };
                        pull(i, &t, "b", false, Forge::GitHub)
                    })
                    .collect(),
            ),
        );
        app.rebuild_rows();
        app.panel = Panel::Prs;
        app.mode = Mode::Help;
        for w in [100, 101, 120] {
            let mut t = Terminal::new(TestBackend::new(w, 30)).unwrap();
            t.draw(|f| draw(f, &mut app)).unwrap();
            let buf = t.backend().buffer();
            // As a terminal shows a full draw: cells under a wide one
            // left out.
            let shown = terminal_after(&Buffer::empty(buf.area), buf);
            let top = (0..buf.area.height)
                .find(|&y| shown[usize::from(y)].contains("╭ Help"))
                .unwrap();
            let left = (0..w).find(|&x| buf[(x, top)].symbol() == "╭").unwrap();
            let bottom = (top..buf.area.height)
                .find(|&y| buf[(left, y)].symbol() == "╰")
                .unwrap();
            for y in top + 1..bottom {
                let row = &shown[usize::from(y)];
                let mut at = 0;
                let border = row.chars().find(|&c| {
                    let here = at;
                    at += c.to_string().width();
                    here >= usize::from(left)
                });
                assert_eq!(border, Some('│'), "{w} wide, row {y}: {row}");
            }
        }
    }

    #[test]
    fn help_scrolls_on_a_short_screen() {
        let mut app = app_with_session(b"");
        app.mode = Mode::Help;
        let all = render(&mut app, 100, 80).join("\n");
        assert!(all.contains("any key closes"), "fits: {all}");
        assert_eq!(app.help_view.1, 0);

        let screen = render(&mut app, 100, 20);
        let top = screen.join("\n");
        let (rows, max) = app.help_view;
        assert_eq!(
            rows, 15,
            "the status bar, borders and a margin row above and below"
        );
        // Off the panels' bottom border, which stays whole.
        assert!(screen[17].contains("other keys close"), "{top}");
        assert!(screen[18].starts_with("╰─────╯┗━━"), "{top}");
        assert!(max > 0);
        assert!(top.contains("↑↓ j k scroll · other keys close"), "{top}");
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
        assert_eq!(badge(&app, &app.sessions[Path::new(WT)]).content, "!");
        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        s.state = State::Exited(ExitInfo {
            code: 1,
            signal: None,
            success: false,
        });
        assert_eq!(badge(&app, &app.sessions[Path::new(WT)]).content, "✗");
    }

    #[test]
    fn pane_header_shows_turn_state_and_scroll() {
        use crate::pane::Outcome;
        let mut app = app_with_session(b"");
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
        assert!(rows.iter().any(|r| r.contains(" ✗ a-rather")), "{rows:#?}");

        let s = app.sessions.get_mut(Path::new(WT)).unwrap();
        for i in 0..50 {
            s.lock().process(format!("line {i}\r\n").as_bytes());
        }
        s.scroll(4);
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains(" ↑ 4 lines back "), "{}", rows[0]);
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
    fn pane_border_has_no_key_hints() {
        let mut app = app_with_session(b"");
        let areas = layout(rect(100, 20), Panel::Worktrees);
        for focus in [Focus::Sidebar, Focus::Pane] {
            app.set_focus(focus);
            for state in [State::Running, State::Stopping] {
                app.sessions.get_mut(Path::new(WT)).unwrap().state = state;
                let rows = render(&mut app, 100, 20);
                let bottom = &rows[usize::from(areas.right.unwrap().bottom() - 1)];
                let pane = bottom.rsplit_once(['╰', '┗']).unwrap().1;
                assert!(pane.chars().all(|c| "─━╯┛".contains(c)), "{bottom}");
                // Only help is offered, in the status bar.
                let status = &rows[usize::from(areas.status.y)];
                assert!(status.trim().ends_with("? help"), "{status}");
                assert!(!status.contains("sidebar"), "{status}");
            }
        }
    }

    #[test]
    fn focused_panel_is_drawn_thick() {
        let mut app = app_with_session(b"");
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains("┏ Worktrees"), "{}", rows[0]);
        assert!(rows[0].contains("╭ a-rather"), "{}", rows[0]);
        app.set_focus(Focus::Pane);
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains("╭ Worktrees"), "{}", rows[0]);
        assert!(rows[0].contains("┏ a-rather"), "{}", rows[0]);
    }

    #[test]
    fn exited_pane_banner_names_its_keys() {
        use crate::pane::ExitInfo;
        let mut app = app_with_session(b"Goodbye!");
        app.sessions.get_mut(Path::new(WT)).unwrap().state = State::Exited(ExitInfo {
            code: 1,
            signal: None,
            success: false,
        });
        let inner = pane_inner(rect(100, 20)).unwrap();
        let last = inner.bottom() - 1;
        for focus in [Focus::Sidebar, Focus::Pane] {
            app.set_focus(focus);
            let rows = render(&mut app, 100, 20);
            let (banner, border) = (&rows[usize::from(last)], &rows[usize::from(last + 1)]);
            // The header says what happened; the banner, what to do.
            assert!(rows[0].contains("✗ exited with code 1"), "{}", rows[0]);
            assert!(banner.contains(" ⏎ restart · x close "), "{banner}");
            assert!(!banner.contains("exited"), "{banner}");
            assert!(!border.contains("restart"), "{border}");
        }
        // Its keys keep the banner's white on red, not the default colour.
        let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer();
        for col in [1, 3] {
            let cell = &buf[(inner.x + col, last)];
            assert_eq!((cell.fg, cell.bg), (Color::White, Color::Red), "{col}");
        }
        assert!(buf[(inner.x + 1, last)].modifier.contains(Modifier::BOLD));
        // Narrow: the header keeps the state's glyph.
        let rows = render(&mut app, 43, 12);
        assert!(rows[0].contains(" ✗ ┓"), "{}", rows[0]);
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
            help_lines(Panel::Worktrees, "⌃\\", window, false, 60)
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(false).contains("or start it in the pane"));
        assert!(text(true).contains("or start it in a Ghostty window"));
        // Within the popup (64 wide, less borders and padding): no wrapping.
        for window in [false, true] {
            let lines = help_lines(Panel::Worktrees, "⌃\\", window, false, usize::MAX);
            assert!(lines.iter().all(|l| l.width() <= 60));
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
        assert!(rows[2].contains("◆ repo +3"), "{}", rows[2]);
        // Prunable isn't the error mark, and says what's wrong.
        assert!(rows[3].contains("⊘ a-rath"), "{}", rows[3]);
        assert!(rows[3].contains(" missing"), "{}", rows[3]);
        // Compact: no +N, but the main worktree's shape still shows it.
        let rows = render(&mut app, 40, 12);
        assert!(rows[2].contains("◆ repo"), "{}", rows[2]);
        app.repos[0].worktrees[0].changed = Some(0);
        let rows = render(&mut app, 40, 12);
        assert!(rows[2].contains("◇ repo"), "{}", rows[2]);
        // A badge hides the filled icon, so compact rows keep the +N then.
        let mut app = app_with_session(b"");
        app.repos[0].worktrees[1].changed = Some(2);
        let rows = render(&mut app, 40, 12);
        let row = rows.iter().find(|r| r.contains('◉')).expect("badge");
        assert!(row.contains("… +2"), "{row:?}");
    }

    #[test]
    fn sidebar_rows_align_and_keep_a_gutter() {
        let mut app = app_with_session(b"");
        for (w, sel) in [(100, 0), (100, 2), (40, 1), (40, 2)] {
            app.list.select(Some(sel));
            let rows = render(&mut app, w, 12);
            let side = |y: usize| {
                let sidebar = layout(rect(w, 12), Panel::Worktrees).sidebar;
                rows[y]
                    .chars()
                    .skip(usize::from(sidebar.x))
                    .take(usize::from(sidebar.width))
                    .collect::<String>()
            };
            // Every row's text starts after the symbol's two columns.
            for y in 1..=3 {
                let row = side(y);
                let text: String = row.chars().skip(3).collect();
                assert!(!text.starts_with(' '), "{w} {sel}: {row:?}");
                // One blank column before the right border.
                let gutter = row.chars().rev().nth(1).unwrap();
                assert_eq!(gutter, ' ', "{w} {sel}: {row:?}");
            }
            assert!(
                side(sel + 1).starts_with("│▌ ") || side(sel + 1).starts_with("┃▌ "),
                "{:?}",
                side(sel + 1)
            );
        }
    }

    #[test]
    fn pane_title_keeps_its_spaces_when_cut() {
        let mut app = app_with_session(b"");
        let rows = render(&mut app, 40, 12);
        assert!(rows[0].contains("╭ a-rather-lo… ─"), "{}", rows[0]);
    }

    #[test]
    fn empty_state_offers_add() {
        let mut app = App::with_repos(vec![]);
        for w in [100, 43] {
            let all = render(&mut app, w, 12).join("\n");
            assert!(all.contains("No"), "{all}");
            assert!(all.contains(" a add one"), "{all}");
            assert_eq!(all.matches(" add ").count(), 1, "offered once: {all}");
            assert!(all.contains("Getting started"), "{all}");
        }
        // The next steps, as a sentence of their own.
        let all = render(&mut app, 100, 12).join("\n");
        assert!(
            all.contains("Add a repository (a), then press n to start a task."),
            "{all}"
        );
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
        // The status bar's help.
        let y = layout(rect(100, 20), Panel::Worktrees).status.y;
        let x = find(y, "? help");
        let k = &buf[(x, y)];
        assert!(k.modifier.contains(Modifier::BOLD), "the key is bold");
        assert!(!k.modifier.contains(Modifier::DIM), "the key isn't dim");
        let a = &buf[(x + 2, y)];
        assert!(!a.modifier.contains(Modifier::DIM), "the action isn't dim");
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
        let full = help_lines(Panel::Worktrees, "⌃\\", false, false, usize::MAX)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(full.contains("Icons and confirmations"), "{full}");
        for icon in ["●", "○", "◆", "◇", "⊘", "✗", "⠹", "!", "◌", "✓", "◉", "■"]
        {
            assert!(full.contains(icon), "{icon} in the legend");
        }
        assert!(
            full.contains("any other key, or one with ⌥ ⌃, cancels"),
            "{full}"
        );
        assert!(full.contains("In the Claude pane"), "{full}");
        assert!(full.lines().any(|l| l.starts_with("⌃\\")), "{full}");
        // How else the pane and the PRs/MRs details scroll.
        assert!(
            full.contains("⇧Home End   scroll it to its top · end"),
            "{full}"
        );
        assert!(
            full.contains("wheel       move in the list · scroll the details"),
            "{full}"
        );
        // What README lists: ⌥L from the pane, ⌥⏎ in a prompt.
        assert!(full.contains("g G l n x d a r ? q"), "{full}");
        let prompt = full.split("In a prompt").nth(1).unwrap();
        assert!(prompt.contains("⇧⏎  ⌥⏎  \\⏎  newline"), "{full}");
    }

    #[test]
    fn help_starts_with_the_shown_panels_keys() {
        let text = |panel| {
            help_lines(panel, "⌃\\", false, false, usize::MAX)
                .iter()
                .map(|l| l.to_string().trim_end().to_string())
                .collect::<Vec<_>>()
        };
        let section = |lines: &[String], title: &str| {
            let at = lines.iter().position(|l| l == title).unwrap();
            lines[at + 1..]
                .iter()
                .take_while(|l| !l.is_empty())
                .cloned()
                .collect::<Vec<_>>()
        };
        let worktrees = text(Panel::Worktrees);
        assert_eq!(worktrees[0], "On Worktrees");
        let own = section(&worktrees, "On Worktrees");
        assert!(own.contains(&"⏎  l  →     focus Claude, or start it in the pane".into()));
        assert!(own.contains(&"?  q  ⌃C    help · quit".into()));
        let other = section(&worktrees, "On PRs/MRs (press 2)");
        assert!(
            other.contains(&"⏎  l  →     open in the browser".into()),
            "{other:?}"
        );
        assert!(
            !other.iter().any(|l| l.starts_with("j k")),
            "shared keys once"
        );

        let prs = text(Panel::Prs);
        assert_eq!(prs[0], "On PRs/MRs");
        let own = section(&prs, "On PRs/MRs");
        assert_eq!(own[3], "⏎  l  →     open in the browser", "{own:?}");
        assert!(own.contains(&"a  r        add a repository · read PRs/MRs again".into()));
        assert!(!own.iter().any(|l| l.contains("Claude")), "{own:?}");
        let other = section(&prs, "On Worktrees (press 1)");
        assert_eq!(
            other[0],
            "⏎  l  →     focus Claude, or start it in the pane"
        );
    }

    #[test]
    fn help_fits_a_narrow_screen_with_its_hint() {
        let mut app = app_with_session(b"");
        app.mode = Mode::Help;
        // At 36 columns the scroll keys are named shorter rather than
        // leave out how to close it.
        for (w, h) in [(50, 40), (40, 24), (100, 16), (36, 20)] {
            let rows = render(&mut app, w, h);
            assert!(
                rows.iter().any(|r| r.contains("other keys close")),
                "{w}x{h}: the bottom border is on screen\n{}",
                rows.join("\n")
            );
        }
    }

    #[test]
    fn a_confirmation_popup_stays_a_block_on_a_wide_screen() {
        let mut app = app_with_session(b"");
        // A path far wider than the popup: it loses its start.
        let long = PathBuf::from(format!("/nonexistent/{}/wt", "deep/".repeat(30)));
        app.repos[0].worktrees[1].path = long.clone();
        app.repos[0].worktrees[1].changed = Some(3);
        app.mode = Mode::ConfirmRemove {
            path: long,
            error: None,
            removing: false,
        };
        let rows = render(&mut app, 160, 30);
        let top = rows
            .iter()
            .find(|r| r.contains("╭ Remove worktree"))
            .unwrap();
        let at = top.find("╭ Remove").unwrap();
        let width = top[at..].chars().take_while(|&c| c != '╮').count() + 1;
        assert_eq!(width, usize::from(POPUP_MAX), "{}", rows.join("\n"));
        // y is named for what it does here, not left among the keys that
        // cancel.
        let all = rows.join("\n");
        assert!(
            all.contains("f discard changes & remove · y says why · other keys cancel"),
            "{all}"
        );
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

    #[test]
    fn cut_prompt_note_sits_right_under_the_text() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        // Cut just after a paragraph's blank lines (two between some).
        let prompt = (1..=30)
            .map(|i| {
                if i % 3 == 0 || i % 7 == 0 {
                    String::new()
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>();
        app.set_prompt(Path::new(WT), &prompt.join("\n"));
        for h in 16..24 {
            let rows = render(&mut app, 100, h);
            let all = rows.join("\n");
            let more = rows
                .iter()
                .position(|r| r.contains("more line"))
                .expect(&all);
            // The same columns of the row above, in the details pane.
            let col = rows[more].chars().position(|c| c == '…').unwrap();
            let above: String = rows[more - 1].chars().skip(col).take(20).collect();
            assert!(!above.trim().is_empty(), "{all}");
        }
    }

    #[test]
    fn long_prompt_is_cut_and_keeps_the_keys_in_view() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        let prompt = (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>();
        app.set_prompt(Path::new(WT), &prompt.join("\n"));
        let rows = render(&mut app, 100, 20);
        let all = rows.join("\n");
        assert!(all.contains("⏎ start Claude in this pane"), "{all}");
        assert!(
            all.contains("o open Claude in a new Ghostty window"),
            "{all}"
        );
        let more = rows
            .iter()
            .position(|r| r.contains("more lines"))
            .expect(&all);
        assert!(
            rows[more].contains("… 25 more lines"),
            "the cut row counts: {all}"
        );
        assert!(rows[more - 1].contains("line "), "{all}");
        assert!(
            rows[more + 1].trim_matches(['┃', '│', ' ']).is_empty(),
            "{all}"
        );

        // Short: as before, the keys right under the prompt.
        app.set_prompt(Path::new(WT), "fix it");
        let rows = render(&mut app, 100, 20);
        let at = rows.iter().position(|r| r.contains("fix it")).unwrap();
        assert!(rows[at + 2].contains("⏎ start Claude"), "{rows:#?}");
    }

    #[test]
    fn pane_title_keeps_plus_and_drops_extras_whole() {
        let extras = ["feature/other-branch".to_string(), "Fixing it".to_string()];
        let title = |room| pane_title("a-rather-long-worktree-name", " +3", &extras, room);
        assert_eq!(
            title(80),
            "a-rather-long-worktree-name +3 · feature/other-branch · Fixing it"
        );
        assert_eq!(
            title(60),
            "a-rather-long-worktree-name +3 · feature/other-branch"
        );
        assert_eq!(title(40), "a-rather-long-worktree-name +3");
        assert_eq!(title(20), "a-rather-long-wo… +3");
        assert_eq!(title(5), "a-ra…");
        // On screen, with a branch that differs from the folder's name.
        let mut app = app_with_session(b"");
        app.repos[0].worktrees[1].branch = Some("feature/other-branch".into());
        app.repos[0].worktrees[1].changed = Some(3);
        for w in [40, 60, 80] {
            let top = &render(&mut app, w, 12)[0];
            assert!(top.contains(" +3 ─"), "{top}");
            assert!(!top.contains("· …") && !top.contains("other-…"), "{top}");
        }
        let top = &render(&mut app, 120, 12)[0];
        assert!(top.contains("name +3 · feature/other-branch ─"), "{top}");
    }

    #[test]
    fn popup_hints_keep_whole_entries_and_cancel_on_a_narrow_screen() {
        let mut app = app_with_session(b"");
        app.repos[0].worktrees[1].changed = Some(3);
        app.mode = Mode::NewWorktree {
            repo: 0,
            input: TextInput::default(),
            error: None,
        };
        let all = render(&mut app, 40, 20).join("\n");
        assert!(
            all.contains("╰ ⏎ create · ⇧⏎ newline · esc cancel ╯"),
            "{all}"
        );
        app.mode = Mode::AddRepo {
            input: TextInput::default(),
            error: None,
            matches: vec![],
        };
        let all = render(&mut app, 40, 20).join("\n");
        assert!(all.contains("╰ ⏎ add · ⇥ complete · esc cancel ─"), "{all}");
        // A confirmation's keys all matter: on a narrow border they are
        // said shorter, y (which doesn't cancel there) included, and never
        // go into the text.
        app.mode = Mode::ConfirmRemove {
            path: PathBuf::from(WT),
            error: None,
            removing: false,
        };
        let rows = render(&mut app, 40, 24);
        let all = rows.join("\n");
        assert!(
            all.contains("╰ f remove · y why · others cancel ─"),
            "{all}"
        );
        assert!(!all.contains("│ f "), "{all}");
        // The path keeps to one line, losing its start.
        assert!(
            all.contains("│ …trees/a-rather-long-worktree-name │"),
            "{all}"
        );
        // Where y doesn't fit either, the cancel key is esc, as "other
        // keys" would take in y. A name too long for a line is broken
        // after a "-", not mid-word.
        let all = render(&mut app, 30, 24).join("\n");
        assert!(all.contains("╰ f remove · y why · esc ─"), "{all}");
        assert!(all.contains("│ a-rather-long-           │"), "{all}");
        assert!(all.contains("│ worktree-name?"), "{all}");
        let all = render(&mut app, 24, 24).join("\n");
        assert!(all.contains("╰ f · y · esc ─"), "{all}");
        assert_eq!(
            fit_hints(&[("a", "bb"), ("c", "dd"), ("e", "ff")], 13).len(),
            2
        );
        assert_eq!(fit_hints(&[("a", "bb"), ("c", "dd")], 6), vec![("a", "bb")]);
    }

    #[test]
    fn help_wraps_descriptions_under_themselves() {
        let lines: Vec<String> = help_lines(Panel::Worktrees, "⌃\\", false, false, 34)
            .iter()
            .map(|l| l.to_string())
            .collect();
        assert!(
            lines.iter().all(|l| Line::from(l.as_str()).width() <= 34),
            "{lines:#?}"
        );
        let at = lines.iter().position(|l| l.starts_with("o ")).unwrap();
        assert_eq!(lines[at], "o           open Claude in a new");
        assert_eq!(lines[at + 1], "            Ghostty window");
        // On screen too: no description runs back to the key column.
        let mut app = app_with_session(b"");
        app.mode = Mode::Help;
        let all = render(&mut app, 40, 24).join("\n");
        assert!(all.contains("│             Ghostty window"), "{all}");
    }

    #[test]
    fn focused_selection_marker_is_solid() {
        let mut app = app_with_session(b"");
        let sidebar = layout(rect(100, 20), Panel::Worktrees).sidebar;
        let selected = app.list.selected().unwrap() as u16;
        for focus in [Focus::Sidebar, Focus::Pane] {
            app.set_focus(focus);
            let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
            t.draw(|f| draw(f, &mut app)).unwrap();
            let buf = t.backend().buffer();
            // The selected row's marker, then its text after a space and
            // the icon.
            let (x, y) = (sidebar.x + 1, sidebar.y + 1 + selected);
            let mark = &buf[(x, y)];
            assert_eq!(mark.symbol(), "▌");
            assert!(!mark.modifier.contains(Modifier::REVERSED), "{focus:?}");
            let text = &buf[(x + 3, y)].modifier;
            assert_eq!(text.contains(Modifier::REVERSED), focus == Focus::Sidebar);
        }
    }

    #[test]
    fn waiting_session_needs_you_in_sidebar_and_header() {
        let mut app = app_with_session(b"");
        app.sessions.get_mut(Path::new(WT)).unwrap().activity = Activity::Waiting;
        assert_eq!(badge(&app, &app.sessions[Path::new(WT)]).content, "!");
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains("! needs you"), "{}", rows[0]);
        let selected = 1 + app.list.selected().unwrap();
        assert!(
            rows[selected].contains("▌ ! a-rather"),
            "{}",
            rows[selected]
        );
    }

    #[test]
    fn header_states_all_have_a_glyph() {
        use crate::pane::ExitInfo;
        let mut app = app_with_session(b"");
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains(" ◉ ready "), "{}", rows[0]);
        assert!(render(&mut app, 43, 12)[0].contains(" ◉ ╮"));
        // One ◉ in one style, in the sidebar and the header.
        let s = &app.sessions[Path::new(WT)];
        assert_eq!(badge(&app, s), Span::styled("◉", READY));
        assert_eq!(session_state(&app, s).2, READY);
        app.sessions.get_mut(Path::new(WT)).unwrap().state = State::Exited(ExitInfo {
            code: 0,
            signal: None,
            success: true,
        });
        let rows = render(&mut app, 100, 20);
        assert!(rows[0].contains(" ■ exited "), "{}", rows[0]);
        assert!(render(&mut app, 43, 12)[0].contains(" ■ ╮"));
    }

    #[test]
    fn the_prs_panel_status_bar_names_the_way_back() {
        let mut app = app_with_session(b"");
        app.panel = Panel::Prs;
        let status = |app: &mut App, w| render(app, w, 20)[19].trim_end().to_string();
        assert!(status(&mut app, 100).ends_with(" 1 Worktrees · ? help"));
        // A message that needs the room takes the way back first, then
        // help, as on the Worktrees panel.
        app.info("x".repeat(80));
        let line = status(&mut app, 100);
        assert!(
            line.ends_with("  ? help") && !line.contains("Worktrees"),
            "{line}"
        );
        app.info("x".repeat(95));
        assert!(status(&mut app, 100).ends_with("xxx"));
        app.info("");
        // With no message the hints' own space is the margin: both fit
        // in 22 columns, 21 leaves help alone.
        assert_eq!(status(&mut app, 22), " 1 Worktrees · ? help");
        assert_eq!(status(&mut app, 21), format!("{}? help", " ".repeat(14)));
        // The hint to go back for a Worktrees key is whole at 30, and
        // says `1` alone: the way back makes way for it at any width.
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(status(&mut app, 30), " n is a Worktrees key: press 1");
        let line = status(&mut app, 100);
        assert!(
            line.starts_with(" n is a Worktrees key: press 1 ")
                && line.ends_with("  ? help")
                && !line.contains("Worktrees ·"),
            "{line}"
        );
        // So does every other message that tells you to press `1`.
        app.info_press_1(
            "Claude started in new · press 1, select it and press ⏎",
            "Claude started in new · select it and press ⏎",
        );
        let line = status(&mut app, 120);
        assert!(
            line.starts_with(" Claude started in new · press 1, select it and press ⏎ ")
                && line.ends_with("  ? help")
                && !line.contains("Worktrees ·"),
            "{line}"
        );
        // One that only mentions it doesn't.
        app.info("Bad credentials: press 1 to retry");
        assert!(status(&mut app, 120).ends_with(" 1 Worktrees · ? help"));
        app.info("");
        app.panel = Panel::Worktrees;
        assert!(status(&mut app, 100).ends_with("  ? help"));
    }

    #[test]
    fn help_hint_only_where_question_mark_opens_help() {
        let mut app = app_with_session(b"");
        let status = usize::from(layout(rect(100, 20), Panel::Worktrees).status.y);
        let help = |app: &mut App| render(app, 100, 20)[status].contains("? help");
        assert!(help(&mut app));
        for (name, mode) in [
            ("help", Mode::Help),
            (
                "add repo",
                Mode::AddRepo {
                    input: TextInput::default(),
                    error: None,
                    matches: vec![],
                },
            ),
            (
                "confirm",
                Mode::ConfirmStop {
                    path: PathBuf::from(WT),
                },
            ),
        ] {
            app.mode = mode;
            assert!(!help(&mut app), "{name}");
        }
    }

    #[test]
    fn wide_characters_are_cut_by_columns() {
        let mut app = app_with_session(b"");
        // 8 characters but 16 columns: the title has room for the first
        // count, not the second.
        app.sessions[Path::new(WT)]
            .lock()
            .process("\x1b]0;✳ 日本語のタイトル\x07".as_bytes());
        app.sessions.insert(
            PathBuf::from("/nonexistent/repo"),
            PaneSession::fake(2, PathBuf::from("/nonexistent/repo")).0,
        );
        app.repos[0].worktrees[0].branch = Some("日本語の長いブランチ名です".into());
        let rows = render(&mut app, 80, 20);
        // The header's title leaves out what doesn't fit, so the state
        // label keeps its place and the ─ before it.
        assert!(rows[0].contains("name ─"), "{}", rows[0]);
        assert!(rows[0].ends_with("─ ◉ ready ╮"), "{}", rows[0]);
        // A wide name is cut with "…", keeping the gutter.
        assert!(rows[2].contains("◉ 日本語の長いブ… ┃"), "{}", rows[2]);
        // With the room, the topic shows whole.
        let rows = render(&mut app, 120, 20);
        assert!(rows[0].contains("name · 日本語のタイトル ─"), "{}", rows[0]);
    }

    /// The rows of `rows` from the one containing `top` to the next
    /// containing `bottom`.
    fn popup_rows<'a>(rows: &'a [String], top: &str, bottom: &str) -> &'a [String] {
        let start = rows.iter().position(|r| r.contains(top)).expect(top);
        let end = start
            + rows[start..]
                .iter()
                .position(|r| r.contains(bottom))
                .expect(bottom);
        &rows[start..=end]
    }

    #[test]
    fn a_confirmation_on_a_short_screen_keeps_its_keys_and_what_y_did() {
        let mut app = app_with_session(b"");
        app.repos[0].worktrees[1].changed = Some(2);
        app.mode = Mode::ConfirmRemove {
            path: PathBuf::from(WT),
            error: None,
            removing: false,
        };
        for (w, h) in [(30, 12), (44, 14), (100, 10)] {
            for error in [
                None,
                Some("Removing it loses work: press f if you mean to."),
            ] {
                if let Mode::ConfirmRemove { error: e, .. } = &mut app.mode {
                    *e = error.map(String::from);
                }
                let rows = render(&mut app, w, h);
                let all = rows.join("\n");
                // The keys on the border, never in the text.
                let popup = popup_rows(&rows, "╭ Remove worktree", "╰ f ");
                assert!(!all.contains("│ f "), "{w}x{h}: {all}");
                // The question, what is lost and what y did all show.
                assert!(all.contains("Remove worktree"), "{w}x{h}: {all}");
                assert!(all.contains("⚠ Its"), "{w}x{h}: {all}");
                assert_eq!(
                    all.contains("✗ Removing it"),
                    error.is_some(),
                    "{w}x{h}: {all}"
                );
                // Above the status bar, which keeps its row.
                let status = &rows[usize::from(h) - 1];
                assert!(
                    !status.contains('│') && !status.contains('╰'),
                    "{w}x{h}: {all}"
                );
                assert!(popup.len() < usize::from(h), "{w}x{h}: {all}");
            }
        }
        // With the rows to spare, the path stays.
        let all = render(&mut app, 100, 24).join("\n");
        assert!(
            all.contains("/nonexistent/repo.worktrees/a-rather-long-worktree-name"),
            "{all}"
        );
    }

    #[test]
    fn a_popup_ends_with_text_not_a_blank_line() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        app.repos[0].worktrees[1].branch = None;
        app.mode = Mode::ConfirmRemove {
            path: PathBuf::from(WT),
            error: None,
            removing: false,
        };
        let rows = render(&mut app, 100, 20);
        let bottom = rows.iter().position(|r| r.contains("╰ y remove")).unwrap();
        assert!(
            rows[bottom - 1].contains("a-rather-long-worktree-name"),
            "{}",
            rows.join("\n")
        );
    }

    #[test]
    fn a_refusal_grows_the_popup_down_without_moving_it() {
        let mut app = app_with_session(b"");
        app.repos[0].worktrees[1].changed = Some(2);
        app.mode = Mode::ConfirmRemove {
            path: PathBuf::from(WT),
            error: None,
            removing: false,
        };
        let top = |app: &mut App| {
            render(app, 100, 20)
                .iter()
                .position(|r| r.contains("╭ Remove worktree"))
                .unwrap()
        };
        let before = top(&mut app);
        if let Mode::ConfirmRemove { error, .. } = &mut app.mode {
            *error = Some("Removing it loses work: press f if you mean to.".into());
        }
        assert_eq!(top(&mut app), before);
        app.too_soon = Some('f');
        assert_eq!(top(&mut app), before);
    }

    #[test]
    fn confirmation_hints_say_their_keys_shorter_but_never_lie() {
        let hints = confirm_hints(&[
            ("f", &["discard changes & remove", "remove"]),
            ("y", &["says why", "why"]),
        ]);
        let text = |h: &Vec<(&str, &str)>| hint_line(h, false).to_string();
        assert_eq!(
            text(&hints[0]),
            "f discard changes & remove · y says why · other keys cancel"
        );
        assert_eq!(
            text(&hints[1]),
            "f discard changes & remove · y says why · others cancel"
        );
        assert_eq!(text(&hints[3]), "f remove · y why · others cancel");
        assert_eq!(
            text(&hints[hints.len() - 3]),
            "f remove · y why · esc cancel"
        );
        // Narrower, esc and then the keys without their words, esc (cancel
        // on its own) first.
        assert_eq!(text(&hints[hints.len() - 2]), "f remove · y why · esc");
        assert_eq!(text(hints.last().unwrap()), "f · y · esc");
        assert_eq!(
            hint_line(&pick_hint(&hints, 26), false).to_string(),
            "f remove · y why · esc"
        );
        // Too narrow for y even so, it is left out with esc, which says no
        // more than is true.
        assert_eq!(
            hint_line(&pick_hint(&hints, 12), false).to_string(),
            "f · esc"
        );
        let stop = confirm_hints(&[("y", &["stop"])]);
        assert_eq!(
            hint_line(&pick_hint(&stop, 18), false).to_string(),
            "y stop · esc"
        );
    }

    #[test]
    fn the_quit_popup_names_a_draft_it_would_lose() {
        let mut app = App::with_repos(vec![]);
        app.mode = Mode::ConfirmQuit;
        let all = render(&mut app, 80, 12).join("\n");
        assert!(all.contains("Nothing is running any more."), "{all}");
        assert!(all.contains("Quit?"), "{all}");
    }

    #[test]
    fn an_add_repository_error_always_shows() {
        let mut app = App::with_repos(vec![]);
        app.mode = Mode::AddRepo {
            input: TextInput::new("/a-long-folder-name".repeat(6)),
            error: Some("No such folder".into()),
            matches: vec![],
        };
        for (w, h) in [(44, 12), (100, 12), (44, 9)] {
            let all = render(&mut app, w, h).join("\n");
            assert!(all.contains("✗ No such folder"), "{w}x{h}: {all}");
        }
    }

    #[test]
    fn narrow_help_puts_each_key_over_its_description_and_says_how_to_close() {
        let lines: Vec<String> = help_lines(Panel::Worktrees, "⌃\\", false, false, 20)
            .iter()
            .map(|l| l.to_string())
            .collect();
        let at = lines.iter().position(|l| l == "1  2").expect("own line");
        assert_eq!(lines[at + 1], "  show Worktrees ·", "{lines:#?}");
        // The number keeps its unit.
        assert!(
            lines.iter().any(|l| l.ends_with("0.4\u{a0}s")),
            "{lines:#?}"
        );
        let mut app = app_with_session(b"");
        app.mode = Mode::Help;
        let all = render(&mut app, 24, 8).join("\n");
        assert!(all.contains("╰ esc close ─"), "{all}");
    }

    #[test]
    fn a_cut_note_covers_a_heading_it_would_leave_alone() {
        let mut app = app_with_session(b"");
        let mut pr = pull(1, "Do it", "x", false, Forge::GitHub);
        pr.description = "one\ntwo\nthree".into();
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        // Tall enough for the fields and the heading, not its text.
        let h = (8..30)
            .find(|&h| {
                let lines = pr_details_at(&mut app, 100, h);
                let note = lines.iter().position(|l| l.starts_with("… "));
                note.is_some_and(|n| lines[..n].iter().any(|l| l.starts_with("url")))
                    && !lines.iter().any(|l| l == "one")
            })
            .expect("a height that cuts at the description");
        let lines = pr_details_at(&mut app, 100, h);
        let note = lines.iter().position(|l| l.starts_with("… ")).unwrap();
        assert_ne!(lines[note - 1], "Description", "{lines:?}");
        assert!(!lines.contains(&"Description".to_string()), "{lines:?}");
        // Its key in bold, as hints have it.
        let mut t = Terminal::new(TestBackend::new(100, h)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer();
        let y = 1 + note as u16;
        let row: String = (0..100).map(|x| buf[(x, y)].symbol()).collect();
        let x = row
            .find("PgDn")
            .map(|b| row[..b].chars().count() as u16)
            .expect(&row);
        assert!(buf[(x, y)].modifier.contains(Modifier::BOLD), "{row}");
        assert!(!buf[(x, y)].modifier.contains(Modifier::DIM), "{row}");
    }

    #[test]
    fn a_cut_branch_keeps_its_target() {
        assert_eq!(
            ellipsize_source("contributor:main → main", 16),
            "contribu… → main"
        );
        assert_eq!(ellipsize_source("a → main", 16), "a → main");
        // Too narrow for both: cut as any value.
        assert_eq!(ellipsize_source("contributor:main → main", 8), "contrib…");
    }

    #[test]
    fn a_word_breaks_without_panicking_on_wide_characters() {
        // A character wider than the room is a piece of its own.
        assert_eq!(break_word("日本", 1), ["日", "本"]);
        assert_eq!(break_word("a🐛", 1), ["a", "🐛"]);
        assert_eq!(break_word("🐛", 1), ["🐛"]);
        assert_eq!(break_word("fix-🐛", 1), ["f", "i", "x", "-", "🐛"]);
        assert_eq!(break_word("機能", 3), ["機", "能"]);
        assert_eq!(break_word("fix-🐛", 4), ["fix-", "🐛"]);
        // Every piece but a lone wide character fits, at any room.
        for word in ["fix-🐛", "機能", "a🐛b", "日本語の名前", "x⚠️y"] {
            for room in 1..8 {
                let pieces = break_word(word, room);
                assert_eq!(pieces.concat(), word, "{word} {room}");
                for p in &pieces {
                    assert!(
                        p.width() <= room || p.graphemes(true).count() == 1,
                        "{word} {room}: {pieces:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_broken_url_leaves_no_letter_alone_on_its_last_line() {
        // Greedy, the last `=` would leave "2" alone.
        let url = "and/going/forever?query=1&b=2";
        assert_eq!(break_word(url, 28), ["and/going/forever?", "query=1&b=2"]);
        // Where no earlier break leaves enough, greedy it stays.
        assert_eq!(break_word("a)))))))))))", 10), ["a)))))))))", "))"]);
        // A piece moved back never fits beside the one before it, where a
        // space would show in the word.
        for room in 4..40 {
            let pieces = break_word("https://example.com/a/very/long/path?with=query&b=2", room);
            for pair in pieces.windows(2) {
                assert!(
                    pair[0].width() + 1 + pair[1].width() > room,
                    "{room}: {pieces:?}"
                );
            }
            let last = pieces.last().unwrap().width();
            assert!(
                pieces.len() == 1 || last >= room.div_ceil(4).min(3),
                "{room}: {pieces:?}"
            );
        }
    }

    #[test]
    fn trailing_spaces_never_start_a_row() {
        let line = Line::from(format!("{}  ", "a".repeat(32)));
        assert_eq!(wrap_line(&line, 32).len(), 1);
        let line = Line::from("ab  cd  ");
        let rows: Vec<String> = wrap_line(&line, 2)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(rows, ["ab", "cd"]);
        // Leading spaces still indent.
        assert_eq!(wrap_line(&Line::from("  x"), 5)[0].to_string(), "  x");
        // As with a hanging indent.
        assert_eq!(wrap_words("abcd  ", 4), ["abcd"]);
        let rows = hanging(vec![Span::raw("- ")], "abcdefgh  ", Style::new(), 10);
        assert_eq!(rows.len(), 1, "{rows:?}");
    }

    #[test]
    fn marked_popup_lines_wrap_under_their_text() {
        let line = Line::from("⚠ Its uncommitted changes (2 files) will be lost for good.");
        let rows: Vec<String> = wrap_popup_line(&line, 30)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            rows,
            [
                "⚠ Its uncommitted changes (2",
                "  files) will be lost for",
                "  good."
            ]
        );
        // Unmarked lines, and marked ones too narrow for an indent, wrap
        // to the start.
        let rows = wrap_popup_line(&Line::from("Its folder is already gone."), 12);
        assert_eq!(rows[1].to_string(), "is already");
        let rows = wrap_popup_line(&line, 9);
        assert!(rows[1].to_string().starts_with('u'), "{rows:?}");
    }

    #[test]
    fn long_words_wrap_where_they_read_best() {
        let line = Line::from(vec![
            "Remove ".into(),
            "a-rather-long-name".bold(),
            "?".into(),
        ]);
        let rows: Vec<String> = wrap_line(&line, 12).iter().map(|l| l.to_string()).collect();
        assert_eq!(rows, ["Remove", "a-rather-", "long-name?"]);
        // Styles stay with their text, across a break.
        let wrapped = wrap_line(&line, 12);
        assert_eq!(wrapped[1].spans[0].style, Style::new().bold());
        assert_eq!(wrapped[2].spans.last().unwrap().content, "?");
        // Leading spaces stay.
        assert_eq!(
            wrap_line(&Line::from("  value"), 20)[0].to_string(),
            "  value"
        );
    }

    #[test]
    fn a_pane_too_small_splits_no_word() {
        assert_eq!(too_small(rect(30, 3)).len(), 1);
        let rows: Vec<String> = too_small(rect(12, 5))
            .iter()
            .map(|l| l.to_string())
            .collect();
        assert_eq!(rows, ["Too small -", "enlarge the", "window"]);
        let rows: Vec<String> = too_small(rect(6, 5))
            .iter()
            .map(|l| l.to_string())
            .collect();
        assert_eq!(rows, ["Too", "small"]);
        assert!(too_small(rect(4, 5)).is_empty());
    }

    #[test]
    fn a_compact_sidebar_keeps_a_count_that_fits() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        let rows = render(&mut app, 60, 12);
        assert!(rows[1].contains("repo (2)"), "{rows:?}");
    }

    #[test]
    fn a_header_keeps_its_name_while_read_again() {
        let mut app = app_with_session(b"");
        app.repos[0].root = PathBuf::from("/nonexistent/scratch-notes-repo");
        app.prs.insert(
            app.repos[0].root.clone(),
            listed(vec![pull(1, "A", "a", false, Forge::GitHub)]),
        );
        app.rebuild_rows();
        app.panel = Panel::Prs;
        let header = |app: &mut App| {
            render(app, 55, 12)[1]
                .split('┃')
                .nth(1)
                .unwrap()
                .to_string()
        };
        let before = header(&mut app);
        app.mark_pr_read_pending(Path::new("/nonexistent/scratch-notes-repo"));
        let during = header(&mut app);
        let name = |row: &str| row.split('…').next().unwrap().to_string();
        assert!(before.contains('…'), "{before}");
        assert_eq!(name(&before), name(&during), "{before} / {during}");
    }

    /// An app with worktrees named with an emoji and with CJK characters.
    fn wide_app() -> App {
        let wt = |path: &str, is_main| Worktree {
            path: PathBuf::from(path),
            branch: Some(path.rsplit('/').next().unwrap().into()),
            head: String::new(),
            is_main,
            locked: false,
            prunable: false,
            changed: Some(2),
            changes: vec![],
            unkept: false,
        };
        App::with_repos(vec![Repo {
            root: PathBuf::from("/nonexistent/日本語"),
            worktrees: vec![
                wt("/nonexistent/日本語", true),
                wt("/nonexistent/日本語.worktrees/fix-🐛", false),
                wt("/nonexistent/日本語.worktrees/機能", false),
            ],
            error: None,
        }])
    }

    #[test]
    fn popups_with_wide_characters_fit_any_narrow_screen() {
        let mut app = wide_app();
        let modes = || {
            let wts = ["fix-🐛", "機能"]
                .map(|n| PathBuf::from(format!("/nonexistent/日本語.worktrees/{n}")));
            let mut modes = vec![];
            for path in wts {
                for error in [
                    None,
                    Some("Removing it loses work: press f if you mean to.".to_string()),
                ] {
                    modes.push(Mode::ConfirmRemove {
                        path: path.clone(),
                        error,
                        removing: false,
                    });
                }
                modes.push(Mode::ConfirmStop { path });
            }
            modes.push(Mode::ConfirmUntrack {
                root: PathBuf::from("/nonexistent/日本語"),
            });
            modes.push(Mode::ConfirmQuit);
            modes.push(Mode::AddRepo {
                input: TextInput::new("/tmp/日本語/🐛"),
                error: None,
                matches: vec!["日本語".into(), "fix-🐛".into(), "機能".into()],
            });
            modes.push(Mode::AddRepo {
                input: TextInput::new("/tmp/日本語"),
                error: Some("日本語 isn't a git repository 🐛".into()),
                matches: vec![],
            });
            modes.push(Mode::NewWorktree {
                repo: 0,
                input: TextInput::new("日本語のテキスト 🐛 fix"),
                error: None,
            });
            modes
        };
        for i in 0..modes().len() {
            for w in 1..=8 {
                for h in 1..=12 {
                    app.mode = modes().swap_remove(i);
                    render(&mut app, w, h);
                }
            }
        }
    }

    #[test]
    fn a_popup_too_tall_keeps_its_question_and_feedback_and_marks_the_cut() {
        let mut app = wide_app();
        let path = PathBuf::from("/nonexistent/日本語.worktrees/fix-🐛");
        app.mode = Mode::ConfirmRemove {
            path: path.clone(),
            error: Some("Removing it loses work: press f if you mean to.".into()),
            removing: false,
        };
        let rows = render(&mut app, 30, 7);
        let all = rows.join("\n");
        assert!(all.contains("fix-🐛?"), "{all}");
        assert!(all.contains("if you mean to."), "{all}");
        // What it leaves out is marked, not clipped.
        assert!(rows.iter().any(|r| r.contains("…")), "{all}");
        // Roomier, all of it shows, the warning under its text.
        let all = render(&mut app, 40, 16).join("\n");
        assert!(all.contains("│ ⚠ Its uncommitted changes (2  "), "{all}");
        assert!(all.contains("│   files) will be lost for good."), "{all}");
        // The question comes first in the quit popup too.
        app.mode = Mode::ConfirmQuit;
        let rows = render(&mut app, 28, 7);
        assert!(rows.iter().any(|r| r.contains("Quit?")), "{rows:?}");
        // The cut rows end with "…", whole words kept.
        let cut = ellipsized(Line::from("will be lost for good."), 10);
        assert_eq!(cut.to_string(), "will be…");
        let cut = ellipsized(Line::from("will"), 10);
        assert_eq!(cut.to_string(), "will…");
    }

    #[test]
    fn tab_choices_show_where_rows_are_free() {
        let mut app = app_with_session(b"");
        let matches: Vec<String> = [
            "api-server",
            "broken-gh",
            "my-app",
            "scratch-notes",
            "repo-a",
            "repo-b",
            "repo-c",
        ]
        .iter()
        .map(|m| m.to_string())
        .collect();
        app.mode = Mode::AddRepo {
            input: TextInput::new(
                "/private/tmp/some/rather/long/path/to/a/folder/of/repositories/",
            ),
            error: None,
            matches,
        };
        for (w, h) in [(80, 14), (60, 14), (40, 12)] {
            let all = render(&mut app, w, h).join("\n");
            assert!(all.contains("api-server"), "{w}x{h}: {all}");
            assert!(all.contains("Path to a git repository:"), "{w}x{h}: {all}");
            assert!(all.contains("█"), "{w}x{h}: {all}");
        }
        // Short of rows, the label's blank line goes first, then rows of
        // choices, never the label's first row or the cursor's.
        let rows = render(&mut app, 40, 7);
        let all = rows.join("\n");
        assert!(all.contains("Path to a git repository:"), "{all}");
        assert!(all.contains("/█"), "{all}");
        assert!(all.contains("more"), "{all}");
    }

    #[test]
    fn details_drop_paragraph_gaps_to_fit_rather_than_cut() {
        let mut app = app_with_session(b"");
        app.sessions.clear();
        app.set_prompt(Path::new(WT), "fix it");
        // Title, gap, five fields, gap, heading, prompt: ten lines.
        let rows = render(&mut app, 100, 11);
        let all = rows.join("\n");
        assert!(all.contains("fix it"), "{all}");
        assert!(!all.contains("more line"), "{all}");
        // Taller, the gaps stay.
        let rows = render(&mut app, 100, 30);
        let prompt = rows.iter().position(|r| r.contains("Prompt")).unwrap();
        assert!(
            rows[prompt - 1].contains("│                   "),
            "{rows:?}"
        );
    }

    #[test]
    fn three_row_details_pages_always_show_a_line() {
        let mut app = app_with_session(b"");
        app.panel = Panel::Prs;
        let mut pr = pull(1, "Long", "x", false, Forge::GitHub);
        pr.author = "someone-with-a-long-login-name".into();
        pr.description = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.prs
            .insert(PathBuf::from("/nonexistent/repo"), listed(vec![pr]));
        app.rebuild_rows();
        app.pr_list.select(Some(1));
        let all: Vec<String> = pr_details_at(&mut app, 64, 200)
            .into_iter()
            .filter(|l| {
                !l.is_empty() && !l.contains("read PRs/MRs") && !l.contains("in the browser")
            })
            .collect();
        for h in [5, 6, 7] {
            while app.pr_details_scroll() > 0 {
                app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
            }
            let mut seen = vec![];
            for _ in 0..60 {
                let page = pr_details_at(&mut app, 64, h);
                let content: Vec<&String> = page
                    .iter()
                    .filter(|l| !l.is_empty() && !l.starts_with('…'))
                    .collect();
                assert!(!content.is_empty(), "{h}: an empty page {page:?}");
                seen.extend(content.into_iter().cloned());
                if !page.iter().any(|l| l.contains("PgDn")) {
                    break;
                }
                app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
            }
            for l in &all {
                assert!(seen.contains(l), "{h}: {l} never shown");
            }
        }
    }

    #[test]
    fn a_status_message_keeps_the_key_it_asks_for() {
        assert_eq!(
            ellipsize_keeping_key("Claude started in some-long-name: press 1", 30),
            "Claude started in som… press 1"
        );
        assert_eq!(
            ellipsize_keeping_key("n is a Worktrees key: press 1", 20),
            "n is a Work… press 1"
        );
        // Too narrow to keep words before it, it is cut as any.
        assert_eq!(
            ellipsize_keeping_key("Removing it loses work: press f if you mean to.", 20),
            "Removing it loses w…"
        );
        assert_eq!(
            ellipsize_keeping_key("short: press a", 20),
            "short: press a"
        );
        // A message that starts with its key keeps it as any cut does,
        // with no space before the "…".
        assert_eq!(
            ellipsize_keeping_key("Press a to add a repository first", 29),
            "Press a to add a repository…"
        );
    }
}
