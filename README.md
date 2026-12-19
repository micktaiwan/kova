# Kova

<img align="right" width="240" alt="Kova keyboard in stop motion. A native terminal for Mac." src="https://github.com/user-attachments/assets/5191da9b-c75e-4cf5-b6fc-9684d9fa245e">

A blazing-fast macOS terminal built from scratch with Rust and Metal. No Electron, no cross-platform compromises — just native GPU rendering on Mac.

Watch the 25-second demo to see how to split panes, reply to an agent, and jump to the next unread pane.

<br clear="right">

https://github.com/user-attachments/assets/8bc06907-2498-4a09-a6aa-9df745033f66

## Features

### GPU-rendered with Metal

Every frame is drawn on the GPU via Apple's Metal API. Glyph atlas with on-demand rasterization via CoreText. Dirty-flag rendering — the GPU only redraws when terminal state actually changes. Synchronized output (mode 2026) eliminates tearing during fast updates.

### Splits and tabs

- Binary tree splits — horizontal and vertical, nested arbitrarily
- Drag-to-resize separators or use keyboard shortcuts (Cmd+Ctrl+Arrows)
- Auto-equalize: splits rebalance to equal sizes when adding/removing panes
- Horizontal scroll — when splits exceed the screen width, trackpad horizontal scroll navigates the virtual viewport. Configurable minimum split width.
- Tabs with colored tab bar, drag-to-reorder, and rename (Cmd+Shift+R)
- Cross-tab split navigation (Cmd+Option+Arrows)
- Swap panes between splits (Cmd+Shift+Arrows)
- New splits and tabs inherit the CWD of the focused pane

### Session persistence

Layout (tabs, splits, CWD) is saved on quit and restored on launch. Panes that were running Claude Code, Codex, Pi or omp resume their conversation by themselves after a relaunch, each one the first time it is on screen in the active tab (focused or not), so fifty restored agents do not all start at once; a tab reopened with Cmd+O pre-types the resume line and waits for Enter. A pane whose agent the snapshot could not name — a Kova built before that agent existed, a probe that missed at that instant — still comes back with its conversation when the title the agent wrote on the pane matches exactly one transcript of its directory, which is what an omp pane keeps. Window position is remembered automatically.

A pane closed by mistake comes back with Cmd+Shift+Z: the ten most recent closes are kept in memory for the run, and a pane returns to the slot it left — same tab, same column and row, or a tab of its own (name and color included) when that tab went with it — with a fresh shell in its directory and the agent conversation it was holding resumed. A bare shell's last command is only pre-typed. The dead terminal's scrollback is not replayed.

### Clickable URLs

Cmd+hover highlights URLs with an underline and pointer cursor. Cmd+click opens them in your browser. The hovered URL is shown in the status bar.

### Scrollback search

Cmd+F opens an inline search overlay with match highlighting. Click a match to jump to it.

Cmd+Shift+F searches every pane of every tab at once, and the same palette also reaches the Claude Code and omp sessions that are no longer open: closed transcripts are indexed by the prompts you typed and by what the agent answered, and picking one reopens it with that agent's `--resume` in its own project directory. Bookmarks (Cmd+B) are listed too, matched on their name, directory and prompts. An empty input offers what you searched earlier in the run.

### Attention routing

Kova tracks which panes have something you have not seen — a bell, or a command that finished while you were looking elsewhere — and routes you to them instead of making you hunt.

