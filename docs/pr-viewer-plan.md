# PR/MR viewer: design

A narrow icon rail sits left of the sidebar and switches the sidebar between
the existing Worktrees panel and a new PRs/MRs panel. The PRs/MRs panel lists
the open GitHub pull requests (read with `gh`) and GitLab merge requests (read
with `glab`) of every tracked repository, and the right side shows the
selected one's details. This file says how the code works; sections are cited by
name.

## Scope

- Listed: the open PRs/MRs of each tracked repository, up to the limit the
  Assumptions name. No author or reviewer filter.
- Not done: checking a PR/MR out, creating a worktree from one, or any
  action on it other than opening it in the browser.
- The panel is grouped by tracked repository, as the Worktrees panel is: a
  repo header row, the repo's PRs/MRs under it (what the header and rows show
  is in "PR/MR rows and details").

## Modules

| Module | Holds |
|---|---|
| `src/forge.rs` (new) | The forge type, the PR/MR type, the per-repo result, the reader that runs `gh`/`glab`, JSON parsing, error lines |
| `src/git.rs` | `remote_url` and the one-line cleaner, both `pub` (see Shared git helpers) |
| `src/event.rs` | Two new `AppEvent` variants: a read's result, and the browser opener's exit |
| `src/app.rs` | Panel state, keys, clicks, read/queue rule, browser open |
| `src/ui.rs` | `layout` with the rail, drawing the rail, the PRs/MRs panel and the details |
| `src/main.rs` | Sets the rail rect each frame, the `--help` text |

`forge.rs` follows the flat layout of the other outside-tool modules
(`git.rs`, `claude.rs`, `naming.rs`): it starts with a `//!` doc comment and
its tests sit inline at its bottom. The `serde` and `serde_json` crates are
added with the first code that uses them, in `forge.rs`.

## The forge reader (`src/forge.rs`)

```rust
pub enum Forge { GitHub, GitLab }

pub struct PullRequest {
    pub number: u64,          // GitHub number, GitLab iid
    pub title: String,
    pub draft: bool,
    pub author: String,
    pub source: String,       // source (head) branch
    pub target: String,       // target (base) branch
    pub state: String,        // as the forge says it, e.g. OPEN / opened
    pub review: Option<String>, // review decision or merge status, if any
    pub updated: String,      // as the forge says it (an ISO timestamp)
    pub url: String,
    pub description: String,
    pub forge: Forge,         // which forge it came from: the row's `#` or `!`
}

/// What reading one repository gave.
pub enum RepoPrs {
    Prs(Vec<PullRequest>),
    /// No GitHub/GitLab remote: a note, not an error.
    NoForge,
    /// One plain-language line.
    Failed(String),
}
```

- `Forge::of_host(host)` picks `GitHub` when the host contains `github` and
  `GitLab` when it contains `gitlab`, else nothing. The host comes from the
  repo's `origin` remote URL (https, `ssh://` and scp-like ssh forms). A repo without
  `origin`, or with a host naming neither, is `NoForge`.
- `read_repo(repo_root, gh, glab, deadline) -> RepoPrs` reads `origin` with
  `git::remote_url`, picks the forge with `Forge::of_host` on its host, and
  calls `read` with that forge's binary; with neither forge it returns
  `NoForge` without running anything.
- `read(repo_root, forge, binary, deadline) -> RepoPrs` runs the CLI in the repo root, so
  the CLI resolves the project from the directory's git remotes and no URL
  parsing beyond the host is needed. The binary and the deadline are
  parameters: the reader never reads the environment, and the app passes 30
  seconds.
  - GitHub: `gh pr list --json number,title,isDraft,author,headRefName,baseRefName,state,reviewDecision,updatedAt,url,body -L 50`.
  - GitLab: `glab mr list -F json -P 50`.
  - Output is parsed with `serde_json` into private structs that map to
    `PullRequest`. Output that does not parse gives "could not read gh output"
    (or `glab`), as one line.
