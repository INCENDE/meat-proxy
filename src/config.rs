//! Persisted list of tracked repositories (one absolute path per line).

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::{Path, PathBuf};

fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("meat-proxy");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config").join("meat-proxy")
}

fn repos_file() -> PathBuf {
    config_dir().join("repos")
}

pub fn load_repos() -> Vec<PathBuf> {
    std::fs::read_to_string(repos_file())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(PathBuf::from)
        .collect()
}

pub fn save_repos(repos: &[PathBuf]) -> Result<()> {
    std::fs::create_dir_all(config_dir())?;
    let body: String = repos.iter().map(|p| format!("{}\n", p.display())).collect();
    std::fs::write(repos_file(), body)?;
    Ok(())
}

/// Where new worktrees go: `$MEAT_PROXY_WORKTREE_DIR/<repo>/<name>` if set,
/// otherwise a sibling directory `<repo>.worktrees/<name>` next to the repo.
pub fn worktree_path(repo_root: &Path, name: &str) -> PathBuf {
    let repo_name = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    match std::env::var("MEAT_PROXY_WORKTREE_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join(repo_name).join(name),
        _ => repo_root
            .parent()
            .unwrap_or(repo_root)
            .join(format!("{repo_name}.worktrees"))
            .join(name),
    }
}

/// Display a path with the home directory abbreviated to `~`.
pub fn tilde(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME")
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

/// Expand a leading `~` in user input to the home directory.
pub fn expand_tilde(input: &str) -> PathBuf {
    match input.strip_prefix('~') {
        Some(rest) => {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(format!("{home}{rest}"))
        }
        None => PathBuf::from(input),
    }
}

/// The key that moves focus between the sidebar and the Claude pane
/// (`MEAT_PROXY_FOCUS_KEY`). Only keys Claude Code doesn't use are offered.
#[allow(dead_code)] // TODO(step 4): wired up with the pane
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FocusKey {
    /// Ctrl plus `\`, `]` or `^`.
    Ctrl(char),
    /// F1–F12, without modifiers.
    F(u8),
}

#[allow(dead_code)] // TODO(step 4): wired up with the pane
impl FocusKey {
    /// Ctrl-\ is SIGQUIT in a cooked terminal, so Claude Code refuses to
    /// bind it; our terminal is raw, so it reaches us as a key.
    pub const DEFAULT: Self = FocusKey::Ctrl('\\');

    pub fn matches(&self, key: &KeyEvent) -> bool {
        let mods = key.modifiers;
        match *self {
            FocusKey::Ctrl(c) => {
                // Without the kitty protocol crossterm reports 0x1C–0x1E as
                // Ctrl+'4'..'6'.
                let legacy = match c {
                    '\\' => '4',
                    ']' => '5',
                    _ => '6',
                };
                mods.contains(KeyModifiers::CONTROL)
                    && !mods.contains(KeyModifiers::ALT)
                    && matches!(key.code, KeyCode::Char(k) if k == c || k == legacy)
            }
            FocusKey::F(n) => key.code == KeyCode::F(n) && mods.is_empty(),
        }
    }

    pub fn label(&self) -> &'static str {
        const F: [&str; 12] = [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
        ];
        match *self {
            FocusKey::Ctrl('\\') => "⌃\\",
            FocusKey::Ctrl(']') => "⌃]",
            FocusKey::Ctrl(_) => "⌃^",
            FocusKey::F(n) => F[usize::from(n.clamp(1, 12) - 1)],
        }
    }
}

/// Parse `ctrl-\`, `C-]`, `^^`, `ctrl+6`, `f12`, … (case-insensitive). Keys
/// Claude Code uses are refused, as are Ctrl-letters (Ctrl-I/M/H are
/// Tab/CR/Backspace). Returns the key and an optional warning.
#[allow(dead_code)] // TODO(step 4): wired up with the pane
pub fn parse_focus_key(s: &str) -> Result<(FocusKey, Option<String>), String> {
    let lower = s.trim().to_lowercase();
    let bad = || {
        format!(
            "MEAT_PROXY_FOCUS_KEY={s:?} isn't supported (use ctrl-\\, ctrl-], ctrl-^ or f1–f12); using ⌃\\"
        )
    };
    if let Some(n) = lower.strip_prefix('f')
        && let Ok(n) = n.parse::<u8>()
    {
        return if (1..=12).contains(&n) {
            Ok((FocusKey::F(n), None))
        } else {
            Err(bad())
        };
    }
    let key = ["ctrl-", "ctrl+", "c-", "^"]
        .iter()
        .find_map(|p| lower.strip_prefix(p))
        .ok_or_else(bad)?;
    match key {
        "\\" => Ok((FocusKey::Ctrl('\\'), None)),
        "]" => Ok((
            FocusKey::Ctrl(']'),
            Some("⌃] also hides Claude's ⌃] open-artifact".into()),
        )),
        "^" | "6" => Ok((FocusKey::Ctrl('^'), None)),
        _ => Err(bad()),
    }
}