- Cmd+J jumps to the next unread pane, across tabs and windows, and falls back to an idle Claude Code session when nothing is unread. A banner names the tier it landed in.
- Cmd+P opens the tab/pane switcher: every tab with its panes, arrows or click to pick, Enter to focus. `u` flips it to the panes asking for something; Cmd+Shift+J opens that filtered list directly. `m` lists every pane by the memory its processes hold, biggest first. `w` (or Cmd+Shift+H) keeps only the panes where something runs: an agent working, an agent waiting on shells it started in the background, or a program running in a pane with no agent. `r` lists every pane newest first, each row saying how long ago it was created; the date is saved with the session, so a relaunch does not reshuffle it.
- Each Cmd+P pane row starts with the pane's number, right-aligned on three columns (`  2: title`). Typing digits in Cmd+P goes to a pane by that number (also the `#12` at the left of its status bar): the selection jumps to that pane's row as you type, the title says `Go to Pane #12` or `No Pane #12`, Backspace takes a digit back, and Enter focuses it, even on a list that does not show it (unread, bookmarks).
- `p` on a Cmd+P row pauses the pane: its agent (Claude Code, Codex, Pi, omp, tazu) is hung up and its RAM freed, the shell stays, and the row keeps the conversation's name with `paused` at its end. Nothing asks for confirmation: a pane whose agent is working (a turn in progress, or shells it started) is simply not paused, and the row says so. `p` again resumes the conversation. Showing a paused pane does not wake it, and it stays paused when Kova is relaunched.
- Auto-pause (off by default): an agent idle and out of focus for `[agents] auto_pause_hours` is paused the same way, by Kova itself, and focusing its pane brings the conversation back. Turned on and tuned in the config or live with the `auto-pause` IPC command, which saves the change to the config file.
- A pane whose Claude conversation has open items in `~/.claude/raf/<session-id>.json` ends its Cmd+P row with them: `3 todo` in orange, `· 1 idea` dim (ideas alone show dim). Closing such a pane, tab or window (Cmd+W, Cmd+Shift+W, window close) lists up to five of its todos in the close confirmation — even after `claude` has exited in the pane, since Kova remembers the last Claude conversation each pane held. Ideas never warn; a pane with no running process and no open todos still closes without a dialog. Quitting Kova does not list todos (the sessions reopen at relaunch).
- Inside the switcher, Cmd+Up/Down moves the selected pane up or down its tab's order; past the first or last line of its tab, a fresh press carries it on to the tab before (as its last column) or after (as its first), leaving its subject behind (the only pane of a tab stays: merge the tab instead). And Cmd+Backspace on a bookmark row removes that bookmark after a confirmation.
- Subjects group a tab's panes in Cmd+P: a framed box with the subject's name on a tinted title bar and its panes listed under it. Inside the switcher, Cmd+Right files the selected pane under the subject drawn right above it, or asks for a name when there is none (a name the tab already has joins that subject); Cmd+Shift+Right always asks for a name, to start a new subject right under a box; Cmd+Left takes it out, moving it just below the box. Cmd+Up/Down moves a filed pane among its subject's panes only, and moves an unfiled one over a whole box at once. Cmd+Up under the empty boxes files the pane in the one right above, and each further press climbs it into the next empty box (a box it leaves empty goes back to the top of the empty ones); a held key stops under them. A pane opened with Cmd+D joins the subject of the pane it was split from. Empty subjects stay listed at the top of their tab. On a subject's header, Cmd+Up/Down moves the whole box one line (an empty one among the empty boxes at the top), Enter renames it (a name the tab already has merges the two) and Cmd+Backspace deletes it, its panes staying open out of the box (asked first when it holds any). Subjects belong to their tab and survive a relaunch; a pane moved to another tab loses its subject. Each subject gets a color of the tab palette at random when created (one its tab uses least), kept across relaunches: its Cmd+P box is framed in it, and a tab where a pane is filed gives one row under the tab bar to a strip of colored bands naming the subject over its panes, one band across neighboring panes of the same subject, full color over the focused pane and dimmed elsewhere like the tabs. To choose a subject's color: right-click its band (the palette, or "Draw another color"), or press `c` on its header in Cmd+P to step to the next color. `n` on a subject's header, or on any pane filed under it, opens a new pane in that subject: a column right after the box, starting in the box's first member's directory, focused, the switcher closing behind it — an empty subject is filled the same way, from the pane the tab has focused. A pane outside any box, and the bookmark and anchor rows, name no subject, so `n` does nothing there.
- Cmd+B bookmarks the conversation in the focused pane (press again to drop it); bookmarks no pane holds are listed in Cmd+P, and picking one reopens the conversation and runs its resume line.
- Cmd+Shift+A anchors the focused pane's conversation — the few things today is for. Anchors open Cmd+P in their own section, listed whether or not a pane still holds them, and Cmd+A goes straight to the first one, reopening it when nothing does. A conversation that is both only shows up under the anchors. The list is Kova's own; an outside tool can push into it with the `set-anchor` IPC command.
- The status bar counts panes with work in progress (`✳N`: a working agent, or a Claude session whose background shells still run), unread panes (`●N`), and agent panes restored asleep that have not been shown yet (`◌N`).
- Cmd+Shift+Option+Left/Right walks the panes you visited, back then forward.
- Desktop notifications are posted by Kova itself, so clicking one focuses the pane it came from.

### Status bar

Displays CWD, git branch (auto-polling every ~2s), scroll position indicator, and time. Each element's color is independently configurable.

### Wide characters

Full support for emoji and CJK characters with proper 2-column rendering.

### macOS-native input

| Shortcut | Action |
|---|---|
| Option+Left/Right | Word jump |
| Cmd+Left/Right | Beginning/end of line |
| Cmd+Backspace | Kill line |
| Shift+Enter | Newline without executing |

### IPC / scripting

Each running Kova listens on a Unix socket (`/tmp/kova-{pid}.sock`) and accepts JSON commands: list panes, spawn splits, send keystrokes, capture pane content, wait for command completion. Inside any pane, `$KOVA_SOCKET` and `$KOVA_PANE_ID` let scripts self-identify. See [`docs/ipc.md`](docs/ipc.md) for the full protocol.

### Configuration

TOML config at `~/.config/kova/config.toml`. All settings have sensible defaults — the file is entirely optional.

