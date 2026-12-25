---
name: kova
description: "Drive Kova, the user's macOS terminal: open a split or tab and run a command in it, list and read panes and the agent sessions they hold, wait for a command, ask the user a question or a decision on a card (`kova ask`), show cards, tables or charts in a native view (`kova ui`). Use when a task names a pane, tab or split ('read pane N'), needs a terminal the user can see, or needs their answer."
---

# Kova — a scriptable terminal

Kova is a macOS terminal with tabs and splits. Every running Kova listens on a Unix socket and
accepts one JSON command per line. This skill lives in this repo's `skill/` directory, and
`~/.claude/skills/kova` is a symlink **to that directory** — so the file is
`~/.claude/skills/kova/SKILL.md`, never `~/.claude/skills/kova/skill/…` (that path does not exist).

**If a `LOCAL.md` sits next to this file, read it first.** It carries what is specific to the
machine and its user: names, habits, working rules. It is excluded from git. It may be a symlink
to a private file elsewhere (`ls -l` it before editing): the Edit and Write tools refuse a symlink,
so write to the path it points to (`readlink`).
## Where to look — three levels


1. **This file**: the commands you need most. Enough to open a pane, run something in it and read
   what it printed.
2. **`docs/ipc.md` — the source of truth, read it as soon as you leave the trivial case.** It
   documents every command, every field, its default and its exact semantics. The list below is an
   excerpt: never conclude from it that a capability does not exist.
3. **The Rust code, when the doc is not enough.** Entry points:
   - `src/ipc.rs`, `fn allowed_fields`: the strict table `command → accepted fields`, the exact
     inventory of what the socket accepts.
   - `src/keybindings.rs`, `fn action_from_ipc_name`: the `kebab-case name → Action` table that
     `dispatch-action` uses, i.e. the real list of actions you can trigger.
   - `src/window/mod.rs`, `dispatch_action()`: what each action really does.
   When the socket cannot do something the user needs, the answer is not "impossible": read the
   code, say what would have to be added, and offer to write it.

## Talking to Kova

Inside a pane Kova started, two variables are set: `$KOVA_SOCKET` (`/tmp/kova-<pid>.sock`, the
socket of that Kova) and `$KOVA_PANE_ID` (the pane the shell runs in). Hook processes inherit them.

```bash
printf '%s\n' '{"cmd":"list-panes"}' | nc -U "$KOVA_SOCKET"
```

- Outside a Kova pane, `$KOVA_SOCKET` is empty. `ls /tmp/kova-*.sock` lists candidates, not live
  instances: a Kova that died leaves its socket file behind, and an app embedding Kova (a browser
  side panel, a notes app) has its own socket there too. A dead one answers nothing, so a loop
  over them gets an empty reply and a JSON parser fails on it: skip empty replies, or keep only
  the sockets whose `<pid>` is a running process. The name changes when Kova restarts.
  An agent or scheduled-job session has no `$KOVA_SOCKET` either, so it resolves one first, then
  runs the command against it:
  `S=$(for s in /tmp/kova-*.sock; do p=${s#/tmp/kova-}; kill -0 "${p%.sock}" 2>/dev/null && echo "$s"; done | head -1)`.
  An empty `$S` means no Kova is running (say so; do not pipe an empty variable into `nc`).
  That liveness test is `kill -0 <pid>`, never `ps -p <pid> -o comm=` grepped for the binary path:
  macOS's `comm` is the bare process name (`kova`), not `/Applications/Kova.app/Contents/MacOS/kova`,
  so a `'/kova$'` match finds nothing, every iteration is skipped, `$S` comes out empty and the next
  call fails on the socket instead of on the discovery.
- **"Which pane talks about X?"** (what was said in it, not only its title):
  `printf '%s\n' '{"cmd":"find-panes","query":"invoice export"}' | nc -U "$KOVA_SOCKET" | jq .data`.
  Every word must be there. It answers in a fraction of a second: open panes ranked, the one that says it
  most first, with `session_id` and a `snippet`, then the closed conversations (`docs/ipc.md`).
- **To find the panes whose title, directory or name shows X (a regex, every live Kova), one call — not a hand-written loop**:
  `python3 ~/projects/perso/kova/scripts/find-panes.py '<regex>' ['<regex>' ...]` (several keywords: a pane matching any is listed) matches the title, cwd,
  conversation name and subject of every live Kova's panes and prints
  `socket | pane | tab | agent | name | title | cwd` (`--json` for the raw pane objects). It
  resolves the live sockets itself and exits 0 even with no match: a search that finds nothing is
  an answer, not a failure.
  **That is where a hand-rolled loop turns the call red**: a `for` loop's status is its **last
  iteration's**, so one stale socket sorted last — or a reader that exits 1 on an empty reply — fails
  the whole call while the right pane is already printed above it. If you must inline one, keep the
  sockets live with `kill -0` and the reader exit-0 on empty input:
  `for s in /tmp/kova-*.sock; do p=${s#/tmp/kova-}; kill -0 "${p%.sock}" 2>/dev/null || continue; printf '%s\n' '{"cmd":"list-panes"}' | nc -U "$s" | jq -c '.data[]'; done`.
- Every answer is `{"ok":true}` (with a `data` payload for the commands that return something) or
  `{"ok":false,"error":"…"}`. Pipe it into `jq`.
- **Print an answer once (`| jq .`) before indexing it**: a field's shape is not guessable from its
  name, and a wrong guess dies inside a one-liner with a traceback that names the wrong thing —
  `list-asks` carries `buttons` as plain strings (not objects with a label inside), `get-pane-content`
  keys its `data` by `panes`, `actions` is the raw list the asker gave. Two passes cost less than a
  traceback: the shape, then the filter over it.
- Fields are validated strictly: a field a command does not accept fails the request
  (`unknown field "x" for command "y"`) instead of being ignored.
- The socket reads **one JSON command per line** and answers one line per command. Build JSON with
  `jq -cn --arg` when it carries text (quotes, newlines), never by string concatenation — and keep
  that `-c`: plain `jq -n` pretty-prints, so one intended command arrives as several lines, each of
  which fails on its own (`invalid JSON: trailing characters`, one error per line) while the exit
  status stays 0. Nothing runs and nothing says so. Same for any other pretty-printer
  (`python3 -m json.tool`, `jq .`).
