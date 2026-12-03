//! Thin wrappers around the `git` CLI.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    /// Short branch name (`main`), or `None` when detached.
    pub branch: Option<String>,
    pub head: String,
    /// The main worktree (the original clone).
    pub is_main: bool,
    pub locked: bool,
    pub prunable: bool,
    /// Number of changed files, filled in by the caller (`None` if unknown).
    pub changed: Option<usize>,
    /// Their paths, as [`changes`] gives them: what `f` loses.
    pub changes: Vec<String>,
    /// Detached on a commit no branch or tag holds: removing the worktree
    /// loses its commits.
    pub unkept: bool,
}

impl Worktree {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    /// Has uncommitted changes (as of the last refresh).
    pub fn is_dirty(&self) -> bool {
        self.changed.is_some_and(|n| n > 0)
    }

    /// Its folder is there but git couldn't list its changes, so `f`
    /// can't name what it would lose and isn't offered.
    pub fn unreadable(&self) -> bool {
        self.changed.is_none() && !self.prunable
    }

    /// Its changes in words: files, and untracked folders (whose files
    /// git doesn't count one by one).
    pub fn changes_text(&self) -> String {
        let n = self.changed.unwrap_or(0);
        let folders = self.changes.iter().filter(|c| c.ends_with('/')).count();
        let files = n.saturating_sub(folders);
        let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        match (files, folders) {
            (_, 0) => plural(files, "file"),
            (0, _) => plural(folders, "untracked folder"),
            _ => format!(
                "{} and {}",
                plural(files, "file"),
                plural(folders, "untracked folder")
            ),
        }
    }

    /// Removing it loses work: uncommitted changes, or commits only it has.
    pub fn at_risk(&self) -> bool {
        self.is_dirty() || self.unkept
    }

    /// [`Self::remove_verb`] with "it" in its place.
    pub fn remove_it(&self) -> &'static str {
        if self.prunable {
            "clean it up"
        } else {
            "remove it"
        }
    }

    /// Only `f` removes it: it would lose work, or it's locked.
    pub fn needs_force(&self) -> bool {
        self.at_risk() || self.locked
    }

    /// What removing it is called: a missing folder's row is cleaned up.
    pub fn remove_verb(&self) -> &'static str {
        if self.prunable { "clean up" } else { "remove" }
    }

    /// What its remove popup lists as lost, which is all `f` may lose.
    pub fn losing(&self) -> Losing {
        Losing {
            changes: self.changes.clone(),
            head: self.unkept.then(|| self.head.clone()),
        }
    }

    /// What `f` does: what it loses, then the removal (which also gets
    /// past a lock).
    pub fn force_action(&self) -> String {
        let verb = self.remove_verb();
        match (self.is_dirty(), self.unkept) {
            (true, true) => format!("discard changes and commits & {verb}"),
            (true, false) => format!("discard changes & {verb}"),
            (false, true) => format!("lose its commits & {verb}"),
            (false, false) if self.locked => format!("{verb} though locked"),
            (false, false) => format!("force {verb}"),
        }
    }
}

/// A removal git would allow but that would lose the commits only a
/// detached worktree has: it needs force.
/// Holds its HEAD, short.
#[derive(Debug)]
pub struct Unkept(pub String);

impl std::fmt::Display for Unkept {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("its commits are on no branch")
    }
}

impl std::error::Error for Unkept {}

