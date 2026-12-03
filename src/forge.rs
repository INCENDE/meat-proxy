//! Read a repository's open pull requests (GitHub, with `gh`) or merge
//! requests (GitLab, with `glab`).
//!
//! The reader keeps no state, and the binaries and the deadline are
//! parameters. It runs the CLI in the repository root and lets the CLI
//! resolve the project from that directory's remotes, so no URL is parsed
//! beyond the host.
//!
//! Every outcome is a `RepoPrs`, and a failure is one plain-language line, so
//! the UI shows it under the repo's header without blocking.

use crate::git;
use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// At most this many open PRs/MRs are listed per repository, with no author
/// or reviewer filter; a repository with more shows its first 50 and says
/// there are more. Both CLIs default to 30; 50 is a round number a little
/// above that, chosen arbitrarily, to keep a busy repository's list from
/// being cut short.
pub const LIMIT: usize = 50;

/// What the list command asks for: one more than is shown, so a list that
/// was cut is told apart from one of exactly `LIMIT`.
const ASK: &str = "51";

/// Which service hosts a repository, and so which CLI reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forge {
    GitHub,
    GitLab,
}

impl Forge {
    /// The forge a host name belongs to: one naming `github` or `gitlab`.
    /// Choosing by host name is the simple option; the alternatives were to
    /// ask each CLI whether it is logged in to the host (`gh auth status
    /// --hostname`, `glab auth status --hostname`, which would cover custom
    /// hosts at one or two more calls per repo) or to try `gh` and then
    /// `glab`.
    pub fn of_host(host: &str) -> Option<Forge> {
        let host = host.to_ascii_lowercase();
        if host.contains("github") {
            Some(Forge::GitHub)
        } else if host.contains("gitlab") {
            Some(Forge::GitLab)
        } else {
            None
        }
    }

    /// What precedes a PR/MR's number: `#12` on GitHub, `!7` on GitLab.
    pub fn sign(self) -> char {
        match self {
            Forge::GitHub => '#',
            Forge::GitLab => '!',
        }
    }

    /// What it calls its requests, for the lines about them.
    pub fn noun(self) -> &'static str {
        match self {
            Forge::GitHub => "PRs",
            Forge::GitLab => "MRs",
        }
    }

    /// The CLI's name, as the lines about it say it.
    fn cli(self) -> &'static str {
        match self {
            Forge::GitHub => "gh",
            Forge::GitLab => "glab",
        }
    }
}

/// One open pull request (GitHub) or merge request (GitLab).
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequest {
    /// GitHub's number, GitLab's iid.
    pub number: u64,
    /// This and the other texts but `source` and `description` are one
    /// plain line (`plain_line`), as drawn.
    pub title: String,
    pub draft: bool,
    pub author: String,
    /// The source (head) branch as the forge names it, to match a local
    /// branch by; `source_shown` is the one drawn.
    pub source: String,
    /// Set when the source branch is in another repository (a fork): its
    /// owner on GitHub; empty on GitLab, whose list doesn't name it.
    pub fork: Option<String>,
    /// The target (base) branch.
    pub target: String,
    /// The review decision (GitHub) or merge status (GitLab) in plain
    /// words, if it has one worth showing.
    pub review: Option<String>,
    /// As the forge says it: an RFC 3339 timestamp in UTC.
    pub updated: String,
    pub url: String,
    /// Plain text: escape sequences and control characters dropped, tabs
    /// expanded.
    pub description: String,
    pub forge: Forge,
}

impl PullRequest {
    /// The title without the draft marker the forge puts in front of a
    /// draft's (`Draft:`, `[Draft]`, `(Draft)`, `WIP:`, `[WIP]`), as the
    /// draft mark already says it. Any other title is as it is.
    pub fn shown_title(&self) -> &str {
        if !self.draft {
            return &self.title;
        }
        for marker in ["draft:", "[draft]", "(draft)", "wip:", "[wip]"] {
            if let Some(head) = self.title.get(..marker.len())
                && head.eq_ignore_ascii_case(marker)
            {
                let rest = self.title[marker.len()..].trim_start();
                if !rest.is_empty() {
                    return rest;
                }
            }
        }
        &self.title
    }

    /// Where the source branch is: `owner:branch` for a GitHub fork, as
    /// GitHub writes it, `branch (fork)` for a GitLab one; plain text.
    pub fn source_shown(&self) -> String {
        let source = plain_line(&self.source);
        match self.fork.as_deref() {
            None => source,
            Some("") => format!("{source} (fork)"),
            Some(owner) => format!("{owner}:{source}"),
        }
    }
}