- When a `jq` filter over `list-panes` needs the pane's own field inside a sub-expression (e.g. its
  index in the tab's id list), bind it first: `.data as $d | [$d[]|select(.tab==0)|.id] as $o | $d[] | . as $p | {id, pos:($o|index($p.id))}`.
  A bare `index(.id)` resolves `.id` against the array `$o`, not the pane (`Cannot index array with string "id"`).
- **Never split `list-panes` fields with `while read a b c`**: `peer_name`, `title` and `cwd` can contain
  spaces, so the last variable swallows the rest and the columns shift. Extract fields in `jq`/`python3`
  and emit JSON or tab-separated lines (`jq -r '.data[] | [.id, .claude_session_id, .cwd] | @tsv'`, then `IFS=$'\t' read`).
- **The `kova` on the PATH is the app binary, not a control CLI.** Its only subcommand is
  `kova ask`; everything else goes through the socket. Older builds started a second Kova window
  for any other word, so never type `kova list-panes`.

## The commands

| Goal | Command |
|---|---|
| Split the focused pane | `{"cmd":"split","direction":"horizontal"}` (side by side, the default) or `"vertical"` (stacked) → `pane_id`. `pane_id` does not split that pane: it opens in its tab, see the next row. To split a given pane itself, `{"cmd":"focus-pane","pane_id":N}` first, then `split` (it steals the focus; `focus-pane` back afterwards) |
| Open a pane in another tab, without showing it | `{"cmd":"split","tab_id":N,"cwd":"/abs/path","command":"…","run":true}` (or `"pane_id":P` instead of `tab_id`: the tab holding pane P, yours included; a running Kova that answers `unknown field` to it is older, use `tab_id` or `panes`) → `pane_id`, `tab_id`: last column of tab N, the user's screen and keyboard untouched. `run` presses Enter after `command`. `unknown field "tab_id"` = the running Kova is older than this: only its relaunch, by the user, brings it |
| New tab | `{"cmd":"new-tab","cwd":"/abs/path","command":"…"}` → `tab_id`, `pane_id` (`command` is only **typed** at the prompt, without Enter, exactly like `split`: see the trap below) |
| List panes / tabs | `{"cmd":"list-panes"}`, `{"cmd":"list-tabs"}` |
| Read a pane's screen | `{"cmd":"get-pane-content","panes":[42],"mode":"visible"}` (`panes` is a list or `"all"`; `"pane_id":42` works for one pane; `mode` is `visible`, `scrollback` or `all`; the answer is `{"ok":true,"data":{"panes":[ … ]}}`, where `data` is an object keyed `panes`, not the list — see [Reading `get-pane-content`](#reading-get-pane-content); each entry is `{id, text, cursor, cols, rows}`, or `{id, error:"not found"}` when the pane closed meanwhile, so read `text` through `.get`) |
| Size before reading | `{"cmd":"count-pane-content","panes":"all","mode":"all"}` (responses have no cap) |
| Type into a pane | `{"cmd":"send-keys","pane_id":42,"text":"make\n"}` (end with `\n` or it is typed, not run) |
| Wait for the command | `{"cmd":"wait-for-completion","pane_id":42,"timeout_ms":300000}` |
| Focus / close a pane | `{"cmd":"focus-pane","pane_id":42}`, `{"cmd":"close-pane","pane_id":42}` |
| Undo a close | `{"cmd":"dispatch-action","action":"reopen-closed-pane"}` — puts the last closed pane back in its slot, its agent conversation resumed |
| Resume a pane asleep since a relaunch, focus untouched | `{"cmd":"wake-pane","pane_id":42}` |
| Pause a pane's agent to free its memory (`p` in Cmd+P) | `{"cmd":"pause-pane","pane_id":42}` → `{"paused":true}`, or `{"paused":false,"reason":"working, not paused"}` (also `no agent to pause`, `paused`, `cannot resume, not paused`); refused while the agent works, so it never loses a turn. `wake-pane` resumes it |
| Layout | `resize-pane`, `swap-pane`, `move-pane`, `merge-tab`, `merge-window`, `close-tab` |
| Move panes to another tab, or gather them in a new titled tab (focus and tab on screen unchanged) | `{"cmd":"move-pane","pane_id":42,"tab_id":4}`, `{"cmd":"move-pane","pane_ids":[42,43],"new_tab":true,"title":"SOC2"}` → `tab_id`, `moved[].from_tab_id`, see [Moving panes](#moving-panes-between-tabs) |
| Names and colors | `{"cmd":"rename-pane","pane_id":42,"title":"x"}` (the field is `title`, not `name`), `set-tab-title`, `set-tab-color` |
| Any keyboard shortcut | `{"cmd":"dispatch-action","action":"equalize"}` |
| Notify, the click focuses the pane | `{"cmd":"notify","pane_id":42,"title":"Claude Code","message":"done"}` |
| Follow changes live | `{"cmd":"subscribe","events":["focus","pane-working"]}` |
| Anchors | `set-anchor`, `clear-anchors` |
| Subjects (the boxes of `Cmd+P`) | `{"cmd":"list-subjects"}`, `{"cmd":"set-pane-subject","pane_id":42,"subject":"auth"}` (`null` takes it out), `rename-subject`, `delete-subject`, `set-subject-color` (`"color"` 0..5) (all by `tab_id` + `name`) |
| Home tab (always `Cmd+1`) | `{"cmd":"set-home-tab","tab_id":3}` (`null` unmarks), `{"cmd":"set-home-topics","topics":[…]}`, `{"cmd":"get-home"}`: § "The home tab" |
| Reload the config | `{"cmd":"reload-config"}` |
| Read or set the automatic pause of idle agents | `{"cmd":"auto-pause"}` reads; `{"cmd":"auto-pause","enabled":true,"hours":2}` sets either or both and saves them to `config.toml` → `{"enabled":true,"hours":2.0}` |
| Read the frame counters (display performance) | `{"cmd":"frame-stats"}`; `{"cmd":"frame-stats","reset":true}` reads then zeroes them → tick and frame timings, frames presented / skipped / dropped, `causes` (why each frame was drawn), `panes_rebuilt`, `panes_reused`, `pane_bytes`, `overlay_bytes`, `spikes` (last 32 ticks or renders of 1 s or more, with local time, `slept` when the Mac slept during the call, and for a tick the slow `phases` that took the time) |
| Hook signals | `set-pane-status`, `mark-completed`, `mark-started`, `bell` |

- **Prefer the typed commands**, which address a pane by id. `dispatch-action` is the skeleton key
  for everything else (`navigate-left`, `minimize-pane`, `repaint-pane`, `break-pane`…) and acts on
  the focused pane; some actions open an overlay that then waits for keyboard input (`rename-tab`,
  `open-search`, `merge-tab`, `open-pane-switcher`…).
- **`command` on `split` and `new-tab` is typed, not run**, unless `split` has `"run":true`. The line waits at the new shell's
  prompt for review, with no Enter (that is what `ask` relies on to leave a `claude --resume` line
  on screen). Two consequences: the pane looks idle and holds no child process until you press it
  yourself, and a `send-keys` sent next lands **on the same line** — a `command` of `claude` plus a
  `send-keys` of `claude "summarise this"` gives `claudeclaude: command not found`. So either follow
  it with `{"cmd":"send-keys","pane_id":N,"text":"\n"}`, or leave `command` out entirely and type
  the whole line yourself with one `send-keys` ending in `\n`; that second pair is the more reliable
  one, whatever the shell.
- **`subscribe`** never gives the connection back: its answer is a snapshot (focus and every pane,
  the same objects as `list-panes`), then one JSON line per change (`focus`, `pane-status`,
  `pane-working`, `pane-open`, `pane-close`, `subjects` with the whole `list-subjects` list, and a
  `ping` after 30 s of silence). Use it to follow
  the user instead of polling `list-panes`. `events` filters the topics; an unknown name is an
  error. `focus` also says when Kova itself goes to the background (`pane: null`,
  `reason: "app-inactive"`). Open a second connection for commands. A slow client is dropped and
  resynchronizes from the next snapshot. `focus` is compared every frame, the other events come
  from a ~4 Hz sweep, so they can lag by about 250 ms.
- **`set-anchor`** puts a conversation at the head of the anchors (the section that opens `Cmd+P`
  and the target of `Cmd+A`): either a pane of this Kova (`pane_id`), or a named conversation
  (`cwd`, plus `session_id` and `agent` to reopen it, `label` for the row). It moves up without
  duplicating; the list keeps 8 and the last one falls off, its label returned in `dropped`.
  `clear-anchors` empties the list; Kova never empties it on its own.
- **`reload-config`** re-reads `~/.config/kova/config.toml` and applies its appearance half live
  (`[colors]`, `[status_bar]`, `[global_status_bar]`, `[tab_bar]`, `[bookmarks]`, the fade and
  outline of `[splits]`). Font, `[terminal]`, `[window]` and `[keys]` keep their startup values and
  come back in `needs_restart`.
- **`set-pane-status`** (`waiting` / `none`) sets the `awaiting` flag, pushed by Claude Code hooks
  (`Stop` and the permission prompt set `waiting`, `UserPromptSubmit` and `SessionEnd` set `none`).
  Kova drops it on its own when the session dies or goes back to work. `Stop` fires at the end of
  every turn, so an `awaiting` pane has not necessarily asked anything: it gave the hand back.
- **`mark-completed`** lights the pane's "finished" dot like an OSC 133;D and releases a
  `wait-for-completion`; `mark-started` clears it like an OSC 133;C; `bell` raises the bell flag
  like a BEL. Hooks use them instead of printing escapes. **Never write an escape or a BEL to the
  tty of a pane where an app runs** (`printf … > /dev/ttysNNN`): the bytes land in the middle of
  the app's own sequences and leave garbage on screen.
- **`notify`**: only `message` is required; `title` defaults to `"Kova"`, `sound` to `false`;
  without `pane_id` the click only brings Kova forward. Kova posts it itself because only Kova can
  act on the click (`terminal-notifier --execute` still uses an API macOS removed, so its command
  never runs).
- **From a pane of a library host** (an app embedding Kova), `KOVA_SOCKET` names that host: it
  answers the pane commands, `subscribe` (same events; one tab per pane, `focus` follows the
  pane that has the keyboard in the host) and `notify` (handed to the host, which posts it; an
  error when the host registered no handler). Window, layout and `ask` commands are Kova.app's.

## Moving panes between tabs

`move-pane` does it in one call, and the user's screen does not move: the tab on screen stays
on screen (a new tab is not shown), the focused pane keeps the keyboard unless it is one of the
panes leaving. Each pane keeps its process, its session, its custom title; it leaves its
subject behind.

- To an existing tab: `{"cmd":"move-pane","pane_id":42,"tab_id":4}` (or `"pane_ids":[…]`). The
  panes land, in order, as the last columns of the tab.
- Into a new tab: `{"cmd":"move-pane","pane_ids":[42,43,51],"new_tab":true,"title":"SOC2"}`.
  The tab is inserted right after the tab on screen.
- The reply gives `tab_id` (where they are now) and `moved: [{pane_id, from_tab_id}]`. Sending a
  pane back is `{"cmd":"move-pane","pane_id":42,"tab_id":<its from_tab_id>}`, nothing to compute.
  Every pane in `list-panes` also carries `tab_id`, the tab's id, which, unlike `tab` (a
  position), does not shift when other tabs open or close. Both ids are renumbered when Kova
  relaunches.