/// The HEAD (short) of the worktree at `path` if it's detached at a
/// commit no branch or tag holds, as of now.
fn head_unkept(path: &Path) -> Option<String> {
    if git(path, &["symbolic-ref", "-q", "HEAD"]).is_ok() {
        return None;
    }
    let sha = git(path, &["rev-parse", "HEAD"]).ok()?;
    let sha = sha.trim();
    (!held_by_a_ref(path, sha)).then(|| sha.chars().take(8).collect())
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        let err = one_line(&String::from_utf8_lossy(&out.stderr));
        if err.is_empty() {
            match out.status.code() {
                Some(code) => bail!("git exited with code {code} and said nothing more"),
                None => bail!("git was stopped by a signal"),
            }
        }
        bail!("{err}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A tool's stderr as one line for the status bar or a popup: escape
/// sequences and progress ("Preparing worktree …", "HEAD is now at …")
/// removed, a leading `fatal: ` dropped, runs of blanks made one space,
/// and the remaining lines joined as sentences: by a space after one that
/// ends in punctuation, else by `. `. Empty when the tool said nothing
/// more. It lives here for every caller (`git`, the forge reader, the
/// browser opener), so the cleaning rule has one home.
pub fn one_line(stderr: &str) -> String {
    let mut out = String::new();
    for line in plain(stderr).lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty()
            || line.starts_with("Preparing worktree")
            || line.starts_with("HEAD is now at")
        {
            continue;
        }
        let line = line.strip_prefix("fatal: ").unwrap_or(&line);
        if !out.is_empty() {
            if !out.ends_with(['.', ':', ';', ',', '!', '?']) {
                out.push('.');
            }
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

/// `text` without terminal escape sequences (a hook's colours, a title
/// string, a DCS string up to its end) or other control characters; tabs
/// become spaces and a line redrawn after a carriage return (a progress
/// line) keeps only its last drawing. Bidi controls go too, as a terminal
/// that honours them would reorder the rest of the row. So does what
/// ratatui and terminals measure differently, which would shift the rest
/// of the row or leave cells of an earlier screen in it: the variation
/// selectors U+FE0E and U+FE0F (`👍︎` becomes `👍`, `♻️` `♻`), and an emoji
/// sequence joined with U+200D that ratatui counts wider than its first
/// emoji, which is all some terminals draw of it (`🏳️‍🌈` becomes `🏳`,
/// while `👨‍💻` stays).
pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // After a carriage return, the next text drawn redraws the line: only
    // its last drawing counts.
    let mut redraw = false;
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // A string (OSC, DCS, SOS, PM, APC): up to BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // Intermediates up to a final byte (`ESC ( B`).
                Some(' '..='/') => {
                    for c in chars.by_ref() {
                        if ('0'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // Any other: that one character (`ESC 7`).
                _ => {}
            },
            '\n' => {
                redraw = false;
                out.push('\n');
            }
            '\r' => redraw = true,
            c if c.is_control() && c != '\t' => {}
            '\u{FE0E}'
            | '\u{FE0F}'
            | '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}' => {}
            c => {
                if std::mem::take(&mut redraw) {
                    out.truncate(out.rfind('\n').map_or(0, |i| i + 1));
                }
                out.push(if c == '\t' { ' ' } else { c });
            }
        }
    }
    if !out.contains('\u{200D}') {
        return out;
    }
    out.graphemes(true)
        .map(|g| match g.split_once('\u{200D}') {
            Some((first, _)) if !first.is_empty() && g.width() != first.width() => first,
            _ => g,
        })
        .collect()
}

/// Resolve any path inside a repository (or one of its worktrees) to the
/// root of the main worktree, so all worktrees group under one repository.
pub fn repo_root(path: &Path) -> Result<PathBuf> {
    let common = git(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = PathBuf::from(common.trim());
    if common.file_name().is_some_and(|n| n == ".git") {
        Ok(common.parent().unwrap_or(&common).to_path_buf())
    } else {
        bail!("{} is a bare repository (not supported)", common.display())
    }
}

pub fn list_worktrees(repo: &Path) -> Result<Vec<Worktree>> {
    let out = git(repo, &["worktree", "list", "--porcelain"])?;
    let mut result = Vec::new();
    for block in out.split("\n\n") {
        let mut wt: Option<Worktree> = None;
        let mut bare = false;
        let mut head = "";
        for line in block.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "worktree" => {
                    wt = Some(Worktree {
                        path: PathBuf::from(value),
                        branch: None,
                        head: String::new(),
                        is_main: result.is_empty(),
                        locked: false,
                        prunable: false,
                        changed: None,
                        changes: vec![],
                        unkept: false,
                    })
                }
                "HEAD" => {
                    if let Some(w) = wt.as_mut() {
                        w.head = value.chars().take(8).collect();
                    }
                    head = value;
                }
                "branch" => {
                    if let Some(w) = wt.as_mut() {
                        w.branch = Some(value.trim_start_matches("refs/heads/").to_string());
                    }
                }
                "locked" => wt.iter_mut().for_each(|w| w.locked = true),
                "prunable" => wt.iter_mut().for_each(|w| w.prunable = true),
                "bare" => bare = true,
                _ => {}
            }
        }
        if let Some(mut w) = wt
            && !bare
        {
            // Git doesn't say a locked worktree is prunable (a lock is
            // how a folder on an unmounted drive is kept), but its folder
            // is missing all the same.
            if !w.path.exists() {
                w.prunable = true;
            }
            // Needs only the repository, not the folder: a missing one's
            // commits are lost on clean-up just the same.
            if w.branch.is_none() && !head.is_empty() {
                w.unkept = !held_by_a_ref(repo, head);
            }
            result.push(w);
        }
    }
    Ok(result)
}

/// Whether a branch, tag or remote branch holds `commit`. Unknown counts
/// as held: it only decides whether to warn.
fn held_by_a_ref(repo: &Path, commit: &str) -> bool {
    git(
        repo,
        &[
            "for-each-ref",
            "--contains",
            commit,
            "--count=1",
            "--format=x",
        ],
    )
    .map_or(true, |out| !out.trim().is_empty())
}

/// The URL of `origin`, or `None` when there is no `origin` or git could
/// not read it. A git read like `repo_root`, so it is here and is tested
/// against a real repository.
pub fn remote_url(repo: &Path) -> Option<String> {
    let url = git(repo, &["remote", "get-url", "origin"]).ok()?;
    let url = url.trim();
    (!url.is_empty()).then(|| url.to_string())
}

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
}

/// Create a new branch `branch` off the main worktree's HEAD, checked out at `path`.
pub fn add_worktree(repo: &Path, branch: &str, path: &Path) -> Result<()> {
    let path = path.to_string_lossy();
    git(repo, &["worktree", "add", "-b", branch, &path, "HEAD"])?;
    Ok(())
}

pub fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["branch", "-D", branch])?;
    Ok(())
}