/// The focus key from the environment, plus a message for the status line
/// if the variable was invalid or the key has a cost.
#[allow(dead_code)] // TODO(step 4): wired up with the pane
pub fn focus_key_from_env() -> (FocusKey, Option<String>) {
    match std::env::var("MEAT_PROXY_FOCUS_KEY") {
        Ok(v) if !v.trim().is_empty() => match parse_focus_key(&v) {
            Ok(r) => r,
            Err(e) => (FocusKey::DEFAULT, Some(e)),
        },
        _ => (FocusKey::DEFAULT, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }
    const C: KeyModifiers = KeyModifiers::CONTROL;
    const N: KeyModifiers = KeyModifiers::NONE;

    #[test]
    fn focus_key_parse() {
        for s in ["ctrl-\\", "C-\\", "^\\", "CTRL+\\"] {
            assert_eq!(parse_focus_key(s).unwrap().0, FocusKey::Ctrl('\\'), "{s}");
        }
        assert_eq!(parse_focus_key("ctrl+]").unwrap().0, FocusKey::Ctrl(']'));
        assert_eq!(parse_focus_key("ctrl-^").unwrap().0, FocusKey::Ctrl('^'));
        assert_eq!(parse_focus_key("ctrl-6").unwrap().0, FocusKey::Ctrl('^'));
        assert_eq!(parse_focus_key("F12").unwrap().0, FocusKey::F(12));
        assert_eq!(parse_focus_key("f1").unwrap().0, FocusKey::F(1));
        for s in ["ctrl-a", "ctrl-_", "f13", "f0", "x", ""] {
            assert!(parse_focus_key(s).is_err(), "{s:?} should be rejected");
        }
    }

    #[test]
    fn focus_key_matches_both_encodings() {
        let d = FocusKey::DEFAULT;
        assert!(d.matches(&k(KeyCode::Char('\\'), C)));
        assert!(d.matches(&k(KeyCode::Char('4'), C)));
        assert!(d.matches(&k(KeyCode::Char('\\'), C | KeyModifiers::SHIFT)));
        assert!(!d.matches(&k(KeyCode::Char('\\'), N)));
        assert!(!d.matches(&k(KeyCode::Char('4'), N)));
        assert!(!d.matches(&k(KeyCode::Char('\\'), C | KeyModifiers::ALT)));
        let f = FocusKey::F(12);
        assert!(f.matches(&k(KeyCode::F(12), N)));
        assert!(!f.matches(&k(KeyCode::F(12), KeyModifiers::SHIFT)));
        assert!(!f.matches(&k(KeyCode::F(11), N)));
        assert_eq!(FocusKey::DEFAULT.label(), "⌃\\");
        assert_eq!(FocusKey::F(12).label(), "F12");
    }

    /// Claude Code 2.1.333's default bindings must all reach Claude.
    #[test]
    fn focus_key_not_a_claude_default() {
        let a = KeyModifiers::ALT;
        let mut claude = vec![];
        for c in "cdtorlysgjbvx_]".chars() {
            claude.push(k(KeyCode::Char(c), C));
        }
        for c in "ptow".chars() {
            claude.push(k(KeyCode::Char(c), a));
        }
        claude.extend([
            k(KeyCode::Enter, C),
            k(KeyCode::BackTab, KeyModifiers::SHIFT),
            k(KeyCode::Esc, N),
            k(KeyCode::Tab, N),
            k(KeyCode::Up, N),
            k(KeyCode::Down, N),
            k(KeyCode::Up, C),
            k(KeyCode::Down, a),
        ]);
        for key in &claude {
            assert!(!FocusKey::DEFAULT.matches(key), "{key:?} is Claude's");
        }
        let (_, warning) = parse_focus_key("ctrl-]").unwrap();
        assert!(warning.unwrap().contains("open-artifact"));
    }
}