- Every call has the deadline: the child is polled and killed past it,
  as the naming call is (`src/naming.rs`). Past it the line is "gh timed out"
  (or `glab`). The deadline covers reading the output too: stdout and stderr
  are each read on their own thread so a full pipe cannot stall the call, and
  output still open at the deadline (a process the call left holding a pipe)
  is "gh timed out" as well.
- Failure lines, each one line, none a multi-line dump:
  - binary missing: "gh not found (is it installed?)" (or `glab`), as git's
    "failed to run git (is it installed?)";
  - not logged in, network error, or any non-zero exit: the CLI's stderr
    cleaned to one line; when stderr is empty, "gh exited with code N and said
    nothing more";
  - the binary could not be started or polled otherwise: "could not run gh: <error>";
  - a non-zero exit with no code (a signal) and no stderr: "gh was stopped by a signal";
  - past the deadline, and unreadable output, as above.
- A repo with no open PRs/MRs is `Prs(vec![])` (this repository itself is such
  a case).

### Environment variables

`MEAT_PROXY_GH` and `MEAT_PROXY_GLAB` override the `gh` and `glab` binaries,
as `MEAT_PROXY_CLAUDE` overrides `claude`. They are looked up only where the
app starts a read, which passes both paths to `forge::read_repo`.

## Shared git helpers (`src/git.rs`)

Two things the reader needs already exist or belong with git:

- `pub fn remote_url(repo: &Path) -> Option<String>` returns the URL of
  `origin` (`git remote get-url origin`), `None` when there is none.
- The cleaning that makes tool stderr one line (escape sequences and progress
  lines removed, a leading `fatal: ` dropped, lines joined) was inside
  `git::git`. It is now `pub fn one_line(stderr: &str) -> String` in `git.rs`
  (built on the private `plain`; empty when nothing is left), which both
  `git::git` and the reader call. `git::git` keeps its own exit-code message
  for the empty case.

Both stay in `git.rs` rather than being copied into `forge.rs`: a copy would
give the cleaning rule two homes that drift apart, and `remote_url` is a git
read like `repo_root` and `branch_exists`, so it is tested the same way, against
a real repository in a temp dir.

## Panel state (`src/app.rs`)

- `Panel` is `Worktrees | Prs`, a field of `App`, `Worktrees` at start. It is
  not saved between runs.
- The Worktrees state (`repos`, `rows`, `list`, selections) is untouched by the
  switch, so coming back finds the selection where it was.
- PR state: the per-repo results by repository root path, the PRs/MRs list
  rows (`Repo(i)` header and `Pr(i, j)` item, as the Worktrees rows are
  `Repo` and `Worktree`) with their own `ListState`, and the read bookkeeping
  below.
- Switching to the PRs/MRs panel requests a read. A repo with no result yet
  shows a "loading…" line under its header. Adding a repository (`a`) while
  the panel is shown requests a read too, so its header does not stay loading.
- Adding a repository (`a`) while the panel is shown selects its header there,
  as it selects its row in the Worktrees list.
- The selection stays on the same repo header or PR/MR when a read or a
  repo-list change (untracking a repository) changes the rows, found again by
  repo path and number. A change that moves or removes repos takes the
  selection before the repos change.
- A repo added or removed while a read runs: results are matched by repo path
  and a path no longer tracked is ignored.

### Reads: one at a time

Same shape as git reloads (`request_reload`):

- A read happens when the PRs/MRs panel is shown and on `r` while it is shown;
  never on a timer.
- A read runs on a background thread, one repository after the other, and the
  result goes back as the new `AppEvent` variant, carrying the results by
  path.
- At most one read runs. A request during one sets a flag that starts exactly
  one more when the first finishes. One read at a time keeps results in start
  order, so no start-time check is needed and a stale read never overwrites a
  newer one.
- The old list stays shown until the new one arrives.
- The UI never waits on a read: the main loop only receives the event.

## Layout and the rail (`src/ui.rs`)

- `Areas` gains `rail: Option<Rect>`. The rail is a bordered column 4 cells
  wide, left of the sidebar, as tall as the main area.
- Its 4 columns come out of the right side, so the sidebar widths stay as
  `layout` sets them today (`(w/5).clamp(22,30)` from 80 columns,
  `(w/4).clamp(16,20)` below).
