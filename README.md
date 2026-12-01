# meat-proxy

A small terminal UI (built for [Ghostty](https://ghostty.org) on macOS) for a
worktree-based workflow with the [Claude Code](https://claude.com/claude-code) CLI.

```
╭ Worktrees ─────────────────╮╭ Details ──────────────────────────────────╮
│ my-app (3)                 ││ add-dark-mode                             │
│   ◆ main                   ││                                           │
│▌  ● add-dark-mode +2       ││ branch    add-dark-mode                   │
│   ○ fix-login-redirect     ││ path      …p.worktrees/add-dark-mode      │
│ api-server (1)             ││ status    2 changed file(s)               │
│   ◆ main                   ││                                           │
│                            ││ Prompt                                    │
│                            ││ Add a dark mode toggle to settings        │
╰────────────────────────────╯╰───────────────────────────────────────────╯
```

- **Sidebar grouped by git repository**, listing every worktree of each repo.
- **New worktree from a prompt** (`n`): type what you want Claude to do. A short
  kebab-case name is generated from the prompt (via `claude -p --model haiku`,
  with a local fallback), a branch + worktree of that name is created off the
  repo's current `HEAD`, and Claude Code starts in it with your prompt.
- **Enter** on a worktree reopens Claude there (`claude --continue` if it has a
  previous conversation); on a repository it opens Claude in its main worktree.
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

| Key            | Action                                                   |
| -------------- | -------------------------------------------------------- |
| `j`/`k`, ↑/↓   | move                                                     |
| `J`/`K`, `Tab`/`S-Tab` | next / previous repository                       |
| `g`/`G`        | first / last row                                         |
| `n`            | new worktree from a prompt (in the selected repo)        |
| `Enter`        | run Claude in the selected worktree (or a repo's main worktree) |
| `o`            | open Claude in a new Ghostty window                      |
| `w`            | toggle default: Claude inline vs. new Ghostty window     |
| `d`            | remove worktree (asks first; branch is kept — `y` remove, or `f` discard & remove if it has changes); on a repo: stop tracking it (asks first, nothing deleted) |
| `a`            | add a repository by path                                 |
| `r`            | refresh                                                  |
| `?`            | help                                                     |
| `q`, `Ctrl-C`  | quit (while a worktree is being created, press `q` twice) |

In the prompt and path inputs: `Ctrl-U` clear, `Ctrl-W` / `Alt-Backspace`
delete word, `Esc` cancel. In the prompt, `Shift-Enter` adds a newline (in
terminals with the kitty keyboard protocol, like Ghostty), as does `Alt-Enter`
(with Ghostty's `macos-option-as-alt`) or ending the line with `\` before
pressing Enter. Pasting is safe (pasted newlines stay in the prompt), and a
cancelled or failed prompt is kept as a draft for the next `n`.

By default Claude runs **inline**: the TUI steps aside, Claude takes over the
terminal, and when you exit Claude you're back in the sidebar. If Claude exits
with an error, its output stays on screen until you press Enter (or Esc).

## Configuration (env vars)

| Variable                  | Effect                                                                 |
| ------------------------- | ---------------------------------------------------------------------- |
| `MEAT_PROXY_LAUNCH=ghostty` | open Claude in a new Ghostty window by default (`open -na Ghostty`)  |
| `MEAT_PROXY_NAMER=slug`   | skip the `claude -p` call; name worktrees with a local heuristic       |
| `MEAT_PROXY_WORKTREE_DIR` | put worktrees in `$DIR/<repo>/<name>` (default `<repo>/../<repo>.worktrees/<name>`) |
| `MEAT_PROXY_CLAUDE`       | path to the `claude` binary (also used for naming)                     |
