# The home tab

One tab the user always comes back to. It holds a single pane, usually an agent that manages the
others, and a column on the left that names the panes this agent is talking about. A click on a
row goes to that pane; `Cmd+1` comes back.

Why: a user with a hundred panes loses track of them. An agent session can follow them all, but as
an ordinary pane it looks like any other and gets closed in a cleanup, and when it says "I'll tell
the pane to run the tests" nothing says which pane that is.

Kova stays generic. It provides the place, the column and the click. Which agent runs there, and
what it decides to talk about, is outside Kova.

## 1. The tab

At most one home tab in the whole app, marked by `Tab::home` and saved with the session.

- **Always first in its window**, so `Cmd+1` (`switch-tab-1`) shows it. From another window,
  `switch-tab-1` goes to the window holding the home tab. The other tabs shift by one.
- **Always one pane.** Splits, root splits, moves into it and merges into it are refused.
- **Never closed by accident.** Close pane, close tab, `close-pane` and `close-tab` are refused.
  To close it, first unmark it (§ 2). Closing or killing its window still works.
  After unmarking, the configured tab is not created again before the next launch.
- **Never moved.** It can't be dragged, detached, merged into another tab, or sent to a window
  alone. A whole-window merge takes it along, and it becomes the first tab of the target.
- **Recognizable**: its label starts with `⌂`, and the column is visible.
- Its conversation comes back after a relaunch the way every pane's does (`docs/ipc.md`).

A refused key says why in the status bar. A refused IPC command answers an error.

If its shell exits, the tab goes away like any other. With a configured command (§ 2) Kova opens a
new one, at most once every 5 seconds.

## 2. Choosing it

Three ways:

- Right-click a tab → **Home tab** (checked when it is). Same entry to unmark it.
- IPC `set-home-tab` (§ 5).
- Config, for a home tab that exists from the first launch:

```toml
[home]
command = "claude"          # typed and run in the pane; empty (default) = create nothing
cwd = "~/projects"          # default: the home directory
title = "Home"
hidden_dirs = ["~/private"] # panes under these never show under "Waiting for you"
column_on_every_tab = false # true: the column stays on screen in every tab of the window
```

At launch, Kova creates the tab only when no restored window has one. The marked tab must hold one
pane, otherwise it is refused. Marking a second tab unmarks the first. `[home]` is read at launch.

## 3. The column

With `column_on_every_tab = true`, every tab of the window that holds the home tab shows the column, at
the same place: from the tab bar down, over the subject strip. The panes share the width that is
left, and what scrolls under the column is neither drawn over it nor clickable there. "Just left" then
also skips the pane one is in. Another window has no column.

Width: 36 cells. The column is hidden when the terminal beside it would keep fewer than 80 cells, and
the pane then takes the whole width. A row that does not fit whole at the bottom is not drawn. Three
sections, each shown only when it has rows:

| Section | Rows |
|---|---|
| **Just left** | The last pane focused before coming here. |
| **Topics** | What the agent declared (§ 4): those whose pane waits for the user first, each group in the declared order. The current one has an arrow. |
| **Waiting for you** | Panes flagged as waiting and not looked at since, newest first, 5 at most. `+N more` opens the unread list (`Cmd+Shift+J`). |

A pane appears once, in the first section that has it, except that a topic always keeps its row,
even for the pane just left. The home pane never appears.

Each pane row takes two lines:

- A mark in the color of its state, then the name: the topic's label, or the pane's title.
- A topic that names no pane says `no pane yet`, dimmed: a click says so and goes nowhere.
- The tab's title in the tab's color, then the state in words when the mark does not say it alone
  (`waiting`, `asleep`, `closed`), read live from Kova. Under "Waiting for you" the words are left
  out: the title says it.

| State | Mark | Meaning |
|---|---|---|
| `working` | green `●` | the agent works |
| `waiting` | orange `●` | it waits for the user |
| `idle` | gray `●` | neither |
| `asleep` | hollow `○` | paused, or not resumed since a relaunch |
| `asleep-waiting` | orange `○` | asleep, and it was waiting for the user when a relaunch or an automatic pause put it to sleep; ranked and lit like `waiting` until the user answers |
| `closed` | `×` | no open pane holds this conversation |