- The rail shows only when the right side keeps at least 3 columns after
  giving 4, that is a right side of 7 or more (23 columns and up below 80).
  Otherwise there is no rail and the layout is exactly as without it,
  including at widths where the sidebar takes everything.
- One width-1 standard Unicode glyph per panel, no Nerd Font. The active panel
  is drawn reversed and bold with a `▌`-style marker beside it, so it is told
  apart without colour.
- The rail never takes keyboard focus.

## Keys and mouse

One principle governs input while the PRs/MRs panel is shown: a key or click
acts only if it means something for the PR/MR list. Anything that acts on a
worktree or on the hidden Claude session does nothing.

| Input | Worktrees panel | PRs/MRs panel |
|---|---|---|
| `1` / `2` | Worktrees / PRs/MRs | same |
| Click on a rail icon | switches to that panel | same |
| `j` `k`, arrows, `g` `G`, `Home` `End` in the list | as today | move the selection |
| `J` `K`, `Tab`, `BackTab` | next / previous repo | next / previous repo header |
| `r` | reload git | reread PRs/MRs and reload git (the worktree mark needs both) |
| `?`, `q`, `a` | as today | as today |
| Enter, `→` | as today | open the PR/MR in the browser (on a repo header, nothing) |
| Click on a PR/MR or repo row | as today | selects it |
| `w` `n` `d` `x` `o` `h` `l`, the focus key | as today | nothing |
| Session-scrolling keys: plain `PgUp`/`PgDn`, `⇧PgUp`/`⇧PgDn`, `⇧Home`/`⇧End` | scroll the Claude pane, as today | nothing |
| Wheel over the sidebar | nothing | nothing |

A ⌥ chord pressed in the sidebar acts exactly as its plain key does under the
principle. There is no ⌥ form for switching panels from a pane: ⌥P belongs to
Claude Code, and the PRs/MRs panel has no pane.

### Focus and the pane's mouse area

- `Focus::Pane` is valid only while a session is shown, and the PRs/MRs panel
  shows none. While it is shown `ensure_focus_valid` keeps focus on the
  sidebar, and `main.rs` leaves `pane_rect` unset, so no key and no click
  reaches a session, nothing is drawn for one, and `pane_size` stays the last
  one shown, so sessions keep their size. Only there is it kept: on the
  Worktrees panel it follows `pane_rect` as before, so a pane that is too small
  unsets it and a new session starts at 24x80.
- A rail click while the pane has focus moves focus to the sidebar when it
  switches to PRs/MRs. Mouse input works with either focus today, so the rail
  click has to be handled before the click-to-pane rule.
- Switching back to Worktrees restores `pane_rect` the next frame and the
  selection's session shows as before.

## PR/MR rows and details (`src/ui.rs`)

- The panel is framed and listed like the Worktrees panel: `panel(focused)`,
  the `▌` marker, a reversed highlight when focused, titled " PRs/MRs ".
- Repo header: the repo's name and, only when the repo has a list (the rows
  or "no open PRs"), the count of its PRs/MRs (0 for "no open PRs"). While
  loading, on the no-remote note and on a failure the header carries no count,
  so those states never look like an empty repo. Under it, one of:
  the rows; "loading…" (no result yet); "no open PRs"; the "no GitHub/GitLab
  remote" note; or the failure line. The note is the header item's second
  line, not a row of its own, so selection never stops on it; a click maps its
  line to the header it belongs to.
- A row: a draft mark (`✎`) when it is a draft, `#number` (GitHub) or `!iid`
  (GitLab), the title (cut to fit), and a mark (`⎇`) when a local worktree of
  that repo is on the PR/MR's source branch. Author, review state and the rest are in the details.
  The sign (`#` or `!`) is `Forge::sign`, which the details use too; the texts
  under a header ("loading…", "no GitHub/GitLab remote", "no open PRs") are
  `App::pr_note`'s, which the details use too.
  With no tracked repositories the panel says "No repositories / a add one" as
  the Worktrees panel does.