/// What a forced removal was agreed to lose: exactly what its popup
/// listed, so nothing that turned up since goes with it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Losing {
    /// The paths of its changes, as [`changes`] gives them.
    pub changes: Vec<String>,
    /// Its HEAD (short), when that's on no branch.
    pub head: Option<String>,
}

/// A forced removal refused for uncommitted changes it wasn't agreed to
/// lose (made after its popup opened, say).
#[derive(Debug)]
pub struct NewChanges;

impl std::fmt::Display for NewChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("it has new uncommitted changes")
    }
}

impl std::error::Error for NewChanges {}

/// Git had already forgotten the worktree (removed outside meanwhile).
#[derive(Debug)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("git no longer lists it")
    }
}

impl std::error::Error for Gone {}

/// Git forgot the worktree but failed to delete (all of) its folder.
#[derive(Debug)]
pub struct HalfDone(pub String);

impl std::fmt::Display for HalfDone {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HalfDone {}

/// Refuses to lose commits only the worktree has ([`Unkept`]), or with
/// `force` changes ([`NewChanges`]), beyond those `force` agreed to.
pub fn remove_worktree(repo: &Path, path: &Path, force: Option<Losing>) -> Result<()> {
    // Forced or not, it loses only what was agreed to, as of now: its
    // Claude may have committed or changed files since the last read.
    let forced = force.is_some();
    let losing = force.unwrap_or_default();
    let listed_now =
        || -> Result<bool> { Ok(list_worktrees(repo)?.iter().any(|w| w.path == path)) };
    if !listed_now()? {
        return Err(Gone.into());
    }
    {
        let unkept = if path.exists() {
            head_unkept(path)
        } else {
            // No folder to ask: git's own list knows its HEAD.
            list_worktrees(repo)?
                .into_iter()
                .find(|w| w.path == path && w.unkept)
                .map(|w| w.head)
        };
        if let Some(head) = unkept
            && losing.head.as_ref() != Some(&head)
        {
            return Err(Unkept(head).into());
        }
    }
    // Without force git refuses changes itself.
    // A file staged or deleted since is no new loss; one at a new path
    // is, unless it's in an untracked folder that was listed (whose
    // files go with it, as the popup said).
    let listed = |c: &String| {
        losing
            .changes
            .iter()
            .any(|l| l == c || (l.ends_with('/') && c.starts_with(l.as_str())))
    };
    if forced && path.exists() && changes(path)?.iter().any(|c| !listed(c)) {
        return Err(NewChanges.into());
    }
    let shown = path.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if forced {
        // Twice: once for changes, again for a lock.
        args.extend(["--force", "--force"]);
    }
    args.push(&shown);
    match git(repo, &args) {
        Ok(_) => Ok(()),
        // It got as far as forgetting it, then failed on its folder.
        Err(e) if !listed_now().unwrap_or(true) => Err(HalfDone(format!("{e:#}")).into()),
        Err(e) => Err(e),
    }
}

/// The paths of a worktree's changed/untracked files, as `git status`
/// lists them (an untracked folder as one path ending in `/`). Without
/// optional locks, so it never takes `index.lock` (to write back
/// refreshed stat info) under a Claude session running `git add` or
/// `git commit` there.
pub fn changes(path: &Path) -> Result<Vec<String>> {
    // NUL-separated, so paths come as they are, unquoted.
    let out = git(
        path,
        &["--no-optional-locks", "status", "--porcelain", "-z"],
    )?;
    let mut entries = out.split('\0').filter(|e| !e.is_empty());
    let mut paths = vec![];
    while let Some(entry) = entries.next() {
        // "XY path"; a rename or copy is followed by its old path.
        let (xy, path) = (entry.get(..2).unwrap_or(""), entry.get(3..).unwrap_or(""));
        if xy.contains(['R', 'C']) {
            entries.next();
        }
        paths.push(path.to_string());
    }
    Ok(paths)
}

/// The prompt a worktree was created with is stored as the git branch
/// description, so it lives with the repo and survives restarts.
pub fn branch_description(repo: &Path, branch: &str) -> Option<String> {
    git(repo, &["config", &format!("branch.{branch}.description")])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn set_branch_description(repo: &Path, branch: &str, desc: &str) -> Result<()> {
    git(
        repo,
        &["config", &format!("branch.{branch}.description"), desc],
    )?;
    Ok(())
}

pub fn last_commit(path: &Path) -> Option<String> {
    git(path, &["log", "-1", "--format=%s (%cr)"])
        .ok()
        .map(|s| s.trim().replace(" (0 seconds ago)", " (just now)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_what_a_terminal_would_show() {
        assert_eq!(
            plain("\x1b[31mred\x1b[0m\tok\n50%\r100%\r\nwarning: x\r\n"),
            "red ok\n100%\nwarning: x\n"
        );
        assert_eq!(plain("\x1b]0;title\x07done"), "done");
        // DCS, APC and the like up to their ST; a two-character escape and
        // one with an intermediate.
        assert_eq!(
            plain("a\x1bP1;2q\x1b\\b\x1b_apc\x1b\\c\x1b^pm\x07d\x1b(Be\x1b7f"),
            "abcdef"
        );
        // A carriage return with nothing drawn after it keeps the line.
        assert_eq!(plain("lockfile\r\r\n"), "lockfile\n");
        assert_eq!(plain("lockfile\r\x1b[0m\n"), "lockfile\n");
        assert_eq!(plain("10%\r\x1b[K100%\n"), "100%\n");
        // Bidi controls and both variation selectors go; joiners stay.
        assert_eq!(
            plain("a\u{202E}RLO\u{202C} \u{2067}x\u{2069}\u{200F} ♻\u{FE0F} ✔\u{FE0E} 👍\u{FE0E}"),
            "aRLO x ♻ ✔ 👍"
        );
        // An emoji joined into one ratatui counts wider than its first
        // emoji keeps that first emoji; one it counts as wide stays whole,
        // and so does a joiner outside an emoji sequence.
        assert_eq!(
            plain(
                "🏳\u{FE0F}\u{200D}🌈 ❤\u{FE0F}\u{200D}🔥 🧔\u{200D}♂\u{FE0F} \
                 🤷\u{200D}♀\u{FE0F} 👁\u{FE0F}\u{200D}🗨\u{FE0F} 🏃\u{200D}➡\u{FE0F}"
            ),
            "🏳 ❤ 🧔 🤷 👁 🏃"
        );
        let kept = "👨\u{200D}👩\u{200D}👧\u{200D}👦 👨\u{200D}💻 🧑🏽\u{200D}🚀 a\u{200D}b 👋🏽 e\u{301} #\u{20E3}";
        assert_eq!(plain(kept), kept);
        assert_eq!(plain("#\u{FE0F}\u{20E3}"), "#\u{20E3}");
    }
    use crate::testutil::{TempDir, repo_with_worktrees};
    use std::time::{Duration, SystemTime};

    #[test]
    fn failing_git_loses_the_fatal_prefix() {
        let tmp = TempDir::new("fatal");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let err = git(&root, &["rev-parse", "--verify", "no-such-ref"]).unwrap_err();
        assert!(!err.to_string().starts_with("fatal: "), "{err}");
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn one_line_drops_progress_and_joins() {
        assert_eq!(
            one_line(
                "Preparing worktree (x)\n\x1b[31mfatal: bad\x1b[0m\n\nsecond\nHEAD is now at abc\n"
            ),
            "bad. second"
        );
        // Blanks squeezed; a line is a sentence, unless it ends in
        // punctuation already.
        assert_eq!(
            one_line("HTTP 401: Bad (x)\nTry with:  gh  auth login\nOr set it.\nDone"),
            "HTTP 401: Bad (x). Try with: gh auth login. Or set it. Done"
        );
        assert_eq!(one_line("HEAD is now at abc\n"), "");
    }

    /// A file whose stat info no longer matches the index makes a plain
    /// `git status` refresh and rewrite the index (taking `index.lock`).
    #[test]
    fn status_does_not_write_the_index() {
        let tmp = TempDir::new("nolocks");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let f = std::fs::File::options()
            .write(true)
            .open(root.join("f"))
            .unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(f);
        let index = root.join(".git/index");
        let before = std::fs::read(&index).unwrap();
        assert!(changes(&root).unwrap().is_empty());
        assert_eq!(std::fs::read(&index).unwrap(), before, "index rewritten");
    }

    #[test]
    fn remote_url_is_the_origin_or_none() {
        let tmp = TempDir::new("remote-url");
        let root = repo_with_worktrees(tmp.path(), &[]);
        assert_eq!(remote_url(&root), None, "no origin yet");
        // Another remote is not `origin`.
        crate::testutil::git(
            &root,
            &["remote", "add", "fork", "https://example.com/f.git"],
        );
        assert_eq!(remote_url(&root), None);
        crate::testutil::git(
            &root,
            &["remote", "add", "origin", "git@github.com:o/r.git"],
        );
        assert_eq!(remote_url(&root).as_deref(), Some("git@github.com:o/r.git"));
        assert_eq!(remote_url(&tmp.path().join("missing")), None);
    }

    #[test]
    fn lists_worktrees() {
        let tmp = TempDir::new("list");
        let root = repo_with_worktrees(tmp.path(), &["a"]);
        let wts = list_worktrees(&root).unwrap();
        assert_eq!(wts.len(), 2);
        assert!(wts[0].is_main);
        assert_eq!(wts[1].path, tmp.path().join("wts/a"));
        assert_eq!(wts[1].branch.as_deref(), Some("a"));
    }
}
