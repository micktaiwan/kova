# Pane switcher

Press **Cmd+P** to see the tabs and panes in this window. Pick a pane with the arrow keys and press **Enter**, or click it.

Know the pane number? If its status bar says `#12`, type `12` and press **Enter**. The selection follows the digits as you type. **Backspace** removes a digit. You can jump by number even when a filter hides the pane.

## Jump to unread output

**Cmd+J** skips the list and focuses the next pane. A banner tells you why Kova chose it. Each press checks these groups in order.

1. **Unread panes.** A bell rang or a command finished while you were elsewhere.
2. **Idle agents.** You haven't visited the pane since its agent stopped working.
3. **All open agent sessions.** Keep pressing to cycle through them, including agents still working.

For the first two groups, Kova checks the current tab first, then other tabs in this window, then other windows. Within each set it picks the pane you visited least recently, starting with panes you've never visited. The final group cycles across all windows in order of last visit. Cmd+J skips minimized panes.

Click a desktop notification to go straight to the pane that sent it. Use **Cmd+Shift+Option+Left** and **Cmd+Shift+Option+Right** to go back and forward through your visits.

## Filter the list

| In Cmd+P | Show | Open directly |
|---|---|---|
| `u` | Unread panes in this window | Cmd+Shift+J |
| `w` | Working agents, agents with background shells, and programs running without an agent | Cmd+Shift+H |
| `m` | Panes by memory use, largest first | |
| `r` | Panes by age, newest first. Creation times survive a relaunch. | |

An interactive Codex pane appears in **w** while it reports activity, even if Kova cannot identify its conversation. It leaves the list when Codex waits at its prompt. Direct commands such as `codex exec` and `codex review` stay listed while they run.

The status bar counts panes with work in progress (`✳N`), unread panes (`●N`) and restored agent panes you haven't shown yet (`◌N`).

## Pause an agent

Press **p** on a pane in Cmd+P to free the agent's memory and keep the shell open. The row keeps the conversation name and adds `paused`. Kova skips agents that are working or have background shells running.

Press **p** again to resume. A manually paused agent stays paused when you focus the pane or relaunch Kova.

**Auto-pause** is off by default. In the [configuration file](../README.md#configuration), set `auto_pause = true` under `[agents]` and choose `auto_pause_hours`. After that much time idle and unfocused, the agent pauses. Focusing its pane resumes it automatically. The [`auto-pause` IPC command](ipc.md) changes the setting live and saves it.

## Save a conversation

- **Cmd+B** toggles a bookmark. When the conversation has no open pane, select its bookmark in Cmd+P to reopen it. **Cmd+Backspace** on a bookmark asks before removing it.
- **Cmd+Shift+A** anchors a conversation at the top of Cmd+P, even if its pane closes. **Cmd+A** goes to the first anchor and reopens it if needed. A conversation that's also bookmarked appears only under anchors. Other tools can set anchors with the [`set-anchor` IPC command](ipc.md).

### Open todos

For Claude conversations, Kova reads `~/.claude/raf/<session-id>.json` and shows open todos in orange and ideas in dim text. When you close a pane, tab or window, the confirmation lists up to five todos, even if Claude has exited. Ideas alone never trigger a warning. A pane with no running process or open todos closes without a dialog. Quitting Kova skips the todo list because sessions reopen on launch.

## Organize panes by subject

A subject groups panes in one tab. In Cmd+P, each group has a colored frame. Below the tab bar, a matching band spans adjacent panes in the same subject. The band is brighter over the focused pane. Subjects and colors survive a relaunch.

| On a pane in Cmd+P | Action |
|---|---|
| Cmd+Right | Join the subject immediately above, or enter a name if there isn't one. |
| Cmd+Shift+Right | Always ask for a name. An existing name joins that subject. |
| Cmd+Left | Leave the subject and place the pane just below it. |
| Cmd+Up / Down | Move within the subject, or move an ungrouped pane past a whole group. |
| `n` | Open a pane in the selected subject. |

**Cmd+D** keeps a split in the same subject. Pressing **n** on a subject header or one of its panes adds a column after the group, focuses it and closes the switcher. The new pane starts in the first member's directory, or the tab's focused directory for an empty subject. The key has no effect on ungrouped panes, bookmarks or anchors.

### Manage a subject

| On a subject header | Action |
|---|---|
| Enter | Rename the subject. An existing name merges the groups. |
| Cmd+Up / Down | Move the whole group one row. Empty subjects move among empty subjects. |
| `c` | Cycle through colors. You can also right-click the band to choose a color or draw another one. |
| Cmd+Backspace | Remove the group and keep its panes open. Kova asks first if the group has panes. |

Kova picks a new subject's color at random from the colors used least in the tab. Empty subjects stay at the top. Hold **Cmd+Up** on an ungrouped pane to stop just below them. Press again to join the empty subject above. Each new press moves the pane into the next empty subject and returns the one it left to the top.

### Move between tabs

At the first or last row of a tab, press **Cmd+Up** or **Cmd+Down** again to move the pane to the previous tab's last column or the next tab's first column. It leaves its subject behind. To move the only pane in a tab, merge the tab with **Cmd+Ctrl+M**.
