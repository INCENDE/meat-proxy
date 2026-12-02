//! Turn a task prompt into a short kebab-case worktree/branch name.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_LEN: usize = 40;
const MAX_WORDS: usize = 5;

const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "to", "for", "of", "and", "or", "in", "on", "with", "please", "can", "could",
    "would", "should", "you", "i", "we", "me", "my", "our", "it", "its", "this", "that", "these",
    "those", "is", "are", "be", "so", "just", "some", "lets", "let", "need", "want", "into",
    "from", "by", "at", "as", "also", "then", "there", "all", "any", "hey", "hi", "claude", "help",
    "will", "using", "use",
];

/// Generate a name for `prompt`. Asks Claude Code (`claude -p`, haiku) for a
/// concise branch name, falling back to a local heuristic if that fails or
/// is disabled with `MEAT_PROXY_NAMER=slug`.
pub fn generate(prompt: &str, repo: &Path) -> String {
    let use_claude = std::env::var("MEAT_PROXY_NAMER").map_or(true, |v| v != "slug");
    if use_claude && let Some(name) = ask_claude(prompt, repo) {
        return name;
    }
    slugify(prompt)
}

fn ask_claude(prompt: &str, repo: &Path) -> Option<String> {
    let instruction = format!(
        "Generate a short git branch name (2-4 words, lowercase, kebab-case, no prefix) \
         summarising the following coding task. Reply with ONLY the branch name.\n\nTask:\n{prompt}"
    );
    let mut child = Command::new(crate::claude::claude_bin())
        // Unsaved, so it isn't a conversation `--continue` could pick.
        .args([
            "-p",
            "--no-session-persistence",
            "--model",
            "haiku",
            &instruction,
        ])
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    let line = out.lines().map(str::trim).find(|l| !l.is_empty())?;
    let name = sanitize(line);
    (!name.is_empty()).then_some(name)
}

/// Heuristic: drop filler words, keep the first few meaningful ones.
pub fn slugify(prompt: &str) -> String {
    let words: Vec<String> = prompt
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .map(|w| w.replace('\'', "").to_ascii_lowercase())
        .filter(|w| !w.is_empty() && !STOP_WORDS.contains(&w.as_str()))
        .take(MAX_WORDS)
        .collect();
    let name = sanitize(&words.join("-"));
    if name.is_empty() {
        "task".to_string()
    } else {
        name
    }
}

/// Force arbitrary text into a safe kebab-case branch name.
pub fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut out = out.trim_matches('-').to_string();
    if out.len() > MAX_LEN {
        out.truncate(MAX_LEN);
        if let Some(i) = out.rfind('-') {
            out.truncate(i);
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_drops_filler() {
        assert_eq!(
            slugify("Can you please add a dark mode toggle to the settings page?"),
            "add-dark-mode-toggle-settings"
        );
        assert_eq!(slugify("Fix the login bug"), "fix-login-bug");
        assert_eq!(slugify("???"), "task");
        assert_eq!(
            slugify("Let's refactor the user's API"),
            "refactor-users-api"
        );
    }

    #[test]
    fn sanitize_cleans_model_output() {
        assert_eq!(sanitize("`feat/Add-OAuth Login`"), "feat-add-oauth-login");
        assert!(sanitize(&"word-".repeat(30)).len() <= MAX_LEN);
    }
}