- The right side shows, for a selected PR/MR: the title, then `number`
  (`#n` or `!iid`), `state` (with ", draft" for a draft), `author`, `branch`
  (`source → target`), `review` (only when the forge gave one), `updated` and
  `url` as label/value rows, then the description under a "Description"
  heading, "(no description)" when it is empty. The key hints sit at the
  bottom: `⏎` (open in the browser) and `r` on a PR/MR, `r` alone on a repo
  header. On a repo header it shows the repo's name and `path`, then its
  `open` count, or "loading…", or the no-remote note, or the full failure
  line. Long lines wrap; a description too long for the room is cut with a
  "… n more lines" note, as the Worktrees details cut a prompt, by the
  same `render_details` helper.

## Opening in the browser

Enter on a PR/MR opens its URL with macOS `open`. The opener is a parameter
(a path, held in `App`, set to `open` in the real app), so tests give it a fake
script copied with `cp` and never launch a browser. The UI thread only
`spawn`s it (stdin and stdout null, stderr piped); a thread waits on it and
sends one `AppEvent::Opened` with the result. A failure to start it is one
status-bar line, as other failed launches are; so is a non-zero exit: the
opener's stderr cleaned with `git::one_line`, or "open exited with code N" when
it said nothing, or "open was stopped by a signal" when it has no exit code, as
the forge reader does.

## Docs and help

Every key, the rail and the env vars are in the README (the
key tables, the mouse section, the env var table, the install notes that `gh`
and `glab` are optional, and the ASCII screenshot), the in-app help (`KEYS`,
`LEGEND`) and `--help`.

## Tests

- Parsing: canned JSON from `gh` and `glab` in `forge.rs` tests, including a
  draft, a null reviewer, an empty list and unreadable output.
- Reader: fake `gh`/`glab` scripts made by `testutil::fake_script`, which
  writes and copies them with `cp` (a file this process wrote may still be
  open in a forked child and fail with ETXTBSY), and passed to `forge::read` as a path. Cases: success, non-zero exit with stderr,
  missing binary, a call past the deadline (a script that sleeps, with a short
  value for the reader's deadline parameter). No test sets an environment variable: it is
  `unsafe` in edition 2024 and races with parallel tests.
- `git.rs`: `remote_url` against a real repository in a temp dir, and the
  cleaner: `plain` as tested today, `one_line` dropping progress, a prefix
  and escapes, and `git::git` on a failing command losing `fatal: `.
- App: tests build an `App` with background reads off (as git reloads are off;
  the one exception is a test built like `git_app`, with reads on, that
  showing the panel, `r` on it and adding a repository each start a read) and
  feed it key events and the new `AppEvent`, covering the switch, the
  principle's keys (including that plain `PgUp` and the focus key reach no
  session), `1` bringing back the Worktrees panel with its selection
  unchanged, a queued second read, an unknown path
  ignored, focus leaving the pane on a rail click, Enter and `→` calling the
  fake opener (the test waits for the opener's `AppEvent::Opened` after each
  key), Enter on a repo header running nothing, a missing opener giving one
  status line, a failing opener giving its stderr line or its exit code, and
  untracking a repository keeping the PRs/MRs selection on the same PR/MR.
- UI: `TestBackend` tests of the rail (shown at 23 columns and up, hidden
  below, active marker present in a monochrome render), the panel's header
  states and rows, and the details. `layout_widths` gains the rail columns.

## Assumptions

Not handled by code, on purpose:

- `gh` and `glab` print JSON with the fields of their current versions (gh
  2.106, glab 1.133). A change of shape fails as one "could not read" line.
- With several remotes (a fork and its upstream), `gh` and `glab` resolve the
  project themselves from the directory. If `gh` asks for
  `gh repo set-default`, its stderr is the line shown.
- GitHub Enterprise and GitLab hosts without `github` or `gitlab` in the name
  are not recognised; such a repo shows the no-remote note.
- More than 50 open PRs/MRs in a repository: only the first 50 are listed
  (the reader's `-L 50` and `-P 50`).
- `open` exists: macOS only, as the README says.
