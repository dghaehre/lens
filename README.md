# lens

A fast terminal diff viewer and code review TUI, written in Rust.

[![GitHub Releases](https://img.shields.io/github/downloads/dghaehre/lens/total?label=dowloads%20%40releases)](https://github.com/jnsahaj/lens/releases)
![GitHub License](https://img.shields.io/github/license/dghaehre/lens)
![Crates.io Size](https://img.shields.io/crates/size/lens)

Review your working tree against any ref side-by-side without leaving your terminal. Ships as a single static Rust binary and stays snappy on multi-thousand-line diffs.

- Side-by-side diff viewer with tree-sitter syntax highlighting, including SQL
- Annotate selections, hunks, or whole files
- Watch mode and stacked-commit review
- Works with Git and Jujutsu (jj) repositories

## Table of Contents
- [Getting Started](#getting-started-)
  - [Prerequisites](#prerequisites)
  - [Installation](#installation)
- [Usage](#usage-)
  - [Visual Diff Viewer](#visual-diff-viewer)
- [Advanced Configuration](#advanced-configuration-)
  - [Configuration File](#configuration-file)
  - [Configuration Precedence](#configuration-precedence)

## Getting Started 🔅

### Prerequisites
Before you begin, ensure you have:
1. `git` installed on your system (or `jj`, if you work in Jujutsu repositories)

### Installation

#### Using Cargo
> [!IMPORTANT]
> `cargo` is a package manager for `rust`,
> and is installed automatically when you install `rust`. Building Lens requires Rust 1.97.1 or newer.
> See [installation guide](https://doc.rust-lang.org/cargo/getting-started/installation.html)
```bash
cargo install lens
```

## Usage 🔅

### Visual Diff Viewer


```bash
# View uncommitted changes (worktree vs HEAD)
lens

# Git: compare the worktree with an earlier ref
lens HEAD~3
lens main

# Filter to specific files
lens --file src/main.rs --file src/lib.rs

# Auto-refresh on file changes is enabled by default.
# Disable it with --no-watch
lens --no-watch

# Stacked mode - walk commits in <ref>..HEAD one by one
lens main --stacked

# jj: review a change by revset, change ID, or bookmark
lens @-
lens 'latest(main..@)'
lens main

# jj: review the combined diff across a range
lens 'main..@'
lens --revset 'trunk()..@'

# Jump to a specific file on open
lens --focus src/main.rs
```

In Git, Lens compares the working tree with the supplied ref. In jj,
`lens <revset>` works like `lens --revset <revset>`. Each selected change
is shown against its own parents, oldest first. For example, `lens main`
shows the change at the bookmark. Use `lens 'main..@'` to compare the
working copy with that bookmark.

In a jj repository, bounded ranges such as `main..@` and `trunk()..@` show
one combined diff between the endpoint trees. They work as positional CLI
arguments, with `--revset`, and in the `b` picker with Enter. Current edits
are snapshotted before loading, so `main..@` includes the working copy;
a historical right endpoint uses that revision's contents. Edits reverted
within the range disappear from the combined diff. Each endpoint must resolve
to one revision. Use `lens main --stacked` for commit-by-commit review.

Lens loads effective revset aliases (including `trunk()`) using the installed
`jj config list` at startup, then parses and evaluates revsets with `jj-lib`.
Restart Lens after changing aliases.

The `b` picker shows an ancestry graph with branch and merge connections (`@` marks
the working change). Choose a listed change and press `enter` to review its own diff.
Type a highlighted change-ID prefix from `jj log` and press `enter` to review
that change. ID-shaped input takes precedence over fuzzy row matches and uses
jj’s `revsets.short-prefixes` scope (or `revsets.log` when unset); ambiguous
prefixes show an error. Use the full description for fuzzy text searches.
Choose the working-copy row to return to the live diff. Type any
revset and press `ctrl+enter` to review that expression. A revset with
no matching picker row enters that mode with regular `enter` as well.

Watch mode follows reviewed jj changes to their latest versions after edits
or rebases, including when launched from jjui. Press `r` to refresh manually,
or use `--no-watch` to disable automatic refresh. The selected change stays selected;
the picker also reflects the refreshed history. Historical review still reads
commit contents, so unrelated working-copy edits are not included.

#### Edit a file during review

Press `e` to open the working-copy file in `$EDITOR`. In a jj review, press
`Ctrl+e` to edit the file **in the selected change**. For example, open
`lens @-`, press `v` and use `j/k` to select a line, then press `Ctrl+e`.
Lens passes the selected line, current search match, or focused hunk to
the editor as `+LINE`. Set `EDITOR` to a command that waits until you close
the file, such as `nvim` or `vim`.

`Ctrl+e` uses `jj diffedit` on a temporary copy of that one file. Save and
exit to rewrite the change. jj rebases descendants as usual, which can
produce conflicts. Your working copy stays on its own change. Lens refreshes
the review even with `--no-watch`.

Choose a single mutable change or a commit in a stack. Combined ranges,
Evolog versions, deleted files, symlinks and unresolved conflicts are
unavailable for direct change editing.

#### How a jj change evolved

Open a change with `lens @-` or `lens <change-id>` and press `E` to focus
the Evolog panel below Files. The diff previews each version as you move.
To walk forward from the beginning, press `g` once and then use `l`.

| With Evolog focused | Action |
| --- | --- |
| `h` / `l` or `←` / `→` | Older / newer version |
| `j` / `k` or `↓` / `↑` | Move down / up the timeline |
| `g` / `gg` | Oldest / newest version |
| `p` | Switch between step patch and full change |
| `Tab` | Show or hide the file explorer |
| `Enter` | Focus the selected patch |
| `Esc` or `E` | Close Evolog and restore the original review |

Once you press `Enter`, normal file and diff navigation applies. Use `h/l`
to pan, `gg/G` to jump to the top or bottom, and `Tab` to toggle the sidebar.
Press `p` to switch patch modes without leaving the diff.
Press `E` or `Esc` to return to the timeline at the same version. You can
also click a version or scroll over the timeline. Editing and annotations
are available in the original review.

The **step patch** compares a version with its predecessor on the same
parent trees, so a pure rebase can show no changes. Description edits
appear as `JJ-COMMIT-DESCRIPTION`. The **full change** compares the version
with its parents. The mode stays active between versions.

On short terminals the panel collapses and the version keys still work.
The view shows the whole change, including files outside any `--file`
filter. It follows the selected commit in stacked mode, the right endpoint
of a range, or `@` in a working-copy review. The timeline stays fixed while
you browse. Close and reopen it to see newly recorded versions.

#### Stacked Diff Mode

Review the commits between a base ref and `HEAD` one at a time with `--stacked`:

```bash
lens main --stacked
lens HEAD~5 --stacked
```

This displays each commit individually, letting you navigate through them:
- `ctrl+h` / `ctrl+l`: Previous / next commit
- Click the `‹` / `›` arrows in the header

The header shows the current commit position, SHA, and message. Viewed files are tracked per commit, so your progress is preserved when navigating.

#### Theme Configuration

Customize the diff viewer colors with preset themes:

```bash
# Using CLI flag
lens --theme dracula

# Using environment variable
LENS_THEME=catppuccin-mocha lens

# Or set permanently in config file (~/.config/lens/lens.config.json)
{
  "theme": "dracula"
}
```

**Available themes:**
| Theme | Value |
|-------|-------|
| Default (auto-detect) | `dark`, `light` |
| Catppuccin | `catppuccin-mocha`, `catppuccin-latte` |
| Dracula | `dracula` |
| Nord | `nord` |
| One Dark | `one-dark` |
| Gruvbox | `gruvbox-dark`, `gruvbox-light` |
| Solarized | `solarized-dark`, `solarized-light` |
| Thamos | `thamos` |

Priority: CLI flag > config file > `LENS_THEME` env var > OS auto-detect.

#### Selection & Annotations

**Selection**: Click-drag in the content area for character-level selection, or on line numbers for line-level selection. Selected text can be copied or annotated.

**Annotations**: Add review comments at three levels of granularity:
- **Selection** — select lines with mouse, press `i` to annotate the selected range
- **Hunk line/range** — focus a hunk with `[`/`]`, press `v`, move with `j/k`, press `space` to start a range, then press `i`
- **Hunk** — focus a hunk with `[`/`]`, press `i` to annotate the hunk
- **File** — press `i` with no selection or hunk focus to annotate the whole file

Annotated lines display a `▍` gutter indicator. Use `I` to view, edit, delete, copy, or export all annotations.

In jj, local annotations follow their change ID through rewrites and rebases.
The review includes notes from `trunk()..TIP`, where `TIP` is the selected
change, the right endpoint of a range, or `@` for a working-copy review.
When the origin reaches trunk, Lens hides its notes without deleting them.
A rebase onto trunk keeps notes on changes that are still ahead of trunk.

Press `I` to see inherited notes even when the diff is empty. Rows marked
**Outside diff** open the thread preview with Enter. Inline navigation skips
those files. Line numbers refer to the original annotation and do not track
edits.

`lens annotation new` defaults to `@` in jj. To annotate another change,
use `lens annotation new --change-id <id> --file <path> "Review note"`.
A unique prefix works. The JSON field `change_id` contains the full ID.
Git annotations use `null` and are matched by file.

Opening an older database upgrades it automatically. Lens keeps the reviewed
change ID from each stored pair. Notes without an ID stay in SQLite and are
hidden in jj reviews. The scripting commands `lens annotation list` and
`lens annotation watch` remain repository-wide.

#### GitHub Pull Requests

With an authenticated `gh` CLI, press `P` for PR details, checks, and conversation.
From the PR view, press `o` to open the pull request in your browser.
To read inline review threads, press `I`, focus the source row with Up, and press
Enter to switch to GitHub.

In jj repositories with a GitHub.com remote, Lens looks up the change being
reviewed. Select a change ID or bookmark with `b`, or start Lens with
`lens --revset <change-id-or-bookmark>`. For a range, Lens uses its right
endpoint. An empty, unbookmarked working copy can also find its parent's PR.
If the displayed diff differs from the PR diff, threads are available read-only
in the annotation list.

#### Keybindings

- `j/k` or arrow keys: Navigate
- `[`/`]`: Jump between hunks
- `v`: Select a line inside the focused hunk
- `tab`: Toggle sidebar
- `space`: Mark file as viewed
- `e`: Edit the working-copy file
- `Ctrl+e`: Edit the file in the selected jj change
- `E`: Browse versions of the selected jj change
- `y`: Copy selection, or the focused hunk with `filename:line` and three lines of diff context (filename only when there is no text hunk)
- `i`: Annotate selection / hunk / file
- `I`: View all annotations
- `ctrl+h/l`: Previous/next commit (stacked mode)
- `?`: Show all keybindings

### Agent Skill

`lens` ships a [SKILL.md](./SKILL.md) that teaches coding agents how to read, reply to, and continuously watch for annotations via the `lens annotation` subcommands. The watch loop uses `lens annotation watch`, an fs-notify-backed blocking subcommand that returns when an unresolved thread has a non-agent latest comment. Install the skill once per machine:

```bash
# Claude Code → ~/.claude/skills/lens-annotations/SKILL.md
lens skill install claude

# Codex → ~/.codex/skills/lens-annotations/SKILL.md
lens skill install codex
```

Both installs overwrite in place on every run, so re-run them whenever `SKILL.md` changes.

## Advanced Configuration 🔅

### Configuration File
Lens supports configuration through a JSON file. You can place the configuration file in one of the following locations:

1. Project Root: Create a lens.config.json file in your project's root directory.
2. Custom Path: Specify a custom path using the --config CLI option.
3. Global Configuration (Optional): Place a lens.config.json file in your system's default configuration directory:
    - Linux/macOS: `~/.config/lens/lens.config.json`
    - Windows: `%USERPROFILE%\.config\lens\lens.config.json`

Lens will load configurations in the following order of priority:

1. CLI arguments (highest priority)
2. Configuration file specified by --config
3. Project root lens.config.json
4. Global configuration file (lowest priority)

```json
{
  "theme": "catppuccin-mocha"
}
```

### Configuration Precedence
Options are applied in the following order (highest to lowest priority):
1. CLI Flags
2. Configuration File
3. Environment Variables
4. Default options
## Contributors

<a href="https://github.com/dghaehre/lens/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=dghaehre/lens" />
</a>

Made with [contrib.rocks](https://contrib.rocks).

### Interested in Contributing?

Contributions are welcome! Please feel free to submit a Pull Request.

# Star History

<p align="center">
  <a target="_blank" href="https://star-history.com/#dghaehre/lens&Date">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=jnsahaj/lens&type=Date&theme=dark">
      <img alt="GitHub Star History for jnsahaj/lens" src="https://api.star-history.com/svg?repos=jnsahaj/lens&type=Date">
    </picture>
  </a>
</p>