- A source tab whose every pane leaves closes (`closed_tabs: [{tab_id, title}]` in the reply);
  if it is the tab on screen, the move is refused. An error means nothing moved: every check runs
  first. A pane already in the destination is listed in `unchanged`, not an error. Everything
  must be in one window.

Inside one tab (a stacked pane to the right), there is still no direct command:
`focus-pane` N → `{"cmd":"dispatch-action","action":"break-pane"}` (N leaves for a new active
tab) → `merge-tab` from that tab back to the original (N comes back as the rightmost column) →
`focus-pane` on the pane the user was in. This path moves the user's screen; say so first.

## Reading `list-tabs`

`data` is a flat list, and each entry carries exactly `id` (stable, for `close-tab`), `window`,
`tab_index` (the position in that window's tab bar), `title`, `pane_count`, `focused_pane_id`,
`active` (only the key window's tab), `has_bell`, `has_completion`, `has_running`. A tab has **no**
`cwd`, `focused` or `index`: those are pane fields, and one tab's panes can sit in different
directories — read `cwd` from `list-panes`.

## Reading `get-pane-content`

The answer is `{"ok": true, "data": {"panes": [ … ]}}`: here `data` is an **object keyed `panes`**,
the opposite of `list-panes` just below, so iterating `data` itself yields the string `"panes"` and
dies on `.get`. Each entry is `{id, text, cursor, cols, rows}`, or `{id, error}` for a pane that
closed meanwhile:

`printf '%s' '{"cmd":"get-pane-content","panes":[N],"mode":"visible"}' | nc -U "$KOVA_SOCKET" | python3 -c 'import json,sys; [print(p.get("text") or p.get("error")) for p in json.load(sys.stdin)["data"]["panes"]]'`

`mode: "all"` is scrollback plus the grid. Neither of them holds the conversation of a pane whose
app runs in the alternate screen (Claude Code): for that, see the "Read pane N" section below.

## Reading `list-panes`

The answer is `{"ok": true, "data": [ … ]}`: `data` is a flat list of pane objects, not a dict.
To find pane N:
`printf '%s' '{"cmd":"list-panes"}' | nc -U "$KOVA_SOCKET" | python3 -c 'import json,sys; print(next(p for p in json.load(sys.stdin)["data"] if p["id"]==N))'`.

Several fields come back as an explicit JSON `null`, never an omitted key: `agent`,
`agent_session_id`, `claude_session_id`, `peer_name`, `subject` and `claude_config_dir` are
`null` on a bare shell, and `title` can be `null` too. So `p.get('title', '')` still returns
`None` and slicing it raises `TypeError: 'NoneType' object is not subscriptable`: write
`(p.get('title') or '')`, the same form as for the other optional fields.

Each pane carries `id`, `window`, `tab`, `cwd`, `title`, `focused`, `pid`, `child_processes`,
`is_idle` (no child process: free for a new command), `minimized`, and:

- `working` tracks activity from the live terminal title spinner (Claude Code or Codex)
  or a program reporting `state=working` over OSC 7501.
- `background_work` means the agent rests at its prompt while shells it started still run
  (Claude's registry says `shell`). Cmd+P → `w` includes either kind of work and foreground
  programs such as `make` or `codex exec`. An idle interactive Codex client stays out of
  the list even when `agent` is null because Kova could not identify the conversation.
- `awaiting`, `awaiting_since`, `awaiting_seen`: the pane declared it waits for the user (see
  `set-pane-status`), since when, and whether it has already been looked at on this Mac since. A
  client walking waiting panes must honor `awaiting_seen`, or it offers panes already read.
  `awaiting` shows nowhere in Kova's UI: it is an IPC field. What `Cmd+J`, the switcher's `Tab`
  and the `●N` counter walk is unread output (a bell, a finished command).
- `agent` (`"claude"`, `"codex"`, `"pi"`, `"omp"`, `"tazu"` or `null` for a bare shell), `agent_session_id`
  and `agent_session_name`: the conversation in the pane, whatever the agent. For Codex the name
  comes from `~/.codex/session_index.jsonl`; for Pi it is the title Pi shows in `/resume` — the
  latest `/name`, else the first message of the conversation — read from the transcript. omp's name
  is its `type: "title"` slot, else the latest `/rename`, else the first message. A Codex session
  resumes with `codex resume <id>`, a Pi one with `pi --session <id>`, an omp one with
  `omp --resume <id>`, a Tazu one (Mickael's own agent, `~/projects/perso/tazu`) with
  `tazu --resume <id>`, and none is reachable through `ListAgents` / `SendMessage`. Tazu
  is a Python program, so Kova recognises it by its arguments (`…/bin/tazu` or
  `-m tazu`) and names its conversation exactly like omp, through the journal
  (`<data dir>/sessions/<id>.jsonl`, `~/.tazu` by default) it holds open for writing; its name is
  the latest `{"type":"title"}` entry, else the first message. Its commands carry `TAZU_SESSION_ID`,
  which is how `kova ask` finds the conversation. Closed Tazu conversations are searchable in
  Cmd+P like the others (a sub-agent run's journal is left out). Pi writes no file
  per process: its conversation is matched by directory and start time, so two `pi` panes that
  resumed older conversations in the same directory can come out identical — when the snapshot
  hands both the same id, both keep their last command and come back as a bare `pi`. A `pi` started
  with `--no-session` or `--session-dir` is not detected at all. omp holds its journal open, so its
  pane is matched exactly through that file descriptor; failing that, only a transcript created the
  instant the process started names it. A fresh `omp` whose transcript does not exist yet answers
  no conversation — it never inherits the newest file of its directory, which used to make a brand
  new pane look like a duplicate of the pane next door, and the window closed it (27/10/2026).
  `omp --no-session` is not detected. **A pane the snapshot left unnamed still comes
  back**: the title omp writes on the terminal is saved with the pane, and when it matches exactly
  one transcript of that directory and the pane's last command is still `omp`, the restore resumes
  that conversation (`recover_agent_sessions_by_title` in `session.rs`). A title two conversations
  share names neither.
- With a shared Codex app server, Kova identifies a live conversation by its terminal title
  and full working directory among the server's open transcripts. Without a usable title,
  an explicit `codex resume <id>` can identify an open conversation. When restoring a pane
  saved with only `codex`, Kova checks the title against `~/.codex/session_index.jsonl` and
  the directory against the transcript in `~/.codex/sessions/`. A missing or ambiguous match
  leaves the command waiting for Enter.
- `claude_session_id` (what `claude --resume` takes) and `claude_session_name` (the `/rename`
  name, `null` until there is one): Claude only, `null` on a Codex, Pi, omp or tazu pane so that a client
  passing it to `claude --resume` never gets an id Claude cannot open. **This id is the only
  identifier that outlives the pane**: the pane id dies with its tab, and a directory is shared by
  every conversation of the same repo. Key on it (`agent_session_id` for the other agents).
- `peer_name`: **the `SendMessage` address** of the pane's Claude session, the name `ListAgents`
  shows. To talk to a pane's session, take its `peer_name` and pass it as is to `SendMessage`,
  never `send-keys` (typed text is not submitted the way a message is). It carries the name Claude
  Code derived from the directory even before any `/rename`, which `claude_session_name` does not.
  `null` for Codex, Pi, omp, tazu, and for a pane without Claude.
  **A `peer_name` containing `@` is unreachable**: `SendMessage` rejects it ("to must be a bare
  teammate name") and `claude_session_id` is rejected too. No address works for that session; say so
  instead of retrying, and ask the user to `/rename` it without `@` (or answer through the user).
- **A `null` `agent` does not prove a bare shell.** A pane with a meaningful `title` (not the directory name)
  and `agent: null` may be a live or dormant session: read `dormant_session_id` (below) and the pane content
  (`get-pane-content`) before deciding no session exists, and before asking or opening a second pane for it.
- `dormant_session_id`: **after a Kova relaunch, a restored agent resumes only once its pane is
  on screen in the active tab** (or on `wake-pane`). Until then the pane is a bare shell with this
  field set, and `agent`, the session ids and `peer_name` are `null`: the session is not in
  `ListAgents`, so `SendMessage` cannot reach it. To talk to it, `wake-pane` first, then wait for
  its `peer_name` in `list-panes`. Never `send-keys` into a sleeping pane: it cancels the resume
  for good and leaves a bare shell.
- `paused`: the user paused this pane (`p` in Cmd+P) to free what its agent held. Its conversation
  is in `dormant_session_id` and it is **not** woken by being shown, nor by a relaunch. Leave it
  paused: `wake-pane` resumes it, so only do that when the user asks for that conversation.
  `auto_paused` true means Kova paused it itself after `auto-pause` hours idle; the user focusing
  the pane resumes it, so leave it alone too.

**Kova can restart under a running session, and pane ids do not survive it.** The user relaunches
it (after a build, for instance) while sessions run in its panes; the tabs come back, but every
pane gets a new id, numbered afresh at launch, and its agent sleeps until shown (see
`dormant_session_id`). A pane id or a `#N` the user named before the restart can then point to
another pane or to nothing. Never reuse one across a restart: list the panes
again and find the pane by its conversation, `claude_session_id` or, while it sleeps,
`dormant_session_id`.

The conversation name outranks the pane's custom title in `Cmd+P`, open-pane search, the IPC
`title` and automatic tab titles; an explicitly renamed tab keeps its title. A `/rename` in the
focused pane also emits a `focus` event with `reason: "session"`.

## Subjects

Both directions of `split` inherit the focused pane's subject, even with a different `cwd`.
Splitting an unfiled pane leaves the new pane unfiled. Within a tab, `list-panes` follows
the layout in column then row order. Members of each subject stay together in the same
order as in the full `Cmd+P` list. When swapping columns across groups, `swap-pane`
moves columns linked by a subject together.

A subject is a named group of panes inside one tab, drawn in `Cmd+P` as a box under its name
(`Cmd+→` files the selected pane, `Cmd+←` takes it out), and on screen as a colored band naming it
over its panes, in a strip under the tab bar (only in a tab where a pane is filed: it costs a row). Each pane of `list-panes` carries
`subject` (its name, or `null`). `list-subjects` answers `.data` as a bare array (not `.data.subjects`; `jq '.data.subjects'` fails with "Cannot index array"), one entry per subject: `tab_id`,
`window`, `tab_index`, `name`, `color` (tab palette index, drawn at random at creation, then kept),
`pane_ids`, in the order `Cmd+P` draws the boxes (the user changes a color by right-clicking the band
or pressing `c` on the header in `Cmd+P`; `n` on the header or on a member opens a new pane in that
box, where its columns end and in its first member's directory); an empty subject
has `pane_ids: []`. A subject belongs to its tab: the same name in two tabs is two subjects, so
`rename-subject` and `delete-subject` take the `tab_id` from `list-subjects`. `set-pane-subject`
creates the subject in the pane's tab when the name is new (`created: true`), and moves a pane that sits away from the subject's members right after the last one; a merge by `rename-subject` does the same for the renamed panes. `delete-subject`
asks nothing, unlike `Cmd+⌫` in `Cmd+P`: the panes stay open, out of any box. To follow changes,
`subscribe` to `subjects`: each event carries the whole list again.

## The home tab

One tab can be the home tab (`list-tabs` → `home: true`): always first, so `Cmd+1` shows it, with a
single pane and a column on its left. The column lists the pane the user just left, the topics the
tab's agent declared, and the panes waiting unseen. A click on a row goes to that pane.

If you are the agent of that tab, declare your topics each time what you talk about changes, before
ending your turn, whole list each time:

```bash
printf '%s' '{"cmd":"set-home-topics","topics":[{"label":"Search bug: tests to approve","session_id":"<claude_session_id>","current":true},{"label":"Billing","session_id":"<id>"}]}' | nc -U "$KOVA_SOCKET"
```

- Take `session_id` from `list-panes`: `agent_session_id`, or `dormant_session_id` for a pane asleep.
  `pane_id` works too, for a pane with no conversation. 12 topics at most, one `current`, labels are
  cut at 80 characters.
- Read `unresolved` in the answer: those labels name a conversation no open pane has.
- It never moves the user's screen. `get-home` returns the rows as shown.
- **`split` without `tab_id` fails while the user is on the home tab** (it acts on the tab on
  screen). Give the `tab_id` of the right tab: nothing moves on screen.
- `close-pane`, `close-tab`, `merge-tab` and `move-pane` refuse to touch it.

## Anchors and bookmarks, as the user sees them

- `Cmd+Shift+A` anchors the focused pane's conversation (`~/.config/kova/anchors.json`, 8 at
  most); `Cmd+A` goes to the first anchor, to the pane holding it or by reopening the conversation.
  `Cmd+P` opens on an "Anchors" section listing them whether or not a pane holds them. A
  conversation both anchored and bookmarked shows only under the anchors.
- `Cmd+B` bookmarks the focused pane's conversation (`~/.config/kova/bookmarks.json`); `Cmd+P`
  lists bookmarks at the end, grouped by directory. Enter jumps to the pane if it still runs,
  otherwise reopens the conversation in its project and runs its resume line. A conversation
  started by a launcher with its own `CLAUDE_CONFIG_DIR` (`~/.claude-<name>`) is saved with that
  dir and launcher and reopens through the launcher (`<launcher> --resume <id>`); the last
  launcher seen per config dir is kept in `~/.config/kova/launchers.json`, which the search
  palette also uses to reopen a closed conversation of that dir. `Cmd+⌫` on a
  bookmark row removes it after a confirmation. Kova does not check that the transcript still
  exists: Claude Code deletes transcripts idle longer than `cleanupPeriodDays`, and such a bookmark
  reopens on an error.
- **A launcher that sets variables a Claude session depends on** (a bot started with its own
  env) loses them when a Kova restart resumes the pane with a bare `claude --resume <id>`. To be
  reopened through itself instead, the launcher puts `KOVA_RESUME_VIA_LAUNCHER=1` in the
  environment of the `claude` it starts: Kova reads it from that process at snapshot time, and the
  restore (and a pause) types the pane's last command, stripped of its session flags and prompt,
  plus `--resume <id>` (and the restart notice as a last quoted argument). So the launcher must
  pass `--resume <id> [prompt]` on to Claude Code. Falls back to the plain line when the last
  command is not a plain launcher call (pipeline, env prefix, `$`, quotes).
- Inside `Cmd+P`, `Cmd+Shift+A` and `Cmd+B` toggle the selected row without an alert.

## "Read pane N" = read its whole conversation, not its screen

When the user works in Claude Code sessions, a pane is a conversation, and "read pane N",
"what is going on in that pane", "pick up that thread" mean **the whole conversation**, not the few
lines still on screen.

**`get-pane-content` cannot do it, and that is not a Kova bug.** Claude Code runs in the alternate
screen (`\x1b[?1049h`). There, a line scrolling off the screen is never pushed to the scrollback:
`src/terminal/mod.rs` only does it `if top == 0 && !self.in_alt_screen`, and `build_text` knows
`scrollback` and `grid`, never `alt_grid`. A `mode: "all"` that returns 3,000 characters for an
hour-long conversation is the screen, not a full dump.

The recipe:

```bash
# 1. pane → session
printf '%s\n' '{"cmd":"list-panes"}' | nc -U "$KOVA_SOCKET" |
  jq -r '.data[] | select(.id==42) | "\(.claude_session_id) \(.cwd) \(.claude_config_dir)"'
# 2. transcript: ~/.claude/projects/<dir>/<session_id>.jsonl (<claude_config_dir>/projects/… when
#    that field is not null: a session started with its own CLAUDE_CONFIG_DIR), where <dir> is the directory the
#    conversation started in with every non-alphanumeric character turned into "-"
#    (/Users/me/projects/app → -Users-me-projects-app). Usually the pane's cwd; if the file is
#    missing, look for <session_id>.jsonl under ~/.claude/projects/.
# 3. read the turns: the "text" blocks of user and assistant messages. The body of an invoked
#    skill arrives as a user message and weighs a lot: skip it.
```

**"Which open sessions talk about X"** = one call, not a hand-written loop over the transcripts:
`python3 ~/projects/perso/kova/scripts/grep-sessions.py '<regex>'`. It searches only what was
written (user prompts, assistant text), skips task notifications, cross-session messages,
compaction summaries and skill bodies (they repeat the same words in every session), skips the
calling session, and prints per pane the user hits plus the last assistant hits. `--json` for
the raw list, `--all` for every assistant hit.

**"Which pane is at X"** = `find-panes.py '<regex>'` (above), which answers with the pane id and its
conversation; then step 1 of the recipe above reads that conversation. Do not start from a loop over
`/tmp/kova-*.sock` typed by hand.

`get-pane-content` stays the right answer for an ordinary shell pane (a running command, an output
to reread) and for the last screen of a Claude pane when what you want is precisely what is shown
right now (a question waiting on screen).

## "Merge pane N" = bring its conversation here, so it can be closed

1. Read the whole conversation (recipe above). Never the screen. A long session easily weighs
   200 KB of text once the turns are extracted, far above what one `Read` returns (about 25k
   tokens): extract the turns into a file, check its size (`wc -c`, `wc -l`), list the turn
   headers with their line numbers, then read it in slices of a few hundred lines. Skipping
   `tool_result` blocks and skill bodies keeps the file small; agent results arriving as
   `<task-notification>` user messages are part of the conversation and are read too.
2. Report here in short prose: what was said and decided, new facts (in the user's words when they
   matter), drafted texts, what is still open. Not a turn-by-turn summary.
   ⚠️ **The transcript only says what that session saw, not the state of the world now.** Anything
   outside the conversation (a message sent or not, a task created or not, a PR merged, a file
   committed) is re-read at the moment you report it, and the command you ran is cited in the
   same sentence; otherwise the sentence says "not verified". A pane's "proposed, not created" or
   "drafted, not sent" may have changed since, in another session or by the user's own hand.
3. Say in one line what is written nowhere else: once the pane is closed, this conversation is the
   only one that carries it. That line is a state claim too: check it (git status of the files the
   session wrote, the task list, the channel) before writing it.
4. Never close the pane yourself (`close-pane` only if asked), and never write into that pane's
   session.

## Asking the user — `kova ask`

```bash
kova ask "Deploy to staging?" --actions OK,KO      # Bash tool: timeout 600000
```

A card shows the question in the corner of the screen and the answer comes back on stdout: the
action, or `action: text` when the user typed something.

- Exit 0: answered. Exit 2: no answer within the timeout (540 s by default inside a Claude Code
  conversation); **end your turn**: Kova delivers the late answer to the conversation itself, typed
  into its pane, after a routine still running there, or by reopening it in a new tab with the
  agent's own resume line (`claude --resume`, `codex resume`, `pi --session`, `omp --resume` or `tazu --resume`).
  It arrives as a message starting with `[Kova] The user answered your question`.
- Exit 3: the user wrote in the conversation instead (a `UserPromptSubmit` hook runs
  `kova ask --withdraw --session -`). Their message is the answer: end your turn. The card stays,
  greyed note and a `Dismiss` button added; if they still click an answer there, it arrives later
  as a `[Kova] The user answered your question` message, like a late answer.
- Exit 4: the user paused the cards ("Not now" on a card: 20 min, 1 h or 3 h, or
  `kova ask --dnd`). They are not available: do not disturb them. Your question is kept and shows
  when the pause ends; its answer arrives later as a `[Kova] The user answered your question`
  message. Do not ask again, do not fall back to asking in your text: end your turn.
- Exit 1: an error, or Kova quit while you waited (the question comes back at the next launch). If
  the message says the running Kova "predates `ask`", it learns the command at its next launch.
- **Check the pause before work that would end on a card**: `kova ask --dnd` prints
  `paused until HH:MM (N question(s) waiting)` and exits 4 while the user paused the cards,
  `not paused …` and exit 0 otherwise. Paused = not the moment: keep the decision for later rather
  than preparing a card nobody will see. Only the user pauses: never set or end the pause yourself
  (`kova ask --dnd 20`, `--dnd off`) unless they ask.
- **Outside a Claude Code conversation there is no default timeout and no late delivery.** Only a
  `CLAUDE_CODE_SESSION_ID` lets Kova deliver an answer later; a script, or a harness that does not
  export it, leaves the wait unlimited, so the call is killed by whatever wraps it: no exit code,
  no answer, the card still on screen. Pass `--timeout` yourself, below that caller's cap (a Bash
  tool caps at 600 s: `--timeout 540`). Its exit 2 then says the answer stays in Kova's log
  alone: do not end the turn as if it would arrive.
- **The card adds an "Other" button after your actions whenever it has a text field** (not with
  `--no-input`, nor on the lone default "Reply"): don't list it yourself. Text typed and sent with
  Enter goes out as `Other: <text>`, so a free answer never reads as one of your choices. Read
  `Other: …` as the user's own answer, not a pick.
- **Break a long question into short lines**: one idea per line, a blank line between blocks, a
  list as one item per line. The card shows line breaks as they are, but only real ones: inside
  `"…"` a `\n` stays a backslash and an `n` on the card. Put actual line breaks inside the quotes,
  or use `$'Sort done.\n\nArchive 8: …\nKeep 15: …\n\nGo?'`.
- `--no-input` (buttons only), `--from <name>` (name on the card), `--json`, `--socket <path>`.
  Outside a Kova pane the client finds Kova.app's socket on its own; from a pane of a library host
  (an app embedding Kova), it falls back to Kova.app too.
- Pending questions can also be listed and answered over the socket, for a remote client:
  `{"cmd":"list-asks"}` returns `data.asks` (each question whole, plus `card_version` and
  `buttons`, the button labels the card shows — a list of **strings**, not objects, while the
  question's own `actions` stays the asker's raw list), and
  `{"cmd":"answer-ask","id":"<uuid>","action":"OK","text":"…"}` answers exactly like a click. **A
  session never answers in the user's place**: these two are for the user's other devices, not for
  an agent.
- **The card is visible to anyone looking at the screen.** Never put private content on it
  (health, intimate matters, other people's affairs, secrets). For those, ask in the text of your
  reply, inside the pane, which the user can hide.
- Several questions waiting: the card shows `n / N` with `‹` / `›` (⌘[ / ⌘]) to browse; browsing
  answers nothing.

### Decision cards — `kova ask --card`

When the user needs context to decide (who asked, the thread, the exact draft) and buttons that
*do* something, send a structured card instead of one line:

```bash
kova ask --card card.json            # or: kova ask --card - < card.json ; Bash timeout 600000
kova ask --update <question id> --card card.json   # replace your card; its version goes up
kova ask --withdraw-id <question id>               # take one question back
kova ask --dnd                                     # is the user paused? exit 4 = yes, not now
```

- The card is JSON: `version` 1, `title` (≤ 120 chars), optional `subtitle`, `blocks` (1–20:
  `text` with `**bold**` `_italic_` `` `code` `` `[label](https://…)`, `quote` with `author` /
  `time`, `code` with `label` for exact text (a `code` block accepts only `type`, `text`, `label`: no `language`, which is refused `unknown field blocks[i].language`), `fields` key/value rows (`{"type":"fields","items":[{"key":…,"value":…}]}`: the list key is `items`, not `fields`), `divider`, `context`),
  `actions` (1–6: `id` `[a-z0-9_-]`, `label` ≤ 24, `style` `primary`|`default`|`destructive`,
  `needs_input`: requires the card-level `input`), card-level `input: {"placeholder": …}` (the one
  text field; **required as soon as any action has `needs_input: true`**, else the card is refused with
  `needs_input without input`). Full format and errors:
  `docs/decision-cards-spec.md`. A malformed card is refused at once with its first error, exit 1.
- No `Other` button on a card: add a `needs_input` action (plus the card's `input` field) if a free answer makes sense. Every answer
  carries the field's text. The answer prints as `<action id>` or `<action id>: <text>`; `--json`
  adds `card_version`. A late one arrives as `[Kova] The user answered your card "<title>" (v<n>): …`.
- **The user can edit every `code` block on the card**, and the answer always carries his version:
  Kova writes each code block's final text, edited or not, to a file and appends to the answer one
  `[block <i> "<label>" edited by the user|unchanged: <absolute path> sha256 <hex>]` per block
  (`--json`: `blocks: [{block, label, file, sha256, edited}]`). **Whatever you send or act on next is
  that file, byte for byte, never your own copy of the draft**, even when it says `unchanged`.
- If you `--update` a card and get `no such question`, the user already clicked an older version:
  ignore that answer if its `card_version` is lower than what you sent, and ask again.
- **Grant action** (Claude Code askers only, at most one, plus at least one other action): a button
  that authorizes ONE outbound send of exactly the bytes shown in a `code` block. Write the payload
  to a file (LF only, no trailing newline: `printf '%s'`, never `'%s\n'`, or the hash covers a `\n`
  the block lacks), put that file's bytes as is in the `code` block, and declare on the action
  `"grant": {"kind": "outbound", "target": "slack:<channel>/<thread_ts or ->",
  "payload_sha256": "<sha256 of the file>", "payload_block": <0-based index of the code block in `blocks`>}`
  (the index counts every entry of `blocks`, `context` and `fields` included, and the first block is 0; a 1-based count is refused `payload_block out of range`). Kova
  refuses the card if the hash does not match the block. Only a click (or ⌘Return) grants, and the
  grant authorizes the payload block **as the user left it**: on that answer, send the block's file
  from the answer (path and `sha256` there; your own file only matches when the text is unchanged)
  with the machine's grant-aware sender (`skill/LOCAL.md` names it and
  its exact form), alone on its command line, from the same conversation, within 24 h. Kova only
  writes the grant; the machine's outbound gate decides. `answer-ask` can never trigger a grant
  action.
- `update-ask` / `withdraw-ask` over the socket need your `session_id` (the asker's); the CLI reads
  it from the environment.
### Views in your pane — `kova ui`

When the user should decide on several things while talking to you (a batch of drafts, a table,
a dashboard), show them in your own pane instead of one corner card per question:

```bash
kova ui show --view view.json                 # docked at the bottom of your pane; prints {"view_id","pane_id"}
kova ui show --placement pane-right --view -  # or in a pane of its own beside yours (pane-down, dock-right)
kova ui wait <view_id> --timeout 540          # one click as JSON on stdout (exit 2 on timeout)
kova ui card <view_id> <card_id> --card c.json   # replace a card after acting on its click; --remove to drop it
kova ui update <view_id> --view view.json     # replace the whole view
kova ui close <view_id>
```
A view whose document has `"close_when_empty": true` closes itself when its last card is removed (by `kova ui card … --remove` or a `kova ui update` with no cards; the reply carries `"closed": true`, no `closed` event follows). Without it an empty view stays on "Nothing to decide": right for a board that lives across passes, wrong for a one-shot list of drafts.
There is no `kova ui list`: to find the views already open, read the `list-panes` socket command and keep the panes with `"kind": "ui"` (`docs/pane-ui-spec.md` § 3.2).
`kova ui close` answers "no such view" when the user already closed it: harmless, the view is gone, do not retry. A grant attached to a card dies with its card or view, so launch the send the click authorizes before removing or closing anything.


- A view is `{"version":1,"title":…,"cards":[{"id":"draft-a","card":{…}}]}`, each card the
  document of `kova ask --card` (same blocks, actions, text field, grant). Four more blocks exist
  for views and cards: `table` (`columns`, `rows`), `bars` (`items` of `{label,value}`, `unit`),
  `sparkline` (`values`, `label`), `progress` (`value` 0–1, `label`).
- A click is `{"view_id","card_id","action","text","card_version","blocks"}`. When you are not in a
  `kova ui wait`, it arrives in the conversation as
  `[Kova] UI "<view>", card "<card>" (v<n>): <action>[: <text>]`, followed by one
  `[block <i> "<label>" edited by the user|unchanged: <absolute path> sha256 <hex>]` per `code`
  block; the user closing the view arrives as `[Kova] UI "<view>" was closed by the user`, only while your
  conversation still runs in a pane (closing your own pane ends it, nothing is reopened for that).
- **The user can edit every `code` block of a view's cards**, as on the ask card: the click names a
  file holding each block's final text (`blocks: [{block, label, file, sha256, edited}]`).
  **Whatever you send or act on next is that file, byte for byte, never your own copy**, even when
  it says `unchanged`; a grant (Post) authorizes the edited bytes, so your own file is refused by the
  gate once the user changed a word. Replacing a card keeps a text the user is typing
  and has not sent (matched by the `code` block's `label`: keep the label stable); once clicked, your new version shows its own text.
- **After a click, update or remove that card** (`kova ui card …`): its buttons stay locked with a
  spinner until you do (10 minutes at most). Replace it with the outcome ("Posted ✓") rather than
  leaving it as it was. Do the send before replacing **or removing** (`--remove`) a card that
  carries a grant: either one deletes the unused grant, and the send is then refused by the gate.
- `--size` is the view's share, 0.2 to 0.7: of your pane for a docked view (default 0.4), of the
  room your pane had for `pane-right` / `pane-down` (default 0.5). The terminal keeps at least
  20 × 6. Once the user drags the edge, a later `kova ui show` keeps their size.
- Only the agent running in the pane may show, update, wait on or close its views; the CLI finds
  the pane from `KOVA_PANE_ID`. `list-panes` marks a UI pane `"kind": "ui"`: it has no terminal.
- Protocol: `docs/ipc.md` § `ui-show`…; spec: `docs/pane-ui-spec.md`; code: `src/ui_board.rs`,
  `src/pane_ui.rs`, `src/window/dock_view.rs`, `src/ui_cli.rs`.
- Protocol: `docs/ipc.md` § `ask`, `list-asks`, `answer-ask`, `update-ask`, `withdraw-ask`; spec:
  `docs/decision-cards-spec.md`; code: `src/ask.rs` (logic, delivery, client),
  `src/decision_card.rs` (card format, validation, markup, grants) and `src/ask_card.rs` (the card).

## Another Mac — `kova link`

The user's Macs can be linked to each other, over a cable or Wi-Fi. `kova link list` names them and
says which are reachable; `kova link --help` has the rest, `docs/link.md` the details.

```bash
kova link run <mac> 'command'                   # input, outputs, exit code, as ssh; no terminal
kova link ipc <mac> '{"cmd":"list-panes"}'      # that Mac's Kova socket
rsync -a -e 'kova link run' <mac>:src/ dst/     # never user@<mac>
```

A link command failing by itself exits 255. Pane ids belong to the Mac they come from. What you may
not do here without being asked (closing panes, typing in them, stopping processes) holds there too.
Making an invite gives another machine full access to this one: only when the user asks for it.

## Traps and rules of conduct

- `wait-for-completion` needs something that marks the end: shell integration emitting OSC 133 for
  a shell (Starship, Powerlevel10k and most prompt frameworks do), the `Stop` hook's
  `mark-completed` for a Claude session; without it, it always times out. The flag stays set until
  the next start (OSC 133;C, `mark-started`, or a `send-keys` containing a newline), so two waits
  in a row without a `send-keys` both return `completed: true`. The right pattern is `send-keys` →
  `wait-for-completion`, and it works on a Claude pane too.
- Kova's socket uses the key `cmd`; do not mix it up with other apps' sockets that use `command`.
- **Do not steal focus without being asked.** Creating a pane, focusing one, or dispatching an
  action interrupts whatever the user is typing. Read state freely; act on the layout when asked.
- **Never type into a live Claude session to test something**: it injects text into a real
  conversation. Create a dedicated pane. More generally, do not close or type into a pane you did
  not create without the user's say.
- A command that starts a long-lived process (dev server, watcher) in a pane is still a process the
  user has to know about: say what you launched and where.
