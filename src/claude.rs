//! Launching Claude Code in a worktree.

use anyhow::{Context, Result, ensure};
use portable_pty::CommandBuilder;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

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
            entries
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        })
        .unwrap_or(false)
}

/// Run Claude in the foreground of the current terminal. The caller must
/// have released the terminal (left raw mode / alternate screen) first.
pub fn run_inline(cwd: &Path, session: &Session) -> Result<ExitStatus> {
    ensure_dir(cwd)?;
    Command::new(claude_bin())
        .args(session.args(cwd))
        .current_dir(cwd)
        .status()
        .with_context(|| format!("failed to start `{}`", claude_bin()))
}

/// The command for a Claude session in the pane. The child sees a plain
/// xterm: variables naming the outer terminal are removed, or Claude might
/// use features the pane's emulator lacks.
#[allow(dead_code)] // TODO(step 4): used by App::start_pane
pub fn pane_command(cwd: &Path, session: &Session) -> Result<CommandBuilder> {
    ensure_dir(cwd)?;
    let mut cmd = CommandBuilder::new(claude_bin());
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

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
