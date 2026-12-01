//! Persisted list of tracked repositories (one absolute path per line).

use anyhow::Result;
use std::path::PathBuf;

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
pub fn worktree_path(repo_root: &std::path::Path, name: &str) -> PathBuf {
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
