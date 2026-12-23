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

Press **Cmd+J** to jump to the next unread pane, even in another tab or window. Kova marks a pane as unread when it rings the bell or a command finishes while you're elsewhere.

![A green dot marks the Tests tab while you watch the server. Cmd+J switches to Tests and clears the dot.](assets/attention-routing.svg)

To pick a pane yourself, press **Cmd+Shift+J** for unread panes in this window or **Cmd+P** for all panes.

[Pane switcher guide](docs/pane-switcher.md) · Jump order, filters, subjects, bookmarks and pausing agents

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

### Linked Macs

`kova link` reaches the Kova of another Mac over a cable or Wi-Fi: its socket, its shell, and its
files through rsync. Encrypted, paired once with an invite, off until you use it
([docs/link.md](docs/link.md)).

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
| Cmd+1..9 | Jump to tab (Cmd+1 is the [home tab](docs/home-tab-spec.md) when there is one) |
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