The pane the user is in sits on a lighter background. A small `▸` in the margin points at the topic the
agent is on. Names are brightest on what waits for the user, and dimmed on what is idle. The row under the
pointer lights up when a click acts on it. Topics and waiting panes are counted beside their title.

**Click** goes to the pane, in any window, and restores it if it is minimized. Kova does it itself: no agent is
involved. Closing the pane of a topic takes the topic off the column. A `closed` row is
therefore one the agent declared when its conversation was closed already; a click on its `×` takes it off too. Either way it
stays off when the agent declares it again, until its conversation is open again. Anywhere else, a `closed` row reopens its conversation, in the tab of its project or a new one (as `Cmd+Shift+F` does). Nothing in the column ever moves
the focus by itself, and a declaration never does either.

The column refreshes twice a second, and at once when the user changes pane or topics change. Nothing is
computed while the column is not on screen.

**Tab colors are the user's.** They pick them, so the column shows each tab's title in its own color even
when that color could read as a state; state is carried by the mark and by how bright the name is.

## 4. Topics

The agent declares what it is talking about, whole list each time:

```json
{ "cmd": "set-home-topics", "topics": [
  { "label": "Search bug: tests to approve", "session_id": "3f2a…", "current": true },
  { "label": "Billing migration", "pane_id": 41 }
] }
```

- `label`: required. Control characters become spaces; cut at 80 characters.
- `session_id` or `pane_id`: which pane. `session_id` is the better one, since pane ids change at
  each relaunch. A `pane_id` holding a conversation is kept as its session id. Neither: a topic with
  no pane yet, shown without a state.
- `current`: the topic being discussed, at most one.
- 12 topics at most. `[]` clears the list.

The list belongs to the home tab: saved with the session, and dropped if the tab is unmarked. Any
process that reaches the socket can set it, so nothing in it is ever typed into a pane or run.

## 5. IPC

| Command | Fields | Answer |
|---|---|---|
| `set-home-tab` | `tab_id`: number, or `null` to unmark | `{"tab_id": …}` |
| `set-home-topics` | `topics` (§ 4) | `{"topics": <count>, "unresolved": [labels], "dismissed": [labels]}` |
| `get-home` | none | `{"tab_id", "pane_id", "visible", "column_width", "rows"}`, or `null` data |

- `set-home-topics` without a home tab is an error. `unresolved` lists the topics that name a
  pane or session no open pane has, so the agent can correct itself.
- `get-home` returns the rows as the column shows them: `section`, `label`, `state`, `tab`,
  `pane_id`, `current`. `visible` says whether the tab is on screen with its column.
- `list-tabs` gains `home: true|false`.
- `split` acts on the tab on screen. When that is the home tab it is refused, and the error says to
  give the `tab_id` of another tab, or to use `new-tab`.
- `split` with a `tab_id` opens a pane in a tab nobody is looking at, and leaves the screen and the
  keyboard alone. The agent of the home tab hands work over that way: it does none of it itself.

## 6. Left out of this version

- Finding a pane from words ("which pane talks about X"): the search index already covers prompts
  and replies (`src/claude_history.rs`) but has no socket command. Next step.
- Reaching a row from the keyboard.
- Showing the pane beside the agent instead of going to it.

**Left outside Kova on purpose: carrying the user's approval.** The user says yes to the agent of the
home tab, about another pane. That session refuses a yes passed on by an agent, and is right to: it
proves nothing about the user, and typing it with `send-keys` would only disguise it. What works is
on the agent's side: a prompt-submit hook records the exact words the user types in the home tab, one
tool carries those words and no others, and the target's own hook checks the record before the
session trusts the line. Kova only provides `send-keys`, `wake-pane` and `get-home`.

## 7. Where it lives

- `src/home.rs`: topics, column content, row layout and hit test, tab order. Pure, unit tested.
- `src/window/home_column.rs`: gathers the panes, handles clicks and refusals.
- `src/renderer/mod.rs`: draws the column from the same layout the hit test reads.