/// What reading one repository gave.
#[derive(Debug, Clone, PartialEq)]
pub enum RepoPrs {
    /// Its open PRs/MRs, at most `LIMIT`; `more` when it has others.
    Prs {
        forge: Forge,
        prs: Vec<PullRequest>,
        more: bool,
    },
    /// No GitHub/GitLab remote: a note, not an error.
    NoForge,
    /// Why it couldn't be read, as one plain-language line.
    Failed(String),
}

/// Read the open PRs/MRs of the repository at `repo_root`: with `gh` when
/// its `origin` is on a GitHub host, with `glab` on a GitLab host, else
/// `NoForge` without running anything.
pub fn read_repo(repo_root: &Path, gh: &Path, glab: &Path, deadline: Duration) -> RepoPrs {
    let forge = git::remote_url(repo_root)
        .as_deref()
        .and_then(host_of)
        .and_then(Forge::of_host);
    match forge {
        Some(Forge::GitHub) => read(repo_root, Forge::GitHub, gh, deadline),
        Some(Forge::GitLab) => read(repo_root, Forge::GitLab, glab, deadline),
        None => RepoPrs::NoForge,
    }
}

/// The host of a remote URL: `https://host/..`, `ssh://git@host:22/..` or
/// the scp-like `git@host:path`.
fn host_of(url: &str) -> Option<&str> {
    let host = match url.split_once("://") {
        Some((_, rest)) => {
            let authority = rest.split('/').next()?;
            let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            authority.split(':').next()?
        }
        None => {
            let (before, _) = url.split_once(':')?;
            before.rsplit_once('@').map_or(before, |(_, h)| h)
        }
    };
    (!host.is_empty()).then_some(host)
}

/// Run `forge`'s list command with `binary` in `repo_root`, which the CLI
/// resolves the project from, and parse its JSON. A call whose exit or
/// output takes longer than `deadline` is killed and reported as timed out.
pub fn read(repo_root: &Path, forge: Forge, binary: &Path, deadline: Duration) -> RepoPrs {
    let cli = forge.cli();
    let output = match run(repo_root, forge, binary, deadline) {
        Ok(output) => output,
        Err(line) => return RepoPrs::Failed(line),
    };
    if !output.status.success() {
        return RepoPrs::Failed(failure_line(cli, &output));
    }
    match parse(forge, &output.stdout) {
        Some(mut prs) => {
            let more = prs.len() > LIMIT;
            prs.truncate(LIMIT);
            RepoPrs::Prs { forge, prs, more }
        }
        None => RepoPrs::Failed(format!("could not read {cli} output")),
    }
}

/// `forge`'s list command, not yet started.
fn list_command(forge: Forge, binary: &Path) -> Command {
    let mut command = Command::new(binary);
    match forge {
        Forge::GitHub => command.args([
            "pr",
            "list",
            "--json",
            "number,title,isDraft,author,headRefName,isCrossRepository,headRepositoryOwner,baseRefName,reviewDecision,updatedAt,url,body",
            "-L",
            ASK,
        ]),
        Forge::GitLab => command.args(["mr", "list", "-F", "json", "-P", ASK]),
    };
    command
}

/// Start the list command in `repo_root` and collect its exit status and
/// output, all within `deadline`; past it the child is killed. The error is
/// the one failure line.
fn run(
    repo_root: &Path,
    forge: Forge,
    binary: &Path,
    deadline: Duration,
) -> Result<Output, String> {
    let cli = forge.cli();
    let mut child = list_command(forge, binary)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{cli} not found (is it installed?)"),
            _ => format!("could not run {cli}: {e}"),
        })?;
    // Read both pipes as the call runs, so a full one can't stall it.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let end = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{cli} timed out"));
            }
            // Short enough that a quick CLI is not held up; the value is
            // arbitrary (`naming` polls at 100 ms for a call that is slower).
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("could not run {cli}: {e}"));
            }
        }
    };
    // A process the call started may still hold a pipe: the deadline
    // covers the output too.
    let wait =
        |rx: Receiver<Vec<u8>>| rx.recv_timeout(end.saturating_duration_since(Instant::now()));
    match (wait(stdout), wait(stderr)) {
        (Ok(stdout), Ok(stderr)) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        _ => Err(format!("{cli} timed out")),
    }
}

/// The one line for a call that exited non-zero: the message of the JSON
/// error `glab -F json` prints, else its stderr cleaned, else its exit
/// code. The CLI's own failure mark in front (glab's `ERROR`, gh's `X`)
/// goes: the UI marks a failure itself.
fn failure_line(cli: &str, output: &Output) -> String {
    let message = serde_json::from_slice::<GlabError>(&output.stdout)
        .map(|e| e.error.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(&output.stderr).into_owned());
    let line = git::one_line(&message);
    let line = without_failure_mark(&line);
    if !line.is_empty() {
        return line.to_string();
    }
    match output.status.code() {
        Some(code) => format!("{cli} exited with code {code} and said nothing more"),
        None => format!("{cli} was stopped by a signal"),
    }
}

