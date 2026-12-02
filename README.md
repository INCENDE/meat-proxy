# meat-proxy

A small terminal UI (built for [Ghostty](https://ghostty.org) on macOS) for a
worktree-based workflow with the [Claude Code](https://claude.com/claude-code) CLI.

```
╭ Worktrees ───────────────╮╭ Claude · add-dark-mode +2 ─────────────── working ╮
│ my-app (3)               ││ ✻ Adding a dark mode toggle…                      │
│   ◆◉ main                ││                                                   │
│▌  ●⠹ add-dark-mode +2    ││   Edit src/settings.tsx                           │
│   ○  fix-login-redirect  ││                                                   │
│ api-server (1)           ││ > _                                               │
│   ◆! main                ││                                                   │
╰──────────────────────────╯╰ ⌃\ sidebar ───────────────────────────────────────╯
```

- **Sidebar grouped by git repository**, listing every worktree of each repo.
- **New worktree from a prompt** (`n`): type what you want Claude to do. A short
  kebab-case name is generated from the prompt (via `claude -p --model haiku`,
  with a local fallback), a branch + worktree of that name is created off the
  repo's current `HEAD`, and Claude Code starts in it with your prompt.
- **Claude runs in the right pane**, next to the sidebar, which stays visible
  and navigable. Each worktree keeps its own Claude session running while you
  look at others. `Ctrl-\` moves the keyboard between the sidebar and Claude.
- **Enter** on a worktree focuses its Claude, or starts one there (`claude
  --continue` if it has a previous conversation); on a repository it opens
  Claude in its main worktree (the same session as the main worktree's row).
- The prompt is saved as the git branch description, so it shows in the details pane.
- Icons: `●` (yellow) has uncommitted changes, `○` is clean, `◆` is the main
  worktree, `✗` is prunable (its directory is gone; press `d` to clean it up).
  `+N` after a name is its number of changed files.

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
| `d`                    | remove worktree (asks first; branch is kept — `y` remove, or `f` discard & remove if it has changes; its Claude is stopped); on a repo: stop tracking it (asks first, nothing deleted) |
| `a`                    | add a repository by path                                 |
| `r`                    | refresh (git is also re-read in the background when you leave the pane and when a session exits) |
| `?`                    | help                                                     |
| `q`, `Ctrl-C`          | quit (asks first while Claude sessions run or a worktree is being created) |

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
| `Ctrl-\`        | back to the sidebar (Claude keeps running)                      |
| `Ctrl-Z`        | disabled (nothing in the pane could resume a suspended Claude)  |
| `Enter`         | once Claude has exited: restart it (`--continue`)               |
| `x`             | once Claude has exited: close the session                       |
| `Esc`, `Ctrl-C` | once Claude has exited: back to the sidebar                     |

`Ctrl-\` is free because Claude Code reserves it (it's the terminal's quit
signal); set `MEAT_PROXY_FOCUS_KEY` to use another key. `Shift-Enter` and
`Alt-Enter` reach Claude as a newline (ESC CR), and so does `\` before Enter.
`Ctrl-Enter` arrives as a plain Enter (the pane's terminal has no encoding for
it), so use `Ctrl-X Ctrl-S` for send-now. Pastes are bracketed and stripped of
escape characters.

Sessions live per worktree and keep running when you select something else.
The badge after a worktree's icon shows its session: a spinner while Claude is
printing, `!` when it rang for you (best effort: it depends on Claude's
notification setting), `◉` running, `◌` stopping, `✓` exited, `✗` failed or
was stopped. Quitting stops all sessions; `Enter` later resumes with
`--continue`. Claude's own copy (OSC 52) reaches your clipboard; the
terminal's mouse selection works too, but spans the sidebar.

## Configuration (env vars)

| Variable                  | Effect                                                                 |
| ------------------------- | ---------------------------------------------------------------------- |
| `MEAT_PROXY_LAUNCH=ghostty` | Enter opens a new Ghostty window instead of the pane (`open -na Ghostty`) |
| `MEAT_PROXY_FOCUS_KEY`    | the key that switches between sidebar and pane: `ctrl-\` (default), `ctrl-]` (hides Claude's open-artifact key), `ctrl-^`, or `f1`–`f12` |
| `MEAT_PROXY_NAMER=slug`   | skip the `claude -p` call; name worktrees with a local heuristic       |
| `MEAT_PROXY_WORKTREE_DIR` | put worktrees in `$DIR/<repo>/<name>` (default `<repo>/../<repo>.worktrees/<name>`) |
| `MEAT_PROXY_CLAUDE`       | path to the `claude` binary (also used for naming)                     |
