# meat-proxy

A small terminal UI (built for [Ghostty](https://ghostty.org) on macOS) for a
worktree-based workflow with the [Claude Code](https://claude.com/claude-code) CLI.

```
╭─────╮╭ Worktrees ─────────╮┏ add-dark-mode +2 · Dark mode toggle ━ ⠹ working ┓
│▌●━━ ││  my-app (3)        │┃ ✻ Adding a dark mode toggle…                    ┃
│▌●━━ ││  ◉ main            │┃                                                 ┃
│     ││▌ ⠹ add-dark-mo… +2 │┃   Edit src/settings.tsx                         ┃
│ ━━► ││  ○ fix-login-redi… │┃                                                 ┃
│ ◄━━ ││  api-server (1)    │┃ > _                                             ┃
│     ││  ! main +1         │┃                                                 ┃
│     ││                    │┃                                                 ┃
╰─────╯╰────────────────────╯┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛
                                                                        ⌥? help
```

- **Sidebar grouped by git repository**, listing every worktree of each repo.
- **A PRs/MRs panel** beside the Worktrees one, picked on the rail left of
  the sidebar (a list for Worktrees, arrows for PRs/MRs; `1` and `2`
  switch): the open GitHub PRs and GitLab MRs of every tracked repository,
  read with `gh` and `glab`. `Enter` opens one in the browser and `r` reads
  them again; while it's shown, a mark beside the Worktrees icon says a
  hidden Claude needs you, hit an error or is done. See [The PRs/MRs panel](#the-prsmrs-panel).
- **New worktree from a prompt** (`n`, or `⌥N` from anywhere but the PRs/MRs
  panel, even while typing to Claude): type what you want Claude to do. A
  short kebab-case name is generated from the prompt (via
  `claude -p --model haiku`, with a local fallback), a branch + worktree of
  that name is created off the repo's current `HEAD`, and Claude Code starts
  in it with your prompt.
- **Claude runs in the right pane**, next to the sidebar, which stays visible
  and navigable. Each worktree keeps its own Claude session running while you
  look at others. `Ctrl-\` moves the keyboard between the sidebar and Claude,
  and holding `⌥` (Option) uses the sidebar's keys without leaving Claude:
  `⌥J`/`⌥K` switch to the next / previous worktree's Claude, `⌥N` starts a
  new one, `⌥?` lists the keys. The side that has the keyboard is drawn with a
  thick, coloured border.
- **Enter** on a worktree focuses its Claude, or starts one there
  (`claude --continue` if it has a previous conversation); on a repository it
  opens Claude in its main worktree (the same session as the main worktree's
  row).
- The prompt is saved as the git branch description, so it shows in the
  details pane.
- Icons: `●` (yellow) has uncommitted changes, `○` is clean; the main worktree
  is `◆` with changes and `◇` when clean (filled means changes, so it doesn't
  rest on colour). `⊘` is prunable: its folder is gone ("missing"; press `d`
  to clean it up, which makes git forget it, and a detached one's commits that
  no branch holds). `+N` after a name is its number of changes (changed files,
  and untracked folders counted once, as `git status` lists them). `✗` always
  means an error: after a repository's name, git couldn't read it (the details
  pane says why). A worktree with a Claude session shows that session's badge
  (below) in place of these icons, so each row has one icon. The help (`?`)
  has a legend of the icons and badges.
- The Claude pane is kept minimal: no key hints on its border, just the
  help key (`?`, or `⌥?` from the pane) in the status bar. Its header names
  the worktree and its changed files, then its branch if that differs and
  the topic Claude gives its window (each left out whole when there's no
  room), and on the right the session's state. Once Claude exits, the
  pane's last line names its keys (`⏎` restart, `x` close); if Claude
  cleared its screen on the way out, the empty pane says it exited, with
  those keys, in its middle.
- Status-bar messages fade after 6 seconds, so an old one doesn't read as
  news. Errors (`✗`) stay until something replaces them, you press a key
  in the sidebar, or you restart the session they're about. One about a
  panel's rows (`Select a PR/MR to open it`, `No Claude session here`) goes
  when the other panel shows.
- The details pane puts its facts first: on a short screen its key hints
  (all in `?`) make way for them, then the blank lines between paragraphs
  where that lets everything fit; what still doesn't is cut with a note on
  the last row. On a narrow one a value goes under its label, a hint with a
  word too wide for its line is left out, and under 10 columns inside the
  pane is left empty.
- Key hints (on popups, the status bar and the details pane) show each key
  in bold and its action in plain text, so they stay readable on light as
  well as dark themes.

## Install

```sh
cargo install --path .
```

Requires `git` and the `claude` CLI on your `PATH`. The PRs/MRs panel also
needs `gh` (GitHub) or `glab` (GitLab), logged in; without them it says so per
repository and the rest works.

## Use

```sh
cd ~/code/my-app && meat-proxy     # tracks the repo you're in
meat-proxy ~/code/a ~/code/b       # or add repos explicitly
```

Tracked repos are remembered in `~/.config/meat-proxy/repos`.

### In the sidebar

| Key                    | Action                                                   |
| ---------------------- | -------------------------------------------------------- |
| `1`/`2`                | show the Worktrees / PRs/MRs panel (a click on its rail icon does the same) |
| `j`/`k`, ↑/↓           | move; the right side follows (Claude session, or details) |
| `J`/`K`, `Tab`/`S-Tab` | next / previous repository                               |
| `g`/`G`, Home/End      | first / last row                                         |
| `Enter`, `l`, →        | running session: focus it · exited: restart it · none: start Claude in the pane (or a Ghostty window, see `w`). On the PRs/MRs panel, `Enter`, `l` and → open the selected PR/MR in the browser (macOS `open`; the status bar says so, or why it failed; on a header they say to select a PR/MR, and with no repositories to add one) |
| `Ctrl-\`               | focus the Claude pane (if the selection has a session)   |
| `n`                    | new worktree from a prompt (in the selected repo); its Claude always starts in the pane (also in window mode), and takes focus unless you've moved on meanwhile (the PRs/MRs panel shown included: the status bar then says to press `1`) or have a popup open when it's ready |
| `o`                    | open Claude in a new Ghostty window                      |
| `w`                    | toggle what Enter does: Claude in the pane vs. a new Ghostty window |
| `x`                    | stop the selection's Claude (asks first) · close it once exited |
| `d`                    | remove worktree (asks first; branch is kept; `y` remove, or only `f` (discard & remove) if it has changes, is detached on commits no branch holds, or is locked, when `y` says why; after `y` is refused `f` forces it; its Claude is stopped); on a repo: untrack it, so it leaves the sidebar (asks first, nothing deleted) |
| `a`                    | add a repository by path (`Tab` completes folder names)  |
| `r`                    | refresh (on the PRs/MRs panel it re-reads PRs/MRs too; git is also re-read in the background when you leave the pane, when a Claude turn finishes, when a session exits, and when a remove popup opens or git refuses its removal; a remove popup whose worktree changes meanwhile says so and waits 0.4 s again before taking `y`/`f`. A worktree removed outside meat-proxy leaves the sidebar on the next read and its Claude is stopped; so is one moved with `git worktree move`, as Claude keeps its folder's old path: ⏎ starts a new one in the moved worktree) |
| `PgUp`/`PgDn`, `Shift-Home`/`Shift-End` | scroll the shown Claude session back / forward a page, or to the oldest line / back to the live screen (see [Scrolling](#scrolling)); on the PRs/MRs panel, the details, to their top / end |
| `?`                    | help: the shown panel's keys first, then the others in the order Worktrees, Claude pane, PRs/MRs, then the icons and how confirmations work (on a narrow screen each key goes over its description); any key closes it, and an `⌥` command closes it and runs. On a short screen it scrolls: `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `g`/`G` and the wheel move it, and other keys close it |
| `q`, `Ctrl-C`          | quit (asks first while Claude sessions run, a worktree is being created or a prompt draft is kept); in a popup or prompt `Ctrl-C` backs out, as `Esc` does |

**Confirmations** (stop Claude, remove a worktree, untrack a repository, quit)
name their keys on the popup's bottom border: `y` (or `f`, to discard changes
or commits on no branch; `q` again, to quit) confirms and any other key,
`Enter` or one held with `⌥` or `Ctrl` included, cancels; the status bar then
says what was kept. For 0.4 seconds after a popup opens its confirming keys
are ignored, so a `y` typed on to Claude right after an accidental `⌥X` or
`⌥D` doesn't answer it; the popup then says the key came too soon, so press it
again if you meant it. On a popup where only `f` confirms, `y` doesn't
cancel: it says why. Git removes a worktree in the background: the popup
shows a spinner until it's done, and shows git's reason if it refuses. Once
it's removed, the selection moves to a neighbouring worktree of the same
repository. A popup sits above the status bar and grows downward when a key
adds a line, so its question stays put. Its question comes first. On a
short screen it gives up the worktree's path, its blank lines and then that
the branch is kept, never the question, what would be lost or what a key
did; then its margin and padding, so lines wrap less. Only where even that
doesn't fit does it cut what comes between its question and what a key did,
ending the cut with `…`. Lines after a mark (`⚠`, `✗`, `⏸`) wrap under the
text, not the mark. On a narrow screen its keys are said shorter, `esc
cancel` stands for the other keys where `y` has no room, and narrower still
the keys go without their words (`y stop · esc`).

In the prompt and path inputs: the arrows, `Home` / `End` (or `Ctrl-A` /
`Ctrl-E`) move the cursor and edits happen there, `Ctrl-U` clear, `Ctrl-W` /
`Alt-Backspace` delete the word before the cursor, `Esc` cancel. In the
repository path, `Tab` completes a folder name as a shell does; when several
folders match, they're listed under it (on a short screen as many as fit,
then how many more). An input grows with what it holds up to the screen's
height; short of rows, it gives up the blank line under its label first. In
the prompt, `Shift-Enter` adds a newline (in terminals with the kitty
keyboard protocol, like Ghostty), as does `Alt-Enter` (with Ghostty's
`macos-option-as-alt`) or ending the line with `\` before pressing Enter.
Pasting is safe (pasted newlines stay in the prompt), and a cancelled (`Esc`
or `Ctrl-C`) or failed prompt is kept as a draft for the next `n`. Drafts
live in memory only, so quitting with one asks first.

### The PRs/MRs panel

The rail left of the sidebar has one icon per panel, a list (`●━━`) for
Worktrees and arrows both ways (`━━►` over `◄━━`) for PRs/MRs, each 3
columns by 2 rows so it reads at a glance: a terminal draws all text at one
size, so a single glyph would be no bigger than a letter. In a terminal
that draws text at twice the size ([kitty's text sizing
protocol](https://sw.kovidgoyal.net/kitty/text-sizing-protocol/), as in
kitty; Ghostty doesn't yet), they are `≡` and `⇄` at that size instead. On a
screen too short for them, they are `≡` and `⇄` a row each. The shown one
is marked `▌` and drawn reversed, so it doesn't rest on colour. The
Worktrees panel behaves as ever while it's shown, and keeps its selection
while the other is. The rail takes 7 columns from the right side, and is
left out when that would leave the right side under 3 columns (a terminal
under 26 columns wide).

- **News from the hidden sessions.** While the PRs/MRs panel is shown, the
  most pressing of the sessions' `!`, `✗` and `✓` badges, in that order,
  shows beside the Worktrees icon for as long as that badge would show on
  the Worktrees panel (see the badges under [In the Claude
  pane](#in-the-claude-pane)).
- **The list** has the open GitHub PRs (read with `gh`) and GitLab MRs (read
  with `glab`) of every tracked repository, up to 50 each (`(50+)` for more),
  under a header with their count. The forge is picked by the host of the
  repo's `origin`, one naming `github` or `gitlab`; GitHub Enterprise or
  GitLab hosts without those words get the no-remote note. A row shows `✎`
  for a draft, `#number` (GitHub) or `!iid` (GitLab), the title without the
  forge's `Draft:`-style prefix, and `⎇` when a worktree is on its branch
  (never for a PR from a fork, whose branch only shares a name). The panel
  has no Claude pane, so its sidebar is wider: two fifths of the terminal, up
  to 60 columns, and what the details leave past 94 (about 90 columns of
  text, as longer lines are hard to read). The `⎇` marks line up just after
  the longest title.
- **Reading.** PRs/MRs are read in the background when the panel is shown
  and on `r` there, never on a timer, each repository on its own so a slow
  one holds back no other. A first read shows a spinner and `reading…` under
  the header; a later one keeps the old list, with a spinner in place of its count
  (a long name is cut to leave it room either way, so it doesn't jump),
  until the new one arrives. After `r` the status bar says `Reading PRs/MRs…`
  until all are in (a second `r` meanwhile included, and back once a message
  shown meanwhile fades), then `PRs/MRs read`, with `· 1 repository failed`
  when some couldn't be read. A selected PR/MR that is no longer open gives
  the selection to the one now in its place in the same repository, or to
  its header.
- **Failures.** A repository that can't be read (the CLI missing or not
  logged in, a network error, `gh` or `glab` not answering within 30 s, no
  GitHub/GitLab remote) says so in one line under its header, marked `✗`,
  without the CLI's own `ERROR` or `X` mark. With several remotes, `gh` and
  `glab` pick the project themselves; if `gh` asks for `gh repo set-default`,
  its words are the line.
- **Details.** The right side shows the selected PR/MR: title, number, state
  (`open` or `draft`), author, branches (a fork's as `owner:branch` on
  GitHub, `branch (fork)` on GitLab), GitHub's review decision or GitLab's
  merge status in plain words (`approved`, `required`, `CI must pass`,
  `unresolved threads`...), when it was updated (`3 hours ago`, then the
  local time), the URL (cut in the middle when long, so its end shows) and
  the description. On a repository header they show its name (wrapped when
  long, as a title is) and, beside `open`, what the read found: the count,
  `none`, the `✗` failure line or the note the list has under it, after a
  spinner on a first read and followed by one on a later read. A value too long for its line beside its label goes under
  the label where it fits whole there; one too long for both is cut beside
  the label, or under it where beside would give it under 16 columns
  (a branch keeps ` → target` whole, cutting its source);
  `updated` leaves out the local time before it goes under or is cut. A
  word too long for a line, such as a long name or URL, is broken after a
  `-`, `/` or the like where it can.
  Another PR/MR's details, and the scrolled one's when you come back to it,
  start at their top.
- **Scrolling.** `PgUp`/`PgDn`, `Shift-Home`/`Shift-End` and the wheel scroll
  the details; dim lines at their top and bottom say how many lines are above
  and below, naming the key in bold, and a page down starts with the line the
  bottom one covered. A note that would sit under a heading or a label
  whose text it cuts covers that too, so none is left alone. A
  jump to a repository's header (`2`, `J`/`K`, `g`/`G`, adding the
  repository, a read), or a resize while it is selected, scrolls the list so
  that as many of its PRs/MRs as fit show under it.
- **Keys.** Only the keys that mean something for the list act: `j`/`k`,
  `J`/`K`, `g`/`G`, `↑`/`↓`, `Tab`/`S-Tab`, `Home`/`End`, `1`/`2`, `r`, `a`,
  `?`, `q`, `Enter`/`l`/`→` and the scrolling keys, and a `⌥` chord pressed
  there acts as its plain key. `w`, `n`, `d`, `x`, `o`, `h` and the focus
  key do nothing, as they would act on a worktree or on the Claude session
  the panel hides; all but `h` say in the status bar that they are
  Worktrees keys: press `1`, which goes once the Worktrees panel shows.
- **The status bar** names `1 Worktrees`, the way back, beside `? help`,
  unless its message already says to press `1` (a Worktrees key's, or that
  Claude started in a new worktree); a long message takes their room, the way
  back first. Once the Worktrees panel shows, such a message goes, or keeps
  only what is left to do (`select it and press ⏎`).
- **Small screens.** On a short screen the key hints under the details make
  way for them (they are in `?`). Details show only where they keep 24
  columns and the list beside them 24 too (from 52 columns wide); otherwise
  the list takes their columns, so it stays readable. The Worktrees panel
  keeps its right side, where Claude's pane says when it is too small. A
  status message too long for the bar keeps the key it asks you to press.
- **Forge text** is shown as plain text: escape sequences and bidi controls
  are dropped, and so is what terminals draw wider or narrower than the app
  counts it, which would shift the rest of the row or leave old text in it:
  the variation selectors U+FE0E and U+FE0F (`♻️` shows as `♻`, `👍︎` as
  `👍`), and in an emoji sequence joined with U+200D that the app counts wider
  than its first emoji, all but that emoji (`🏳️‍🌈` shows as `🏳`, `❤️‍🔥` as
  `❤`; `👨‍💻` stays whole). In a one-line field (a title, an author, a branch,
  the URL) each run of tabs, line breaks and spaces becomes one space, with
  none at either end.

### In the Claude pane

Every key goes to Claude (including `Ctrl-C`, `Esc`, `Shift-Tab`, `Ctrl-R`,
`Ctrl-O`, `Ctrl-]` and the `Ctrl-X` chords), except:

| Key             | Action                                                          |
| --------------- | --------------------------------------------------------------- |
| `Ctrl-\`, `⌥H`  | back to the sidebar (Claude keeps running)                      |
| `⌥` + a sidebar key | that key's sidebar action, for `j k J K g G l n x d a r ? q` (see [Option keys](#option-keys)) |
| `Ctrl-Z`        | disabled (nothing in the pane could resume a suspended Claude)  |
| `Enter`         | once Claude has exited: restart it (`--continue`)               |
| `x`             | once Claude has exited: close the session                       |
| `Esc`, `Ctrl-C` | once Claude has exited: back to the sidebar                     |
| `Shift-PgUp`/`Shift-PgDn` | scroll back / forward a page (see [Scrolling](#scrolling)) |
| `Shift-Home`/`Shift-End`  | scroll to the oldest line / back to the live screen        |

`Ctrl-\` is free because Claude Code reserves it (it's the terminal's quit
signal); set `MEAT_PROXY_FOCUS_KEY` to use another key. `Shift-Enter` and
`Alt-Enter` reach Claude as a newline (ESC CR), and so does `\` before Enter.
`Ctrl-Enter` arrives as a plain Enter (the pane's terminal has no encoding for
it), so use `Ctrl-X Ctrl-S` for send-now. Pastes are bracketed and stripped of
escape characters.

Sessions live per worktree and keep running when you select something else.
meat-proxy learns each session's state from Claude Code hooks it adds to the
session, with Claude's screen as the fallback (see [How statuses are
read](#how-statuses-are-read)):

| Sidebar badge | Pane header   | Meaning                                                        |
| ------------- | ------------- | -------------------------------------------------------------- |
| spinner       | `⠹ working`   | Claude is working on a turn (it shows "esc to interrupt")      |
| `!`           | `! needs you` | Claude asks a question, such as a permission prompt or whether to trust a new repository's folder (the badge also shows when it rang the bell) |
| `✓` (green)   | `✓ done`      | Claude finished a turn while you were looking elsewhere        |
| `✗` (red)     | `✗ error`     | the turn ended on an API error                                 |
| `◉` (green)   | `◉ ready`, or a seen `✓ done` / `✗ error` | Claude waits at its prompt                     |
| `◌`           | `◌ stopping…` | Claude is stopping                                             |
| `■`           | `■ exited`    | Claude exited normally                                         |
| `✗` (red)     | `✗ exited with code N`, `✗ stopped (…)` | Claude exited with an error or was stopped from outside |

The `✓` and `✗` badges for a finished turn stay until you focus that
session, and an exited session's `✗` until you close or restart it. The
PRs/MRs panel hides the badges and shows their news on its rail (see
[The PRs/MRs panel](#the-prsmrs-panel)). The status bar also tells you when
a session in the background is done, needs you or hits an error, and a
desktop notification can too (see [Notifications](#notifications)). With
hooks, "done" and "error" show the moment Claude ends the turn, and they are
exact. Without hooks, a turn counts as finished once Claude's screen has
stopped showing it working for 0.8 seconds, and an error is found by looking
for "API Error" in the last lines of the screen, so both are best effort.
Turns Claude starts by itself (scheduled wake-ups, loops, prompts the system
adds) count as turns too, so a session can turn working and then done, and
notify you, without you typing anything.
Quitting stops all sessions; `Enter` later resumes with
`--continue`. Claude's own copy (OSC 52) reaches your clipboard; the
`Shift`-drag (or `Option`-drag, depending on the terminal) still gives the
terminal's own selection, which spans the sidebar.

### How statuses are read

Each pane session is started as `claude --settings '<json>'`, which adds a few
hooks for that session only. Your own settings files and the repo's are not
touched, and your own hooks still run. Claude's `/hooks` menu shows these as
coming from the command line. Each hook runs `meat-proxy --hook …`, which
sends one line to a private socket in `$TMPDIR` and prints nothing. Quitting
removes the socket's folder; closing the terminal window leaves it behind
until meat-proxy next starts, which clears out folders left by earlier runs.

With the hooks working:

- A turn starts when Claude receives a prompt, and ends at once when Claude
  finishes it (done) or stops on an API error (error). Errors in a subagent
  don't end the turn, and "API Error" text on the screen is ignored.
- "Needs you" comes from a permission request, from Claude's multiple-choice
  questions, or from an MCP server asking for input. A question seen on the
  screen also counts at once. It lasts until you answer: `Esc`, `Enter`, a
  digit, `Ctrl-C` or a paste, then 0.8 seconds without the question (moving
  through the choices with the arrows doesn't count). If Claude starts its
  working spinner again more than 0.3 seconds after a permission request
  (another hook allowed it, or you answered first), "needs you" is dropped.
- The screen still covers what hooks don't report: working again after you
  answer (0.8 seconds of spinner), a question you cancel with `Esc`, an
  `Esc` interrupt (0.8 seconds each), and work with no prompt, such as
  compaction (0.8 seconds). If a turn ends without its hook and without a
  key from you, the screen decides after 3 seconds.
- If the screen doesn't agree with a hook's "working" or "done" within 3
  seconds, the screen wins.
- When hooks are working, a turn that only the screen shows starts after 0.8
  seconds rather than at once.

Statuses come from the screen alone, as described above, in these cases:
probably a folder Claude doesn't trust yet (not checked); `disableAllHooks` in
your own settings, the project's (`.claude/settings.json`) or managed
settings; managed settings that allow only managed hooks;
`MEAT_PROXY_HOOKS=off`; and sessions opened in a Ghostty window, which
meat-proxy doesn't track at all. If an older Claude version complains about
the settings, set `MEAT_PROXY_HOOKS=off`.

### Notifications

meat-proxy sends a desktop notification when a session you aren't looking at
(or any session, while the terminal window is in the background) finishes a
turn, needs you, or hits an error. "Done" waits until Claude is really back at
its prompt. Switching to a session cancels its pending notification.

In Ghostty these become macOS notifications: macOS must allow Ghostty to send
notifications, and Ghostty's `desktop-notifications` setting must be on (it
is by default). They are sent as OSC 777 (OSC 9 in iTerm2), which doesn't get
through tmux. Set `MEAT_PROXY_NOTIFY=off` to turn them off.

### Mouse

- **Drag in the Claude pane** to select text. Releasing the button copies it
  to your clipboard (through OSC 52, which Ghostty supports) and the status
  bar says how many characters were copied. Rows that Claude's output wrapped
  are joined, and trailing blanks are dropped. Drag past the top or bottom
  edge to scroll while you select.
- The selection stays highlighted until you click again, or type or paste
  into Claude.
- **Click in the pane** to focus it.
- **Click a sidebar row** to select it, on either panel.
- **Click a rail icon** to show that panel; from the pane, a click on the
  PRs/MRs icon moves the keyboard to the sidebar, as that panel has no pane.
- **Turn the wheel** over the pane to scroll (see [Scrolling](#scrolling)).
  On the PRs/MRs panel the wheel over the list moves its selection 3 rows at
  a time, stopping at either end, and over the details scrolls them; over the
  Worktrees list it does nothing.

Claude Code's fullscreen renderer (`/tui fullscreen`, or `"tui": "fullscreen"`
in Claude's settings) reads the mouse itself. While it does, the pane passes
the mouse on to Claude, as a terminal of its own would: the wheel scrolls
Claude's transcript, a drag selects text with Claude's own selection (Claude
copies it and says how much), and clicks reach what Claude makes clickable,
such as "Jump to bottom". A drag that leaves the pane still belongs to Claude
until you release the button. Clicking the pane still gives it the keyboard.

### Scrolling

With Claude Code's classic renderer, each session keeps 10,000 lines of
history. To scroll the Claude pane:

- Turn the mouse wheel over the pane.
- In the pane, press `Shift-PgUp` / `Shift-PgDn`. `Shift-Home` goes to the
  oldest line and `Shift-End` back to the live screen.
- In the sidebar, press `PgUp` / `PgDn`, and `Shift-Home` / `Shift-End`.

While scrolled back, a scrollbar shows on the pane's right edge and the
header shows how many lines back you are. Typing or pasting into
Claude returns to the live screen.

Claude Code's fullscreen renderer keeps the transcript itself, so there is
no history in the pane. The same keys and the wheel then scroll Claude's
own view: `Shift-PgUp` / `Shift-PgDn` (and `PgUp` / `PgDn` in the sidebar)
reach Claude as `PgUp` / `PgDn`, and `Shift-Home` / `Shift-End` as
`Ctrl-Home` / `Ctrl-End`.

### Option keys

Holding `⌥` with a sidebar key does what the key does in the sidebar, from
anywhere (on the PRs/MRs panel, see [its keys](#the-prsmrs-panel)), so you
can drive meat-proxy without leaving Claude:

| Key                  | Action                                                       |
| -------------------- | ------------------------------------------------------------ |
| `⌥J` / `⌥K`          | next / previous worktree; the keyboard stays with Claude if that one has a session, else goes to the sidebar |
| `⌥⇧J` / `⌥⇧K`        | next / previous repository                                   |
| `⌥G` / `⌥⇧G`         | first / last row                                             |
| `⌥H`                 | back to the sidebar                                          |
| `⌥L`                 | focus the selection's Claude, or start one                   |
| `⌥N`                 | new worktree from a prompt, in this worktree's repo          |
| `⌥X`                 | stop this Claude (asks first) · close it once exited         |
| `⌥D`                 | remove this worktree (asks first)                            |
| `⌥A` / `⌥R`          | add a repository / refresh                                   |
| `⌥?`                 | help                                                         |
| `⌥Q`                 | quit (asks first if it would stop or lose something)         |

A popup opened from the pane (the prompt, help, a confirmation) gives the
keyboard back to Claude when it closes. An `⌥` command typed while the help is
open closes it and runs, so `⌥?` then `⌥J` still switches worktree. A new
worktree's Claude takes over once it's ready, unless you've typed to the old
one meanwhile.

**What this takes from Claude.** Claude Code (2.1.333) uses these `⌥` keys:
`⌥B` `⌥F` (word left / right), `⌥D` (delete word forward), `⌥Y` (paste an
earlier cut), `⌥⌫`, `⌥←` `⌥→`, `⌥↑` `⌥↓`, `⌥Enter` (newline), `⌥O` (fast
mode), `⌥P` (model picker), `⌥T` (thinking) and `⌥W` (workflow keyword).
Only `⌥D` is taken by meat-proxy; all the others still reach Claude, which is
why `o` and `w` have no `⌥` form. (Giving up the prompt-editing ones, `⌥B`
`⌥F` `⌥D` `⌥Y` `⌥⌫` `⌥←` `⌥→`, is fine if more keys are needed later.)

**Terminal setup.** On macOS, Option types characters (`⌥N` is the `˜` dead
key) unless the terminal sends it as Alt. In Ghostty set
`macos-option-as-alt = left` (or `true`) in its config; `left` keeps the
right Option key for typing characters such as `é` or, on some layouts, `@`.
Without it the `⌥` keys do nothing, and `Ctrl-\` and the sidebar keys are
the way around. In terminals without the kitty keyboard protocol (Ghostty
has it), `Esc` quickly followed by a letter reads as `⌥` + that letter.

## Configuration (env vars)

| Variable                  | Effect                                                                 |
| ------------------------- | ---------------------------------------------------------------------- |
| `MEAT_PROXY_LAUNCH=ghostty` | Enter opens a new Ghostty window instead of the pane (`open -na Ghostty`) |
| `MEAT_PROXY_FOCUS_KEY`    | the key that switches between sidebar and pane: `ctrl-\` (default), `ctrl-]` (hides Claude's open-artifact key), `ctrl-^`, or `f1`–`f12` |
| `MEAT_PROXY_NAMER=slug`   | skip the `claude -p` call; name worktrees with a local heuristic       |
| `MEAT_PROXY_WORKTREE_DIR` | put worktrees in `$DIR/<repo>/<name>` (default `<repo>/../<repo>.worktrees/<name>`) |
| `MEAT_PROXY_CLAUDE`       | path to the `claude` binary (also used for naming)                     |
| `MEAT_PROXY_GH`           | path to the `gh` binary that reads GitHub PRs (default `gh`)           |
| `MEAT_PROXY_GLAB`         | path to the `glab` binary that reads GitLab MRs (default `glab`)       |
| `MEAT_PROXY_NOTIFY`       | desktop notifications: `auto` (default: OSC 9 in iTerm2, OSC 777 elsewhere), `off`, `osc777`, `osc9` or `bell` (a plain bell) |
| `MEAT_PROXY_HOOKS=off`    | don't add hooks to Claude sessions; read their state from the screen only (`off`, `0` or `none`; default `on`) |