/// `glab`'s error with `-F json`, on stdout.
#[derive(Deserialize)]
struct GlabError {
    error: GlabErrorMessage,
}

#[derive(Deserialize)]
struct GlabErrorMessage {
    message: String,
}

/// `line` without a CLI's failure mark in front: `ERROR`, `error:` (any
/// case) or gh's `X ` before a capital.
fn without_failure_mark(line: &str) -> &str {
    let rest = line
        .get(..6)
        .filter(|head| head.eq_ignore_ascii_case("error:"))
        .map(|_| &line[6..])
        .or_else(|| {
            line.get(..5)
                .filter(|head| *head == "ERROR")
                .map(|_| &line[5..])
                .filter(|rest| rest.starts_with(char::is_whitespace))
        })
        .or_else(|| {
            line.strip_prefix("X ")
                .filter(|rest| rest.starts_with(|c: char| c.is_uppercase()))
        });
    rest.map_or(line, str::trim_start)
}

/// Seconds since the Unix epoch of an RFC 3339 timestamp, as both CLIs
/// write `updated`: `2026-12-02T16:08:15Z`, with optional fractional
/// seconds and a `Z` or `±hh:mm` offset. `None` for anything else.
pub fn epoch_seconds(stamp: &str) -> Option<i64> {
    let b = stamp.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let digits = stamp.get(from..from + len)?;
        digits
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| digits.parse().ok())?
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (year, month, day) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (hour, minute, second) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let mut rest = &stamp[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &frac[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            sign * (num(stamp.len() - 5, 2)? * 3600 + num(stamp.len() - 2, 2)? * 60)
        }
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// Everything `pipe` yields, read on its own thread and sent once it ends.
/// After a timeout the thread outlives the call if a process the call
/// started still holds the pipe; it ends when that pipe closes.
fn drain(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut out);
        }
        let _ = tx.send(out);
    });
    rx
}

/// The PRs/MRs in `forge`'s JSON `output`, or `None` when it isn't the
/// list of them. The JSON is deserialized with serde into the structs below
/// rather than read from the CLIs' `--jq` text output: a field's absence or
/// a null is then a typed case, not a misparsed line. The structs match the
/// fields of the CLIs this was written against (gh 2.106, glab 1.133); a
/// later change of shape fails as the one "could not read" line.
fn parse(forge: Forge, output: &[u8]) -> Option<Vec<PullRequest>> {
    match forge {
        Forge::GitHub => serde_json::from_slice::<Vec<GhPr>>(output)
            .ok()
            .map(|v| v.into_iter().map(GhPr::into_pr).collect()),
        Forge::GitLab => serde_json::from_slice::<Vec<GlabMr>>(output)
            .ok()
            .map(|v| v.into_iter().map(GlabMr::into_pr).collect()),
    }
}

/// One entry of `gh pr list --json ...`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    title: String,
    #[serde(default)]
    is_draft: bool,
    author: Option<GhAuthor>,
    head_ref_name: String,
    #[serde(default)]
    is_cross_repository: bool,
    head_repository_owner: Option<GhAuthor>,
    base_ref_name: String,
    /// Empty when no review decision applies.
    review_decision: Option<String>,
    updated_at: String,
    url: String,
    body: Option<String>,
}

#[derive(Deserialize)]
struct GhAuthor {
    login: String,
}

impl GhPr {
    fn into_pr(self) -> PullRequest {
        PullRequest {
            number: self.number,
            title: plain_line(&self.title),
            draft: self.is_draft,
            author: plain_line(&self.author.map(|a| a.login).unwrap_or_default()),
            source: self.head_ref_name,
            fork: self.is_cross_repository.then(|| {
                plain_line(
                    &self
                        .head_repository_owner
                        .map(|o| o.login)
                        .unwrap_or_default(),
                )
            }),
            target: plain_line(&self.base_ref_name),
            review: self.review_decision.as_deref().and_then(review_words),
            updated: plain_line(&self.updated_at),
            url: plain_line(&self.url),
            description: plain_text(&self.body.unwrap_or_default()),
            forge: Forge::GitHub,
        }
    }
}

/// One entry of `glab mr list -F json`.
#[derive(Deserialize)]
struct GlabMr {
    iid: u64,
    title: String,
    #[serde(default)]
    draft: bool,
    author: Option<GlabAuthor>,
    source_branch: String,
    target_branch: String,
    source_project_id: Option<u64>,
    target_project_id: Option<u64>,
    detailed_merge_status: Option<String>,
    updated_at: String,
    web_url: String,
    description: Option<String>,
}

#[derive(Deserialize)]
struct GlabAuthor {
    username: String,
}

