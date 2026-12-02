//! Launching Claude Code in a worktree.

use crate::hook;
use crate::pane::SessionId;
use anyhow::{Context, Result, ensure};
use portable_pty::CommandBuilder;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What to start in a worktree.
#[derive(Debug, Clone)]
pub enum Session {
    /// Fresh session seeded with the task prompt.
    New(String),
    /// Resume the most recent conversation, or start a blank one.
    Resume,
}

impl Session {
    pub fn args(&self, cwd: &Path) -> Vec<String> {
        match self {
            Session::New(prompt) => vec![prompt.clone()],
            Session::Resume if has_conversation(cwd) => vec!["--continue".into()],
            Session::Resume => vec![],
        }
    }
}

pub fn claude_bin() -> String {
    std::env::var("MEAT_PROXY_CLAUDE").unwrap_or_else(|_| "claude".into())
}

/// Claude Code stores transcripts under `~/.claude/projects/<cwd with
/// separators replaced by '-'>`. Used only to decide whether `--continue`
/// has anything to resume.
fn has_conversation(cwd: &Path) -> bool {
    let Ok(home) = std::env::var("HOME") else {
        return false;
    };
    let projects = PathBuf::from(home).join(".claude").join("projects");
    let raw = cwd.to_string_lossy();
    let encoded: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    std::fs::read_dir(projects.join(encoded))
        .map(|entries| {
            entries.flatten().any(|e| {
                let path = e.path();
                path.extension().is_some_and(|x| x == "jsonl") && interactive(&path)
            })
        })
        .unwrap_or(false)
}

/// Whether a transcript is of an interactive session. `--continue` skips
/// the others, such as `claude -p` runs (an older meat-proxy saved one in
/// the repo for each worktree it named), so with only those it fails.
/// Its first entry that says where it came from decides.
fn interactive(transcript: &Path) -> bool {
    const KEY: &str = "\"entrypoint\":\"";
    let Ok(file) = std::fs::File::open(transcript) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .find_map(|line| {
            let at = line.find(KEY)? + KEY.len();
            Some(line[at..].starts_with("cli\""))
        })
        .unwrap_or(false)
}

/// Where a pane session's hooks report (see `hook`).
#[derive(Clone, Debug, PartialEq)]
pub struct HookTarget {
    /// This program, which the hooks run as `meat-proxy --hook …`.
    pub exe: PathBuf,
    pub sock: PathBuf,
    pub id: SessionId,
}

/// The command for a Claude session in the pane. The child sees a plain
/// xterm: variables naming the outer terminal are removed, or Claude might
/// use features the pane's emulator lacks. With `hooks`, `--settings` adds
/// the hooks that report its turns.
pub fn pane_command(
    cwd: &Path,
    session: &Session,
    hooks: Option<&HookTarget>,
) -> Result<CommandBuilder> {
    ensure_dir(cwd)?;
    let mut cmd = CommandBuilder::new(claude_bin());
    if let Some(json) = hooks.and_then(|h| hook::settings_json(&h.exe, &h.sock, h.id)) {
        cmd.args(["--settings".to_string(), json]);
    }
    cmd.args(session.args(cwd));
    cmd.cwd(cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("MEAT_PROXY_PANE", "1");
    for k in [
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "TMUX",
        "TMUX_PANE",
        "GHOSTTY_RESOURCES_DIR",
        "GHOSTTY_BIN_DIR",
        "GHOSTTY_SHELL_FEATURES",
        "KITTY_WINDOW_ID",
        "ITERM_SESSION_ID",
        "LC_TERMINAL",
        "LC_TERMINAL_VERSION",
    ] {
        cmd.env_remove(k);
    }
    Ok(cmd)
}

fn ensure_dir(cwd: &Path) -> Result<()> {
    ensure!(cwd.is_dir(), "Folder is missing");
    Ok(())
}

/// Open a new Ghostty window (macOS) running Claude in `cwd`. When Claude
/// exits the window drops into a login shell in the same directory.
pub fn open_ghostty_window(cwd: &Path, session: &Session) -> Result<()> {
    ensure_dir(cwd)?;
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let mut cmd = shell_quote(&claude_bin());
    for arg in session.args(cwd) {
        cmd.push(' ');
        cmd.push_str(&shell_quote(&arg));
    }
    let script = format!("{cmd}; exec {} -l", shell_quote(&shell));
    Command::new("open")
        .args(["-na", "Ghostty", "--args"])
        .arg(format!("--working-directory={}", cwd.display()))
        .arg("-e")
        .arg(&shell)
        .arg("-lc")
        .arg(script)
        .status()
        .context("failed to run `open -na Ghostty` (macOS only)")?;
    Ok(())
}

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn only_interactive_transcripts_count() {
        let tmp = TempDir::new("transcripts");
        let write = |name: &str, text: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let meta = "{\"type\":\"session-owner\"}\n";
        let cli = write(
            "a.jsonl",
            &format!("{meta}{{\"type\":\"user\",\"entrypoint\":\"cli\"}}\n"),
        );
        let sdk = write(
            "b.jsonl",
            &format!("{meta}{{\"type\":\"user\",\"entrypoint\":\"sdk-cli\"}}\n"),
        );
        let none = write("c.jsonl", meta);
        assert!(interactive(&cli));
        assert!(!interactive(&sdk));
        assert!(!interactive(&none));
    }

    #[test]
    fn pane_command_settings_arg() {
        let tmp = TempDir::new("panecmd");
        let target = HookTarget {
            exe: PathBuf::from("/bin/meat-proxy"),
            sock: PathBuf::from("/t/hooks.sock"),
            id: 42,
        };
        let session = Session::New("p".into());
        let cmd = pane_command(tmp.path(), &session, Some(&target)).unwrap();
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv.len(), 4, "{argv:?}");
        assert_eq!(argv[0], claude_bin());
        assert_eq!(argv[1], "--settings");
        assert!(argv[2].starts_with("{\"hooks\":"), "{}", argv[2]);
        assert!(
            argv[2].contains("--hook '/t/hooks.sock' 42 Stop"),
            "{}",
            argv[2]
        );
        assert_eq!(argv[3], "p");

        let cmd = pane_command(tmp.path(), &session, None).unwrap();
        let argv: Vec<_> = cmd.get_argv().iter().collect();
        assert_eq!(argv.len(), 2);
        assert_eq!(argv[1], "p");
    }
}
