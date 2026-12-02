# meat-proxy

A small terminal UI (built for [Ghostty](https://ghostty.org) on macOS) for a
worktree-based workflow with the [Claude Code](https://claude.com/claude-code) CLI.

```
╭ Worktrees ───────────────╮┏ Claude · add-dark-mode +2 ━━━━━━━━━━━━━━━ working ┓
│ my-app (3)               │┃ ✻ Adding a dark mode toggle…                      ┃
│   ◇◉ main                │┃                                                   ┃
│▌  ●⠹ add-dark-mode +2    │┃   Edit src/settings.tsx                           ┃
│   ○  fix-login-redirect  │┃                                                   ┃
│ api-server (1)           │┃ > _                                               ┃
│   ◆! main                │┃                                                   ┃
╰──────────────────────────╯┗ ⌥H sidebar · ⌥J ⌥K switch · ⌥N new · ⌥? help ━━━━━┛
```

- **Sidebar grouped by git repository**, listing every worktree of each repo.
- **New worktree from a prompt** (`n`, or `⌥N` from anywhere, even while
  typing to Claude): type what you want Claude to do. A short kebab-case name is generated from the prompt (via `claude -p --model haiku`,
  with a local fallback), a branch + worktree of that name is created off the
  repo's current `HEAD`, and Claude Code starts in it with your prompt.
- **Claude runs in the right pane**, next to the sidebar, which stays visible
  and navigable. Each worktree keeps its own Claude session running while you
  look at others. `Ctrl-\` moves the keyboard between the sidebar and Claude,
  and holding `⌥` (Option) uses the sidebar's keys without leaving Claude:
  `⌥J`/`⌥K` switch to the next / previous worktree's Claude, `⌥N` starts a
  new one, `⌥?` lists the keys. The side that has the keyboard is drawn with a
  thick, coloured border.
- **Enter** on a worktree focuses its Claude, or starts one there (`claude
  --continue` if it has a previous conversation); on a repository it opens
  Claude in its main worktree (the same session as the main worktree's row).
- The prompt is saved as the git branch description, so it shows in the details pane.
- Icons: `●` (yellow) has uncommitted changes, `○` is clean; the main
  worktree is `◆` with changes and `◇` when clean (filled means changes, so
  it doesn't rest on colour). `⊘` is prunable: its folder is gone
  ("missing"; press `d` to clean it up, which only makes git forget it).
  `+N` after a name is its number of changed files. `✗` always means an
  error: after a repository's name, git couldn't read it (the details pane
  says why). The help (`?`) has a legend of these icons and the session
  badges below.
- Key hints (on panel borders, popups, the status bar and the details
  pane) show each key in bold and its action in plain text, so they stay
  readable on light as well as dark themes.

## Install

```sh
cargo install --path .
```

Requires `git` and the `claude` CLI on your `PATH`.

## Use

```sh
cd ~/code/my-app && meat-proxy     # tracks the repo you're in
meat-proxy ~/code/a ~/code/b       # or add repos explicitly
```

Tracked repos are remembered in `~/.config/meat-proxy/repos`.

### In the sidebar

| Key                    | Action                                                   |
| ---------------------- | -------------------------------------------------------- |
| `j`/`k`, ↑/↓           | move; the right side follows (Claude session, or details) |
| `J`/`K`, `Tab`/`S-Tab` | next / previous repository                               |
| `g`/`G`, Home/End      | first / last row                                         |
| `Enter`, `l`, →        | running session: focus it · exited: restart it · none: start Claude in the pane (or a Ghostty window, see `w`) |
| `Ctrl-\`               | focus the Claude pane (if the selection has a session)   |
| `n`                    | new worktree from a prompt (in the selected repo); its Claude always starts in the pane (also in window mode), and takes focus unless you've moved on or opened a popup meanwhile |
| `o`                    | open Claude in a new Ghostty window                      |
| `w`                    | toggle what Enter does: Claude in the pane vs. a new Ghostty window |
| `x`                    | stop the selection's Claude (asks first) · close it once exited |
| `d`                    | remove worktree (asks first; branch is kept — `y` remove, or `f` discard & remove if it has changes; its Claude is stopped); on a repo: untrack it, so it leaves the sidebar (asks first, nothing deleted) |
| `a`                    | add a repository by path                                 |
| `r`                    | refresh (git is also re-read in the background when you leave the pane and when a session exits) |
| `PgUp`/`PgDn`          | scroll the shown Claude session back / forward (see [Scrolling](#scrolling)) |
| `?`                    | help: the keys, the icons and how confirmations work; any key closes it, and an `⌥` command closes it and runs (on short screens it names the sections it left out) |
| `q`, `Ctrl-C`          | quit (asks first while Claude sessions run or a worktree is being created) |

**Confirmations** (stop Claude, remove a worktree, untrack a repository,
quit) name their keys on the popup's bottom border: `y` (or `f`, to discard
changes) confirms and any other key, `Enter` included, cancels; the status
bar then says what was kept. For 0.4 seconds after a popup opens its
confirming keys are ignored, so a `y` typed on to Claude right after an
accidental `⌥X` or `⌥D` doesn't answer it; the popup then says the key came
too soon, so press it again if you meant it. Git removes a worktree in the
background: the popup shows a spinner until it's done, and shows git's
reason if it refuses.

In the prompt and path inputs: `Ctrl-U` clear, `Ctrl-W` / `Alt-Backspace`
delete word, `Esc` cancel. In the prompt, `Shift-Enter` adds a newline (in
terminals with the kitty keyboard protocol, like Ghostty), as does `Alt-Enter`
(with Ghostty's `macos-option-as-alt`) or ending the line with `\` before
pressing Enter. Pasting is safe (pasted newlines stay in the prompt), and a
cancelled or failed prompt (or one open when you start to quit, then cancel)
is kept as a draft for the next `n`. Drafts live in memory only, so quitting
loses them.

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
meat-proxy reads each session's state from Claude's screen:

| Sidebar badge | Pane header   | Meaning                                                        |
| ------------- | ------------- | -------------------------------------------------------------- |
| spinner       | `working`     | Claude is working on a turn (it shows "esc to interrupt")      |
| `!`           | `needs you`   | Claude asks a question, such as a permission prompt (the badge also shows when it rang the bell) |
| `✓` (green)   | `done`        | Claude finished a turn while you were looking elsewhere        |
| `✗` (red)     | `error`       | the turn ended on an API error                                 |
| `◉`           | `ready` or `done` | Claude waits at its prompt                                 |
| `◌`           | `stopping…`   | Claude is stopping                                             |
| `■`           | `exited`      | Claude exited normally                                         |
| `✗` (red)     | `exited with code N`, `stopped (…)` | Claude exited with an error or was stopped from outside |

The `✓` and `✗` badges for a finished turn stay until you focus that
session. The status bar also tells you when a session in the background is
done, needs you or hits an error. A turn counts as finished once Claude's
screen has stopped showing it working for 0.8 seconds. Error detection looks
for "API Error" in the last lines of the screen, so it is best effort.
Quitting stops all sessions; `Enter` later resumes with
`--continue`. Claude's own copy (OSC 52) reaches your clipboard; the
`Shift`-drag (or `Option`-drag, depending on the terminal) still gives the
terminal's own selection, which spans the sidebar.

### Mouse

- **Drag in the Claude pane** to select text. Releasing the button copies it
  to your clipboard (through OSC 52, which Ghostty supports) and the status
  bar says how many characters were copied. Rows that Claude's output wrapped
  are joined, and trailing blanks are dropped. Drag past the top or bottom
  edge to scroll while you select.
- The selection stays highlighted until you click again, or type or paste
  into Claude.
- **Click in the pane** to focus it.
- **Click a sidebar row** to select it.
- **Turn the wheel** over the pane to scroll (see [Scrolling](#scrolling)).

### Scrolling

Each session keeps 10,000 lines of history. To scroll the Claude pane:

- Turn the mouse wheel over the pane.
- In the pane, press `Shift-PgUp` / `Shift-PgDn`. `Shift-Home` goes to the
  oldest line and `Shift-End` back to the live screen.
- In the sidebar, press `PgUp` / `PgDn`.

While scrolled back, a scrollbar shows on the pane's right edge and the
bottom border shows how many lines back you are. Typing or pasting into
Claude returns to the live screen.

### Option keys

Holding `⌥` with a sidebar key does what the key does in the sidebar, from
anywhere, so you can drive meat-proxy without leaving Claude:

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
| `⌥Q`                 | quit (asks first while Claude sessions run)                  |

A popup opened from the pane (the prompt, help, a confirmation) gives the
keyboard back to Claude when it closes. An `⌥` command typed while the help
is open closes it and runs, so `⌥?` then `⌥J` still switches worktree. A new worktree's Claude takes over
once it's ready, unless you've typed to the old one meanwhile.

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