impl GlabMr {
    fn into_pr(self) -> PullRequest {
        PullRequest {
            number: self.iid,
            title: plain_line(&self.title),
            draft: self.draft,
            author: plain_line(&self.author.map(|a| a.username).unwrap_or_default()),
            source: self.source_branch,
            fork: (self.source_project_id != self.target_project_id).then(String::new),
            target: plain_line(&self.target_branch),
            review: self.detailed_merge_status.as_deref().and_then(merge_words),
            updated: plain_line(&self.updated_at),
            url: plain_line(&self.web_url),
            description: plain_text(&self.description.unwrap_or_default()),
            forge: Forge::GitLab,
        }
    }
}

/// GitHub's review decision in plain words; `None` when empty.
fn review_words(decision: &str) -> Option<String> {
    Some(match decision {
        "" => return None,
        "APPROVED" => "approved".into(),
        "REVIEW_REQUIRED" => "review required".into(),
        "CHANGES_REQUESTED" => "changes requested".into(),
        other => plain_line(&other.to_lowercase().replace('_', " ")),
    })
}

/// GitLab's detailed merge status in plain words: what stands between the
/// MR and merging, or that nothing does. `None` when empty or when it says
/// nothing of use: a draft (the draft mark says it), or GitLab still
/// working it out.
fn merge_words(status: &str) -> Option<String> {
    Some(match status {
        "" | "draft_status" | "unchecked" | "checking" | "preparing" | "approvals_syncing" => {
            return None;
        }
        "mergeable" => "mergeable".into(),
        "not_approved" => "not approved".into(),
        "requested_changes" => "changes requested".into(),
        "ci_must_pass" => "CI must pass".into(),
        "ci_still_running" => "CI running".into(),
        "discussions_not_resolved" => "unresolved threads".into(),
        "conflict" => "conflicts".into(),
        "need_rebase" => "needs a rebase".into(),
        "merge_request_blocked" => "blocked by another MR".into(),
        "status_checks_must_pass" => "status checks must pass".into(),
        other => plain_line(&other.replace('_', " ")),
    })
}

/// A description as plain text: line breaks as `\n` (`one_break`), tabs
/// as four spaces, so indented text keeps its indent, then escape
/// sequences and control characters dropped (`git::plain`).
fn plain_text(text: &str) -> String {
    git::plain(&one_break(text).replace('\t', "    "))
}

