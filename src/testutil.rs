//! Helpers for tests that need real git repositories on disk, or a fake
//! program to run.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A scratch directory, removed on drop. Its path is canonical (on macOS
/// `/tmp` is a symlink), as git reports worktree paths that way.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "meat-proxy-test-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(std::fs::canonicalize(&dir).unwrap())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Put a `#!/bin/sh` script with `body` at `<dir>/<name>`, copied into
/// place with `cp`: a file this process wrote may still be open in a forked
/// child, and running it would fail with ETXTBSY.
pub fn fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let src = dir.join(format!("{name}.src"));
    std::fs::write(&src, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dest = dir.join(name);
    let status = Command::new("cp").arg(&src).arg(&dest).status().unwrap();
    assert!(status.success());
    dest
}

/// Run git in `dir`, panicking on failure.
pub fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        // Never the user's signing setup: it may need an agent or a key.
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repository at `<dir>/repo` with one commit (a file `f`) and a
/// worktree `<dir>/wts/<name>` on branch `<name>` for each of `worktrees`.
pub fn repo_with_worktrees(dir: &Path, worktrees: &[&str]) -> PathBuf {
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("f"), "x\n").unwrap();
    git(&root, &["add", "f"]);
    git(&root, &["commit", "-qm", "init"]);
    for name in worktrees {
        let path = dir.join("wts").join(name);
        git(
            &root,
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
    }
    root
}