```toml
[font]
family = "Hack"
size = 13.0

[colors]
foreground = [1.0, 1.0, 1.0]
background = [0.1, 0.1, 0.12]
cursor = [0.8, 0.8, 0.8]

[terminal]
scrollback = 10000
fps = 60

[status_bar]
branch_color = [0.4, 0.7, 0.5]

[tab_bar]
active_bg = [0.22, 0.22, 0.26]

[agents]
auto_pause = false                    # pause idle agents to free their memory
auto_pause_hours = 2.0                # idle and unfocused this long before a pause

[splits]
min_width = 300.0                     # minimum pane width in points before horizontal scroll activates
dim_opacity = 0.3                     # how much an unfocused pane is faded (0.0 .. 1.0)
dim_mode = "full"                     # "full" veils the whole pane, "text" fades only its glyphs
focus_border_width = 2.0              # outline around the focused pane (only with 2+ panes on screen; never in a host app), 0.0 to disable
focus_border_color = [0.4, 0.6, 1.0]
```

### Keyboard shortcuts

| Shortcut | Action |
|---|---|
| Cmd+T | New tab |
| Cmd+W | Close pane/tab |
| Cmd+Shift+Z | Reopen the last closed pane, its agent conversation resumed |
| Cmd+D | Vertical split (side by side) |
| Cmd+Shift+D | Horizontal split (stacked) |
| Cmd+E | Vertical split at root (full-height column) |
| Cmd+Shift+E | Horizontal split at root (full-width row) |
| Cmd+Shift+[ / ] | Previous/next tab |
| Cmd+1..9 | Jump to tab |
| Cmd+Option+Arrows | Navigate between splits (cross-tab) |
| Cmd+Shift+Arrows | Swap pane with neighbor |
| Cmd+Ctrl+Shift+Arrows | Reparent pane (move to adjacent column) |
| Cmd+Ctrl+Arrows | Resize split |
| Cmd+Ctrl+Option+Left/Right | Edge grow (resize focused pane, adjust virtual width) |
| Cmd+Shift+R | Rename tab |
| Cmd+Option+R | Rename pane |
| Cmd+Shift+T | Detach tab to new window |
| Cmd+Ctrl+T | Break pane out to new tab |
| Cmd+Ctrl+M | Merge tab into another tab (as split) |
| Cmd+Ctrl+Shift+M | Merge this window into another window |
| Ctrl+Option+Left/Right | Narrow/widen the tab's virtual width |
| Cmd+N | New window |
| Cmd+M | Minimize pane |
| Cmd+Option+M | Restore last minimized pane |
| Cmd+Shift+= | Equalize all splits |
| Cmd+R | Repaint focused pane (force redraw via SIGWINCH) |
| Cmd+F | Search scrollback |
| Ctrl+L | Passed to the app as usual, and clears Kova's scrollback with it (not in alt-screen) |
| Cmd+Shift+F | Global search (all tabs and panes, bookmarks, plus closed Claude sessions); `109` or `#109` puts that pane first, and every open pane row starts with its number |
| Cmd+P | Tab/pane switcher |
| Cmd+Shift+J | Pane switcher, unread panes only |
| Cmd+Shift+H | Pane switcher, panes where something runs only |
| Cmd+B | Bookmark the focused pane's conversation (toggle) |
| Cmd+Shift+A | Anchor the focused pane's conversation (toggle) |
| Cmd+A | Go to the first anchor |
| Cmd+J | Jump to the next unread pane |
| Cmd+Shift+Option+Left/Right | Walk the panes you visited, back and forward |
| Cmd+O | Reopen a closed tab. Filter by name or path to see the most recent match per directory. |
| Cmd+Shift+W | Close tab |
| Cmd+Shift+C | Copy selection (raw) |
| Cmd+C | Copy selection |
| Cmd+V | Paste |
| Cmd+Q | Close window |
| Cmd+Option+Q | Kill window (no session save) |
| Cmd+Shift+/ | Toggle help overlay |
| Cmd+Shift+I | Memory/perf report |

## Build

Requires macOS with Metal support and Rust (edition 2024).

```bash
# First time — create the .app bundle:
mkdir -p /Applications/Kova.app/Contents/MacOS /Applications/Kova.app/Contents/Resources
cp Info.plist /Applications/Kova.app/Contents/
cp assets/kova.icns /Applications/Kova.app/Contents/Resources/

# Build, copy binary into bundle, and codesign:
./build.sh
```

Always use `./build.sh` — it builds the binary, copies it into the `.app` bundle, and codesigns the bundle. Don't use `cargo build --release` alone as the app won't be updated.

## Non-goals

- Cross-platform support
- Plugin system
- Network multiplexing (ssh tunneling, etc.)
- Built-in AI (Claude runs *in* the terminal, not *as* the terminal)

## License

MIT