/// A one-line field (a title, a login, a branch, a URL) as plain text:
/// cleaned as `git::plain` does, then each run of whitespace (a tab, a
/// line break, a space left where an escape was) one space, with none at
/// either end, so words neither run together nor drift apart. Every text
/// the forge gives goes through this or `plain_text` on its way in, so
/// nothing drawn holds what a terminal would draw otherwise than ratatui
/// counts it.
fn plain_line(text: &str) -> String {
    git::plain(&one_break(text))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` with each line break as `\n`: CRLF as one, and a lone CR (which
/// `git::plain` would take for a redrawn line) and the Unicode line and
/// paragraph separators (U+2028, U+2029, U+0085) as one each.
fn one_break(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(['\r', '\u{2028}', '\u{2029}', '\u{85}'], "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, fake_script, git, repo_with_worktrees};
    use std::path::PathBuf;

    const GH_JSON: &str = r#"[
      {"author":{"id":"X","is_bot":false,"login":"ana","name":"Ana"},
       "baseRefName":"main","body":"Adds a thing.\n\n\tMore.\u001b[31m","headRefName":"ana-thing",
       "isCrossRepository":false,"headRepositoryOwner":{"id":"Y","login":"o"},
       "isDraft":false,"number":12,"reviewDecision":"APPROVED","state":"OPEN",
       "title":"Add the thing","updatedAt":"2026-12-02T14:43:59Z",
       "url":"https://github.com/o/r/pull/12"},
      {"author":{"login":"bo"},"baseRefName":"main","body":null,"headRefName":"wip",
       "isDraft":true,"number":13,"reviewDecision":"","state":"OPEN",
       "title":"WIP","updatedAt":"2026-12-03T01:00:00Z",
       "url":"https://github.com/o/r/pull/13"},
      {"author":{"login":"cy"},"baseRefName":"main","body":"","headRefName":"main",
       "isCrossRepository":true,"headRepositoryOwner":{"login":"cy"},
       "isDraft":false,"number":14,"reviewDecision":"CHANGES_REQUESTED","state":"OPEN",
       "title":"From a fork","updatedAt":"2026-12-03T01:00:00Z",
       "url":"https://github.com/o/r/pull/14"}
    ]"#;

    const GLAB_JSON: &str = r#"[
      {"id":1,"iid":7,"target_branch":"main","source_branch":"feat","title":"Do it",
       "state":"opened","updated_at":"2026-12-02T16:08:15.829Z",
       "author":{"id":3,"username":"cy","name":"Cy"},"description":"Body",
       "draft":true,"detailed_merge_status":"not_approved",
       "source_project_id":5,"target_project_id":5,
       "web_url":"https://gitlab.example/g/p/-/merge_requests/7"},
      {"iid":8,"target_branch":"main","source_branch":"b","title":"T","state":"opened",
       "updated_at":"2026-12-02T16:08:15.829Z","author":null,"description":null,
       "source_project_id":6,"target_project_id":5,
       "detailed_merge_status":"","web_url":"https://gitlab.example/g/p/-/merge_requests/8"}
    ]"#;

    #[test]
    fn github_json_becomes_pull_requests() {
        let prs = parse(Forge::GitHub, GH_JSON.as_bytes()).unwrap();
        assert_eq!(prs.len(), 3);
        assert_eq!(
            prs[0],
            PullRequest {
                number: 12,
                title: "Add the thing".into(),
                draft: false,
                author: "ana".into(),
                source: "ana-thing".into(),
                fork: None,
                target: "main".into(),
                review: Some("approved".into()),
                updated: "2026-12-02T14:43:59Z".into(),
                url: "https://github.com/o/r/pull/12".into(),
                // The tab expanded, the escape sequence dropped.
                description: "Adds a thing.\n\n    More.".into(),
                forge: Forge::GitHub,
            }
        );
        // A draft, no review decision (empty), a null body.
        assert!(prs[1].draft);
        assert_eq!(prs[1].review, None);
        assert_eq!(prs[1].description, "");
        // From a fork: its owner is kept, and its branch is shown with it.
        assert_eq!(prs[2].fork.as_deref(), Some("cy"));
        assert_eq!(prs[2].source_shown(), "cy:main");
        assert_eq!(prs[2].review.as_deref(), Some("changes requested"));
    }

    #[test]
    fn gitlab_json_becomes_merge_requests() {
        let mrs = parse(Forge::GitLab, GLAB_JSON.as_bytes()).unwrap();
        assert_eq!(
            mrs[0],
            PullRequest {
                number: 7,
                title: "Do it".into(),
                draft: true,
                author: "cy".into(),
                source: "feat".into(),
                fork: None,
                target: "main".into(),
                review: Some("not approved".into()),
                updated: "2026-12-02T16:08:15.829Z".into(),
                url: "https://gitlab.example/g/p/-/merge_requests/7".into(),
                description: "Body".into(),
                forge: Forge::GitLab,
            }
        );
        // No author, a null description, an empty merge status, a fork.
        assert_eq!(mrs[1].author, "");
        assert_eq!(mrs[1].description, "");
        assert_eq!(mrs[1].review, None);
        assert_eq!(mrs[1].fork.as_deref(), Some(""));
        assert_eq!(mrs[1].source_shown(), "b (fork)");
    }

    #[test]
    fn review_and_merge_states_are_plain_words() {
        assert_eq!(
            review_words("REVIEW_REQUIRED").as_deref(),
            Some("review required")
        );
        assert_eq!(
            review_words("SOMETHING_NEW").as_deref(),
            Some("something new")
        );
        assert_eq!(review_words(""), None);
        for (status, words) in [
            ("mergeable", Some("mergeable")),
            ("ci_must_pass", Some("CI must pass")),
            ("discussions_not_resolved", Some("unresolved threads")),
            ("conflict", Some("conflicts")),
            ("some_new_status", Some("some new status")),
            // Said by the draft mark, or not worked out yet.
            ("draft_status", None),
            ("unchecked", None),
            ("checking", None),
            ("", None),
        ] {
            assert_eq!(merge_words(status).as_deref(), words, "{status}");
        }
    }

    #[test]
    fn forge_text_is_plain_text_as_drawn() {
        // A tab, a line break, bidi controls, an escape and the emoji
        // selector in each text a forge gives; a fork to show the branch.
        let odd = r#"Tab\there and\na\u202eRLO\u202c \u267b\ufe0f \u001b[31mred"#;
        let json = format!(
            r#"[{{"number":1,"title":"{odd}","author":{{"login":"{odd}"}},
               "headRefName":"{odd}","isCrossRepository":true,
               "headRepositoryOwner":{{"login":"{odd}"}},"baseRefName":"{odd}",
               "updatedAt":"2026-12-02T14:43:59Z","url":"https://x/1","body":"{odd}"}}]"#
        );
        let pr = parse(Forge::GitHub, json.as_bytes()).unwrap().remove(0);
        let line = "Tab here and aRLO ♻ red";
        assert_eq!(pr.title, line);
        assert_eq!(pr.author, line);
        assert_eq!(pr.target, line);
        assert_eq!(pr.source_shown(), format!("{line}:{line}"));
        // The branch stays as named, to match a local one by.
        assert!(pr.source.contains('\t'));
        // A description keeps its lines and indents.
        assert_eq!(pr.description, "Tab    here and\naRLO ♻ red");
    }

    #[test]
    fn forge_line_breaks_spaces_and_strings_are_cleaned() {
        // CRLF, a lone CR, U+2028, leading and doubled spaces around a
        // bidi control, a DCS and an APC string, and colours in the URL.
        let odd = r#"\u202e\u202e   lead\r\nbreak\u2028sep\rcr  \u001bP1;2q\u001b\\ dcs\u001b_x\u001b\\ end  "#;
        let json = format!(
            r#"[{{"number":1,"title":"{odd}","author":{{"login":"{odd}"}},
               "headRefName":"b","baseRefName":"{odd}",
               "updatedAt":"2026-12-02T14:43:59Z\u001b[0m",
               "url":"https://x/pull/1\u001b[31m",
               "body":"a\r\nb\u2028c\r\n\tindent \u001bPq\u001b\\x"}}]"#
        );
        let pr = parse(Forge::GitHub, json.as_bytes()).unwrap().remove(0);
        let line = "lead break sep cr dcs end";
        assert_eq!(pr.title, line);
        assert_eq!(pr.author, line);
        assert_eq!(pr.target, line);
        assert_eq!(pr.url, "https://x/pull/1");
        assert_eq!(pr.updated, "2026-12-02T14:43:59Z");
        // A description keeps one line per break and its indent.
        assert_eq!(pr.description, "a\nb\nc\n    indent x");
    }

    #[test]
    fn a_drafts_title_drops_the_forges_draft_marker() {
        let mut pr = parse(Forge::GitLab, GLAB_JSON.as_bytes())
            .unwrap()
            .remove(0);
        for (title, shown) in [
            ("Draft: feat: add logs", "feat: add logs"),
            ("draft:feat", "feat"),
            ("[Draft] Fix it", "Fix it"),
            ("(Draft) Fix it", "Fix it"),
            ("WIP: Fix it", "Fix it"),
            ("[WIP] Fix it", "Fix it"),
            ("Drafting the plan", "Drafting the plan"),
            // Nothing after it: the title stays whole.
            ("Draft:", "Draft:"),
            ("日本語", "日本語"),
        ] {
            pr.title = title.into();
            assert_eq!(pr.shown_title(), shown, "{title}");
        }
        // Only a draft's.
        pr.draft = false;
        pr.title = "WIP: Fix it".into();
        assert_eq!(pr.shown_title(), "WIP: Fix it");
    }

    #[test]
    fn timestamps_become_epoch_seconds() {
        assert_eq!(epoch_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_seconds("2026-12-02T14:43:59Z"), Some(1_796_222_639));
        assert_eq!(
            epoch_seconds("2026-12-02T16:08:15.829Z"),
            Some(1_796_227_695)
        );
        assert_eq!(
            epoch_seconds("2026-12-02T21:38:15+05:30"),
            Some(1_796_227_695)
        );
        assert_eq!(
            epoch_seconds("2000-03-01T00:00:00-01:00"),
            Some(951_872_400)
        );
        for bad in [
            "",
            "yesterday",
            "2026-12-02",
            "2026-13-02T00:00:00Z",
            "2026-12-02T00:00:00",
        ] {
            assert_eq!(epoch_seconds(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_empty_list_is_no_pull_requests_and_other_output_is_unreadable() {
        assert_eq!(parse(Forge::GitHub, b"[]"), Some(vec![]));
        assert_eq!(parse(Forge::GitLab, b"[]"), Some(vec![]));
        for bad in [&b""[..], b"not json", b"{}", b"[{\"number\":1}]"] {
            assert_eq!(parse(Forge::GitHub, bad), None, "{bad:?}");
            assert_eq!(parse(Forge::GitLab, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn hosts_come_from_https_and_scp_like_urls() {
        for (url, host) in [
            ("https://github.com/o/r.git", "github.com"),
            (
                "https://user:tok@gitlab.example.com:8443/g/p",
                "gitlab.example.com",
            ),
            ("ssh://git@host.example:22/o/r.git", "host.example"),
            ("git@github.com:o/r.git", "github.com"),
            ("gitlab.example:g/p.git", "gitlab.example"),
        ] {
            assert_eq!(host_of(url), Some(host), "{url}");
        }
        assert_eq!(host_of("/local/path/repo"), None);
        assert_eq!(host_of(""), None);
    }

    #[test]
    fn only_hosts_naming_a_forge_are_one() {
        assert_eq!(Forge::of_host("github.com"), Some(Forge::GitHub));
        assert_eq!(Forge::of_host("GitHub.example.org"), Some(Forge::GitHub));
        assert_eq!(
            Forge::of_host("sgts.gitlab-dedicated.com"),
            Some(Forge::GitLab)
        );
        assert_eq!(Forge::of_host("git.example.com"), None);
        assert_eq!(Forge::of_host("bitbucket.org"), None);
    }

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn a_successful_call_gives_its_pull_requests() {
        let tmp = TempDir::new("forge-ok");
        // The fake checks it was asked for what the reader should ask.
        let gh = fake_script(
            tmp.path(),
            "gh",
            &format!(
                "[ \"$*\" = \"pr list --json number,title,isDraft,author,headRefName,isCrossRepository,headRepositoryOwner,baseRefName,reviewDecision,updatedAt,url,body -L 51\" ] || exit 9\ncat <<'EOF'\n{GH_JSON}\nEOF"
            ),
        );
        let RepoPrs::Prs { forge, prs, more } = read(tmp.path(), Forge::GitHub, &gh, LONG) else {
            panic!("not read");
        };
        assert_eq!((forge, prs.len(), more), (Forge::GitHub, 3, false));
        assert_eq!(prs[0].number, 12);

        let glab = fake_script(
            tmp.path(),
            "glab",
            &format!(
                "[ \"$*\" = \"mr list -F json -P 51\" ] || exit 9\ncat <<'EOF'\n{GLAB_JSON}\nEOF"
            ),
        );
        let RepoPrs::Prs { forge, prs, .. } = read(tmp.path(), Forge::GitLab, &glab, LONG) else {
            panic!("not read");
        };
        assert_eq!((forge, prs[0].number), (Forge::GitLab, 7));
    }

    #[test]
    fn a_list_past_the_limit_is_cut_and_says_there_are_more() {
        let tmp = TempDir::new("forge-more");
        let entry = |n: usize| {
            format!(
                r#"{{"number":{n},"title":"T","headRefName":"b","baseRefName":"main","updatedAt":"","url":""}}"#
            )
        };
        for (count, shown, more) in [(LIMIT, LIMIT, false), (LIMIT + 1, LIMIT, true)] {
            let list: Vec<String> = (1..=count).map(entry).collect();
            let gh = fake_script(
                tmp.path(),
                "gh",
                &format!("cat <<'EOF'\n[{}]\nEOF", list.join(",")),
            );
            let RepoPrs::Prs {
                prs, more: said, ..
            } = read(tmp.path(), Forge::GitHub, &gh, LONG)
            else {
                panic!("not read");
            };
            assert_eq!((prs.len(), said), (shown, more), "{count}");
        }
    }

    #[test]
    fn the_call_runs_in_the_repository() {
        let tmp = TempDir::new("forge-cwd");
        let gh = fake_script(tmp.path(), "gh", "pwd > \"$PWD/ran-here\"\necho '[]'");
        let repo = tmp.path().join("work");
        std::fs::create_dir(&repo).unwrap();
        assert_eq!(read(&repo, Forge::GitHub, &gh, LONG), none(Forge::GitHub));
        assert!(repo.join("ran-here").exists());
    }

    /// An empty list read from `forge`.
    fn none(forge: Forge) -> RepoPrs {
        RepoPrs::Prs {
            forge,
            prs: vec![],
            more: false,
        }
    }

    #[test]
    fn a_failing_call_gives_its_stderr_as_one_line() {
        let tmp = TempDir::new("forge-fail");
        let gh = fake_script(
            tmp.path(),
            "gh",
            "printf 'To get started with GitHub CLI, please run:  gh auth login\\nOr set GH_TOKEN.\\n' >&2\nexit 4",
        );
        assert_eq!(
            read(tmp.path(), Forge::GitHub, &gh, LONG),
            RepoPrs::Failed(
                "To get started with GitHub CLI, please run: gh auth login. Or set GH_TOKEN."
                    .into()
            )
        );
        let glab = fake_script(tmp.path(), "glab", "exit 3");
        assert_eq!(
            read(tmp.path(), Forge::GitLab, &glab, LONG),
            RepoPrs::Failed("glab exited with code 3 and said nothing more".into())
        );
    }

    #[test]
    fn a_clis_own_failure_mark_is_dropped() {
        let tmp = TempDir::new("forge-mark");
        // gh's mark, and glab's boxed `ERROR` with its JSON error on stdout,
        // which is preferred.
        let gh = fake_script(
            tmp.path(),
            "gh",
            "echo 'X No default remote repository has been set.' >&2\nexit 1",
        );
        assert_eq!(
            read(tmp.path(), Forge::GitHub, &gh, LONG),
            RepoPrs::Failed("No default remote repository has been set.".into())
        );
        let glab = fake_script(
            tmp.path(),
            "glab",
            "printf '%s\\n' '{\"error\":{\"message\":\"none of the git remotes point to a known GitLab host.\\n\\nConfigured remotes: x\"}}'\nprintf '   \\n   ERROR  \\n   \\n  none of the git remotes\\n' >&2\nexit 1",
        );
        assert_eq!(
            read(tmp.path(), Forge::GitLab, &glab, LONG),
            RepoPrs::Failed(
                "none of the git remotes point to a known GitLab host. Configured remotes: x"
                    .into()
            )
        );
        for (line, shown) in [
            ("ERROR  none of them", "none of them"),
            ("error: bad thing", "bad thing"),
            ("Error: bad thing", "bad thing"),
            ("X Failed", "Failed"),
            ("X marks the spot", "X marks the spot"),
            ("ERRORS were found", "ERRORS were found"),
            ("plain", "plain"),
        ] {
            assert_eq!(without_failure_mark(line), shown, "{line}");
        }
    }

    #[test]
    fn unreadable_output_is_one_line() {
        let tmp = TempDir::new("forge-garbage");
        let gh = fake_script(tmp.path(), "gh", "echo 'Showing 1 pull request'");
        assert_eq!(
            read(tmp.path(), Forge::GitHub, &gh, LONG),
            RepoPrs::Failed("could not read gh output".into())
        );
    }

    #[test]
    fn a_missing_binary_says_to_install_it() {
        let tmp = TempDir::new("forge-missing");
        let nowhere = tmp.path().join("no-such-gh");
        assert_eq!(
            read(tmp.path(), Forge::GitHub, &nowhere, LONG),
            RepoPrs::Failed("gh not found (is it installed?)".into())
        );
        assert_eq!(
            read(tmp.path(), Forge::GitLab, &nowhere, LONG),
            RepoPrs::Failed("glab not found (is it installed?)".into())
        );
    }

    #[test]
    fn a_call_past_its_deadline_is_killed() {
        let tmp = TempDir::new("forge-slow");
        // `exec`, so no child of the script keeps the pipe open after the kill.
        let gh = fake_script(tmp.path(), "gh", "exec sleep 30");
        let start = Instant::now();
        assert_eq!(
            read(tmp.path(), Forge::GitHub, &gh, Duration::from_millis(200)),
            RepoPrs::Failed("gh timed out".into())
        );
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_large_output_does_not_stall_the_call() {
        let tmp = TempDir::new("forge-big");
        // Far more than a pipe holds, then a valid list.
        let gh = fake_script(
            tmp.path(),
            "gh",
            "head -c 300000 /dev/zero | tr '\\0' ' '\necho '[]'",
        );
        assert_eq!(
            read(tmp.path(), Forge::GitHub, &gh, LONG),
            none(Forge::GitHub)
        );
    }

    /// A repository at `<dir>/<name>` with `origin` set to `url` (or none).
    fn repo_with_origin(dir: &Path, name: &str, url: Option<&str>) -> PathBuf {
        let root = dir.join(name);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        if let Some(url) = url {
            git(&root, &["remote", "add", "origin", url]);
        }
        root
    }

    #[test]
    fn read_repo_picks_the_cli_by_the_origin_host() {
        let tmp = TempDir::new("forge-pick");
        let gh = fake_script(tmp.path(), "gh", "echo '[]'");
        let glab = fake_script(
            tmp.path(),
            "glab",
            &format!("cat <<'EOF'\n{GLAB_JSON}\nEOF"),
        );
        // Would fail if run.
        let never = fake_script(tmp.path(), "never", "echo ran >&2\nexit 1");

        let github = repo_with_origin(tmp.path(), "a", Some("https://github.com/o/r.git"));
        assert_eq!(read_repo(&github, &gh, &never, LONG), none(Forge::GitHub));

        let gitlab = repo_with_origin(tmp.path(), "b", Some("git@my.gitlab.example:g/p.git"));
        let RepoPrs::Prs { prs: mrs, .. } = read_repo(&gitlab, &never, &glab, LONG) else {
            panic!("not read");
        };
        assert_eq!(mrs.len(), 2);

        for (name, url) in [("c", Some("https://git.example.com/o/r.git")), ("d", None)] {
            let root = repo_with_origin(tmp.path(), name, url);
            assert_eq!(read_repo(&root, &never, &never, LONG), RepoPrs::NoForge);
        }
    }

    #[test]
    fn read_repo_of_a_plain_repository_has_no_forge() {
        let tmp = TempDir::new("forge-plain");
        let root = repo_with_worktrees(tmp.path(), &[]);
        let never = fake_script(tmp.path(), "never", "exit 1");
        assert_eq!(read_repo(&root, &never, &never, LONG), RepoPrs::NoForge);
    }
}
