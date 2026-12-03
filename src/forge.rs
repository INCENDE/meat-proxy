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
/// or reviewer filter; a repository with more shows its first 50. Both CLIs
/// default to 30; 50 is a round number a little above that, chosen
/// arbitrarily, to keep a busy repository's list from being cut short.
const LIMIT: &str = "50";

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
    pub title: String,
    pub draft: bool,
    pub author: String,
    /// The source (head) branch.
    pub source: String,
    /// The target (base) branch.
    pub target: String,
    /// As the forge says it, e.g. `OPEN` or `opened`.
    pub state: String,
    /// The review decision (GitHub) or merge status (GitLab), if it has one.
    pub review: Option<String>,
    /// As the forge says it: an ISO timestamp.
    pub updated: String,
    pub url: String,
    pub description: String,
    pub forge: Forge,
}

/// What reading one repository gave.
#[derive(Debug, Clone, PartialEq)]
pub enum RepoPrs {
    Prs(Vec<PullRequest>),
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
        Some(prs) => RepoPrs::Prs(prs),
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
            "number,title,isDraft,author,headRefName,baseRefName,state,reviewDecision,updatedAt,url,body",
            "-L",
            LIMIT,
        ]),
        Forge::GitLab => command.args(["mr", "list", "-F", "json", "-P", LIMIT]),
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

/// The one line for a call that exited non-zero: its stderr cleaned, else
/// its exit code.
fn failure_line(cli: &str, output: &Output) -> String {
    let line = git::one_line(&String::from_utf8_lossy(&output.stderr));
    if !line.is_empty() {
        return line;
    }
    match output.status.code() {
        Some(code) => format!("{cli} exited with code {code} and said nothing more"),
        None => format!("{cli} was stopped by a signal"),
    }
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
    base_ref_name: String,
    state: String,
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
            title: self.title,
            draft: self.is_draft,
            author: self.author.map(|a| a.login).unwrap_or_default(),
            source: self.head_ref_name,
            target: self.base_ref_name,
            state: self.state,
            review: self.review_decision.filter(|r| !r.is_empty()),
            updated: self.updated_at,
            url: self.url,
            description: self.body.unwrap_or_default(),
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
    state: String,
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
            title: self.title,
            draft: self.draft,
            author: self.author.map(|a| a.username).unwrap_or_default(),
            source: self.source_branch,
            target: self.target_branch,
            state: self.state,
            review: self.detailed_merge_status.filter(|r| !r.is_empty()),
            updated: self.updated_at,
            url: self.web_url,
            description: self.description.unwrap_or_default(),
            forge: Forge::GitLab,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, fake_script, git, repo_with_worktrees};
    use std::path::PathBuf;

    const GH_JSON: &str = r#"[
      {"author":{"id":"X","is_bot":false,"login":"ana","name":"Ana"},
       "baseRefName":"main","body":"Adds a thing.\n\nMore.","headRefName":"ana-thing",
       "isDraft":false,"number":12,"reviewDecision":"APPROVED","state":"OPEN",
       "title":"Add the thing","updatedAt":"2026-12-02T14:43:59Z",
       "url":"https://github.com/o/r/pull/12"},
      {"author":{"login":"bo"},"baseRefName":"main","body":null,"headRefName":"wip",
       "isDraft":true,"number":13,"reviewDecision":"","state":"OPEN",
       "title":"WIP","updatedAt":"2026-12-03T01:00:00Z",
       "url":"https://github.com/o/r/pull/13"}
    ]"#;

    const GLAB_JSON: &str = r#"[
      {"id":1,"iid":7,"target_branch":"main","source_branch":"feat","title":"Do it",
       "state":"opened","updated_at":"2026-12-02T16:08:15.829Z",
       "author":{"id":3,"username":"cy","name":"Cy"},"description":"Body",
       "draft":true,"detailed_merge_status":"not_approved",
       "web_url":"https://gitlab.example/g/p/-/merge_requests/7"},
      {"iid":8,"target_branch":"main","source_branch":"b","title":"T","state":"opened",
       "updated_at":"2026-12-02T16:08:15.829Z","author":null,"description":null,
       "detailed_merge_status":"","web_url":"https://gitlab.example/g/p/-/merge_requests/8"}
    ]"#;

    #[test]
    fn github_json_becomes_pull_requests() {
        let prs = parse(Forge::GitHub, GH_JSON.as_bytes()).unwrap();
        assert_eq!(prs.len(), 2);
        assert_eq!(
            prs[0],
            PullRequest {
                number: 12,
                title: "Add the thing".into(),
                draft: false,
                author: "ana".into(),
                source: "ana-thing".into(),
                target: "main".into(),
                state: "OPEN".into(),
                review: Some("APPROVED".into()),
                updated: "2026-12-02T14:43:59Z".into(),
                url: "https://github.com/o/r/pull/12".into(),
                description: "Adds a thing.\n\nMore.".into(),
                forge: Forge::GitHub,
            }
        );
        // A draft, no review decision (empty), a null body.
        assert!(prs[1].draft);
        assert_eq!(prs[1].review, None);
        assert_eq!(prs[1].description, "");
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
                target: "main".into(),
                state: "opened".into(),
                review: Some("not_approved".into()),
                updated: "2026-12-02T16:08:15.829Z".into(),
                url: "https://gitlab.example/g/p/-/merge_requests/7".into(),
                description: "Body".into(),
                forge: Forge::GitLab,
            }
        );
        // No author, a null description, an empty merge status.
        assert_eq!(mrs[1].author, "");
        assert_eq!(mrs[1].description, "");
        assert_eq!(mrs[1].review, None);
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
                "[ \"$*\" = \"pr list --json number,title,isDraft,author,headRefName,baseRefName,state,reviewDecision,updatedAt,url,body -L 50\" ] || exit 9\ncat <<'EOF'\n{GH_JSON}\nEOF"
            ),
        );
        let RepoPrs::Prs(prs) = read(tmp.path(), Forge::GitHub, &gh, LONG) else {
            panic!("not read");
        };
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 12);

        let glab = fake_script(
            tmp.path(),
            "glab",
            &format!(
                "[ \"$*\" = \"mr list -F json -P 50\" ] || exit 9\ncat <<'EOF'\n{GLAB_JSON}\nEOF"
            ),
        );
        let RepoPrs::Prs(mrs) = read(tmp.path(), Forge::GitLab, &glab, LONG) else {
            panic!("not read");
        };
        assert_eq!(mrs[0].number, 7);
    }

    #[test]
    fn the_call_runs_in_the_repository() {
        let tmp = TempDir::new("forge-cwd");
        let gh = fake_script(tmp.path(), "gh", "pwd > \"$PWD/ran-here\"\necho '[]'");
        let repo = tmp.path().join("work");
        std::fs::create_dir(&repo).unwrap();
        assert_eq!(read(&repo, Forge::GitHub, &gh, LONG), RepoPrs::Prs(vec![]));
        assert!(repo.join("ran-here").exists());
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
                "To get started with GitHub CLI, please run:  gh auth login Or set GH_TOKEN."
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
            RepoPrs::Prs(vec![])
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
        assert_eq!(read_repo(&github, &gh, &never, LONG), RepoPrs::Prs(vec![]));

        let gitlab = repo_with_origin(tmp.path(), "b", Some("git@my.gitlab.example:g/p.git"));
        let RepoPrs::Prs(mrs) = read_repo(&gitlab, &never, &glab, LONG) else {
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
