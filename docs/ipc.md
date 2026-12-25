# IPC

Kova exposes a Unix-socket JSON API for external scripting — listing panes, spawning splits, sending keystrokes, capturing pane content, waiting for command completion. This turns Kova from "a terminal with splits" into a programmable substrate (e.g. orchestrating Claude Code agents in dedicated panes).

## Connection

Each running Kova process listens on its own socket:

```
/tmp/kova-{pid}.sock
```

Permissions are `0o600` (owner-only). The socket is removed automatically when the app exits.

Inside any pane spawned by Kova, two env vars are set:

| Variable | Value |
|---|---|
| `KOVA_SOCKET` | absolute path to that Kova's socket |
| `KOVA_PANE_ID` | numeric ID of the pane the shell is running in |

So a script running inside a pane can self-identify and address its own Kova:

```bash
echo "{\"cmd\":\"list-panes\"}" | nc -U "$KOVA_SOCKET"
```

## Wire protocol

- One request per line: a single JSON object terminated by `\n`.
- One response per request: a single JSON object on its own line.
- Multiple requests can be pipelined on the same connection.
- Each line is capped at **64 KB** on the request side. Responses have **no cap** — `get-pane-content` can return arbitrary size.
- One command escapes that shape: [`subscribe`](#subscribe--stream-state-changes-as-they-happen) turns the connection into a one-way event stream. After its response, Kova pushes one line per state change and never reads that connection again.

### Response envelope

Every response uses the same wrapper:

```json
{ "ok": true,  "data": <command-specific payload> }
{ "ok": false, "error": "<message>" }
```

### Common errors

| `error` | When |
|---|---|
| `invalid JSON: ...` | malformed request |
| `missing "<field>" field` | required field absent |
| `unknown command: <x>` | typo in `cmd` |
| `unknown field "<key>" for command "<cmd>" (accepts: …)` | a field not accepted by that command; the message goes on to list the fields it does take (see below) |
| `pane <N> not found` | unknown pane ID |
| `tab <N> not found` | unknown tab ID |
| `request too large` | line exceeded 64 KB |
| `timeout waiting for response` | main thread didn't reply within the connection deadline |

Field validation is **strict**: every command accepts only its documented fields
(plus `cmd`). Any other top-level key is rejected with `unknown field "<key>" for
command "<cmd>"`, followed by the fields the command does take (`accepts: panes, mode,
trim_trailing_blank_lines`) or `accepts no field besides "cmd"` — so a typo or a field
meant for a different command fails loudly, names the right one instead of making the
command do something else.

## Commands

### `split` — split the focused pane

```json
{ "cmd": "split", "direction": "horizontal" | "vertical",
  "command": "<optional shell cmd>", "cwd": "<optional absolute path>",
  "tab_id": <optional int>, "pane_id": <optional int>, "run": <optional bool> }
```

- `pane_id` stands for the tab holding that pane: same behaviour as `tab_id` (which cannot be given with it). It opens a last column, not a neighbour of that pane.

- `tab_id` opens the pane in that tab instead, in whichever window it is, as its last full-height column. Nothing the user sees or types into changes: the tab on screen, the keyboard focus and the focused pane of that tab all stay. This is how an agent starts work beside the panes of a subject while the user is elsewhere. `direction` can then only be `horizontal`, and the new pane is unfiled. The home tab is refused, and so is a tab still being restored at launch.
- `direction` defaults to `horizontal`.
- `cwd` falls back to the CWD of the focused pane (of that tab, with `tab_id`).
- Both directions inherit the focused pane's subject, even with an explicit `cwd`. Splitting an unfiled pane leaves the new pane unfiled.
- If `command` is provided, the new shell **types it at its prompt without pressing Enter**, once the shell is ready: the line waits for review (this is what `ask` relies on to leave a `--resume` line on screen). Send `{"cmd":"send-keys","pane_id":N,"text":"\n"}` to run it. An Enter sent before the line appears would reach the shell first. `"run": true` has Kova press Enter itself at the right moment; it is refused without a `command`.

Response: `{ "data": { "pane_id": <new-id> } }`, plus `tab_id` when one was given.

---

### `new-tab` — open a new tab

```json
{ "cmd": "new-tab", "cwd": "<optional>", "command": "<optional>" }
```

`command` is typed at the new shell's prompt without Enter, exactly like `split` above.

Response: `{ "data": { "tab_id": <int>, "pane_id": <int> } }`

---

### `list-tabs` — enumerate every tab across every window

```json
{ "cmd": "list-tabs" }
```

Response: `{ "data": [ { ... }, ... ] }` where each entry has:

```json
{
  "id": 7, "window": 0, "tab_index": 2,
  "title": "build watch",
  "pane_count": 3,
  "focused_pane_id": 42,
  "active": true,
  "has_bell": false,
  "has_completion": false,
  "has_running": false,
  "home": false
}
```

`id` is the stable tab ID (use for `close-tab` / `merge-tab`; note `set-tab-title` is addressed by `pane_id`, not tab ID); `tab_index` is the positional index in its window's tab bar (changes when tabs are reordered/closed). `active: true` only on the tab of the key window.

---

### `list-panes` — enumerate every pane across every window

```json
{ "cmd": "list-panes" }
```

Response: `{ "data": [ { ... }, ... ] }` where each entry has:

```json
{
  "id": 42, "window": 0, "tab": 3, "tab_id": 7,
  "cwd": "/path", "title": "...",
  "focused": true,
  "pid": 12345,
  "child_processes": [ { "pid": 67890, "name": "node", "version": null } ],
  "is_idle": false,
  "working": true,
  "background_work": false,
  "awaiting": false,
  "awaiting_since": null,
  "awaiting_seen": false,
  "minimized": false,
  "agent": "claude",
  "agent_session_id": "0b6f…",
  "agent_session_name": "subscribe on the Kova side",
  "claude_session_id": "0b6f…",
  "claude_config_dir": null,
  "claude_session_name": "subscribe on the Kova side",
  "peer_name": "subscribe on the Kova side",
  "dormant_session_id": null,
  "subject": "auth",
  "created_at": 1797235200,
  "paused": false,
  "auto_paused": false
}
```

`tab` is the tab's position in its window's tab bar, which shifts when another tab opens or closes; `tab_id` is the tab's id (the `id` of `list-tabs`), which does not. Note a pane's `tab_id` before moving it and `move-pane` sends it back there. Like pane ids, tab ids are numbered afresh on a Kova relaunch.

`is_idle` means the shell has no child process — useful to check whether a pane is "free to receive a new command".

`child_processes[].name` is the program's name as it was invoked (argv[0], what `ps` shows), not the kernel's `p_comm`. The difference matters for anything installed under a versioned filename: Claude Code's binary is `~/.local/share/claude/versions/2.1.226`, so `p_comm` there is `2.1.226` and the name would say nothing about which program is running. `version` carries that number when the executable's own filename is one, and is `null` otherwise — so a Claude Code pane reads `{"name": "claude", "version": "2.1.226"}`.

`claude_session_id` is the id of the Claude Code conversation running in the pane — the argument `claude --resume` takes — and `claude_session_name` is the name its `/rename` set (`null` until the user sets one). Both are `null` in a pane with no Claude session. They are read from `~/.claude/sessions/<pid>.json`, on the same throttled probe as the rest, and they matter because **the id is the only identifier here that outlives the pane**: a client tying a pane to a subject must key on it rather than on `id` or `cwd`. A pane id dies with its tab and does not survive a Kova relaunch either (every restored pane is numbered afresh, so an id noted before the relaunch may name another pane), and a directory is shared by every unrelated conversation started in the same repository. The name also appears inside `title`, but only as one candidate among five (see `display_title`), where it cannot be told apart from an OSC title or a directory name.

`claude_config_dir` is the `CLAUDE_CONFIG_DIR` the pane's Claude session runs under when it is not the default `~/.claude` (a launcher that points Claude Code at another account or at a proxy), `null` otherwise. Kova scans the `sessions/` of every `~/.claude-*` directory as well as `~/.claude/sessions/`; such a session's transcript lives under `<claude_config_dir>/projects/`, and a relaunch reopens it through the command that started it (`<that command> --resume <id>`, so a launcher must pass `--resume` on to Claude Code) or, when that command was `claude` itself, with `CLAUDE_CONFIG_DIR=<dir>` in front.

`peer_name` is the name other Claude Code sessions use to reach this one with `SendMessage` / `ListAgents` (e.g. `"myproject-f1"`). It is the session file's `name` field as Claude Code wrote it, **including a name it derived on its own** (`nameSource: "derived"`), which `claude_session_name` deliberately drops so that it never shadows the pane title. After a `/rename` the two fields carry the same value. It is `null` in a pane with no Claude session, for Codex, Pi and omp, and while Claude Code has not yet written a name. It comes from the same cached scan of `~/.claude/sessions/` as `claude_session_id`, with no extra filesystem pass.

`agent` is `"claude"`, `"codex"`, `"pi"`, `"omp"`, `"tazu"`, or `null`. `agent_session_id` and `agent_session_name` expose the detected conversation's id and name for any agent; the name is `null` when the conversation has none yet. The `claude_*` fields remain `null` for Codex, Pi and omp, including named sessions. Codex resumes with `codex resume <id>`; Pi resumes with `pi --session <id>`; omp resumes with `omp --resume <id>`; Tazu (`~/projects/perso/tazu`) resumes with `tazu --resume <id>`, each keeping the flags its command line carried.

A Pi conversation's name is the title Pi itself shows for it in `/resume`: the latest `/name` (`session_info` entry in its transcript), and failing that the first thing the user typed — `session.name ?? session.firstMessage`, exactly the rule Pi's session picker applies. Kova reads it from the same file it already found for the id, and only ever the bytes appended since last time.

Codex names come from `~/.codex/session_index.jsonl`, joined by session id to the live process detection. The last valid entry for an id wins; a blank name clears it. Reads share the detection's one-second cache, and missing or malformed entries leave the normal title fallback available. Unlike Claude's session files, this index does not distinguish automatic names from explicit `/rename` names: Kova displays the latest persisted name in both cases.

A standalone Codex client holds its own transcript open. When a shared `codex app-server` holds the transcripts, Kova matches the terminal title (`<name> | <project>`) and the client's full working directory to a single open user conversation. Without that title, a `codex resume <id>` client can still identify its open thread. On launch, a pane saved with only the command `codex` can recover its conversation from the saved title, the index and the transcript header in `~/.codex/sessions/`. Ambiguous matches and threads already claimed by another pane are skipped.

Pi keeps no file of its own to read: neither a per-process file like Claude's nor an open transcript like Codex's. Its conversations live in `~/.pi/agent/sessions/--<cwd>--/<created>_<id>.jsonl`, named after the moment they were created, so Kova ties a `pi` process to a conversation by that process's working directory and start time. A `pi` that resumed an older conversation matches no start time: the environment of one of its running commands carries `PI_SESSION_ID`, which pins that pane for the rest of its life, and without such a hit the file written most recently in that directory is taken instead — which cannot tell apart two panes resuming conversations of the same directory. When a snapshot hands two panes the same id, the session file drops it for both rather than reopen one pane on the other's transcript. A `pi` started with `--no-session` or pointed elsewhere with `--session-dir` / `PI_CODING_AGENT_SESSION_DIR` is not detected at all, and its pane keeps its last command.

Tazu is a Python program, so its process is `python`: Kova recognises it by its arguments (a script ending in `/bin/tazu`, or `-m tazu`) and reads the conversation from the journal it holds open for writing (`<data dir>/sessions/<id>.jsonl`, `~/.tazu` by default) — exact, resumed conversations included, with no fallback guess. Its commands carry `TAZU_SESSION_ID`, which is how `kova ask` names the conversation. Its name is the latest `{"type":"title"}` entry, else the first thing the user typed.

omp is a Pi fork, but its detection is exact: it holds the session journal open with a writer for the whole life of the conversation, so Kova finds the file descriptor of the `omp` process that points under `~/.omp/` and reads the id from its name. That works for a resumed conversation too. The environment of an omp child (`PI_SESSION_FILE`, inherited from the Pi bridge) is the second exact source; only when neither is visible does Kova fall back to the start time and the newest file in `~/.omp/agent/sessions/<cwd bucket>`, and the shared-id guard drops that guess. An omp conversation's name is the title in its fixed-width `type: "title"` slot, else the latest `title_change` (`/rename`), else the first thing the user typed. Its buckets are omp's own encoding (`-<cwd relative to $HOME>`, `-tmp-…`, or `--<absolute>--`), not Pi's `--…--`, and `omp --resume <id>` reopens it. A profile lives under `~/.omp` and is found by the same file descriptor; So is a journal kept elsewhere with `--session-dir`, used when the process has none open under `~/.omp`. `--no-session` is not detected and leaves the pane on its last command. A late `kova ask` answer to an omp or Pi conversation kept elsewhere reopens it with `--session-dir` too: the directory comes from `PI_SESSION_FILE` and travels with the question (`from.session_dir`).

The pane switcher, open-pane search results, IPC `title`, and automatic tab titles use the conversation name before the pane's custom title, OSC title, foreground process, and directory. An explicitly named tab keeps its own title. The per-pane status bar has its own existing rule (hovered URL, custom pane title, OSC title), and does not read the conversation name directly.

`dormant_session_id` is the conversation a relaunch left asleep in the pane. After a relaunch, Kova resumes a restored Claude Code, Codex, Pi or omp conversation only the first time its pane is drawn in the active tab of a window (focused or not; a pane minimized or scrolled out of view does not count, but a window hidden behind others, on another Space or in the Dock still wakes its active tab), or on `wake-pane`, or when a late `ask` answer is delivered to it. Until then the pane is a bare shell: its resume line is neither typed nor run, `agent`, the `*_session_id` fields and `peer_name` are `null`, and the session does not appear in `ListAgents`, so `SendMessage` cannot reach it. A tab reopened with Cmd+O is not concerned: its line is typed and waits for Enter. A `send-keys` to a sleeping pane cancels its sleep instead: the client is using the pane, so the resume line is dropped and will never be typed over what it started; `wake-pane` is the way to get the conversation back. `null` once the pane is woken or for any other pane. A sleeping pane, or one woken whose agent has not reported its session yet, is still saved with its conversation on quit, and the global status bar counts the sleeping ones as `◌N`.

`minimized` is `true` for a pane collapsed with `minimize-pane` (`Cmd+M` by default). Such a pane still runs and is still listed here; it simply takes no layout space and is not drawn. Kova marks it with a `⊟` glyph in the pane switcher and counts it in the status bar. A remote client should keep showing it and mark it the same way rather than filter it out.

`working` is `true` when the live OSC 0/2 title starts with a spinner (a Braille glyph, `◐` or `◑` followed by a space), or the program reports `state=working` over OSC 7501. A custom display title leaves this check intact. A plain title or an idle marker such as `✳ Claude Code` carries no activity signal.

An interactive Codex client waiting at the prompt can have both `is_idle: false` (the process is open) and `working: false` (the turn has ended). Cmd+P → `w` and Cmd+Shift+H exclude that client even if `agent` is null because its conversation could not be identified. Direct `codex exec`, `codex e` and `codex review` commands count as foreground jobs.

`background_work` is `true` when the pane's agent rests at its prompt while shells it started keep running (Claude Code's session registry says `status: "shell"`). Such a pane is not `working`, but quitting Kova would kill that work; the global status bar's `✳N` counts both, and the working list (Cmd+Shift+H) shows both.

`awaiting` is `true` when the app in the pane has declared, over `set-pane-status`, that it is waiting for the user — and nothing Kova observed since contradicts it. `awaiting_since` is the epoch second at which the wait started (`null` when not waiting), so a client can show how long a session has been unanswered. `created_at` is the epoch second the pane was opened, kept across Kova restarts; the Cmd+P recent view sorts on it. Unlike `working`, this is *pushed*, not guessed: `working` is inferred from the terminal title, while `awaiting` is a claim the running app makes about itself. See `set-pane-status` for how it is set and, more importantly, for the ways Kova retracts it on its own.

`paused` is `true` for a pane the user paused with `p` in `Cmd+P`: Kova hung up its agent (SIGHUP to the foreground job, SIGKILL after 2 s, the shell stays) and keeps the conversation in `dormant_session_id`, the pane keeping the name it had. Unlike a pane asleep since a relaunch, it is not woken by being shown, and it stays paused across a relaunch or a Cmd+O reopen; `p` again resumes it, and so do `wake-pane` and a late `ask` answer. `send-keys` ends the pause the same way it cancels a sleep, and so does an agent the user starts in it by hand. `auto_paused` is `true` when Kova paused it on its own (`auto-pause`): focusing that pane resumes it. Kova.app only, like `subject`.

`subject` is the name of the subject the pane is filed under in `Cmd+P` (the box it is drawn in), or `null`. Kova.app only: a library host has no subjects and its panes carry no such field. See `list-subjects`.

`awaiting_seen` is `true` when a waiting pane has been looked at on this Mac since it started waiting: Kova stamps it on the focused pane of the key window, on every frame. It is the difference between the two things `awaiting` alone cannot tell apart, and the reason `Cmd+J` does not hand you the same pane twice. The marker stays up either way, because reading a question is not answering it; only the jump set shrinks. A remote client that walks waiting panes should obey the same halt, otherwise it offers panes already read here. It is `false` on a pane that is not waiting, where the bit means nothing.

---

### `set-pane-status` — declare that a pane is waiting for the user

```json
{ "cmd": "set-pane-status", "pane_id": 42, "status": "waiting" | "none" }
```

Marks the pane as waiting for an answer, or clears the mark. `status` accepts exactly those two strings; anything else is an error rather than a silent no-op, so a mistyped hook fails loudly instead of quietly clearing the flag.

Meant to be driven by the app running inside the pane. For Claude Code that means its hooks: `Stop` and the `permission_prompt` notification set `waiting`; `UserPromptSubmit` and `SessionEnd` set `none`. A pane knows its own id and socket from `$KOVA_PANE_ID` / `$KOVA_SOCKET`, which hook processes inherit.

Setting `waiting` twice does not restart the clock: `awaiting_since` keeps the timestamp of the first mark, so a second `Stop` on the same unanswered turn does not make an old wait look fresh.

Response: `{ "ok": true }`.

**The flag is a claim, not a fact.** A session killed with `-9` never gets to retract it, so Kova never reports the flag without re-checking it. It is dropped when:

- the pane's foreground process is gone (its Claude Code died, or the pane fell back to a bare shell prompt) — checked on the same throttled probe that maintains the tab "running" indicator;
- the pane's shell exited;
- Claude Code went back to work (the Braille spinner reappears in the OSC title) — reported instantly, without waiting for the throttled probe;
- the user typed into the pane, or `send-keys` wrote to it: someone answered;
- the pane was closed, or Kova restarted. The state is deliberately not persisted across restarts; a resumed session re-declares itself on its next turn.

There is intentionally **no time-based expiry**. A question left unanswered for three hours is exactly what this flag is for.

**Nothing in the UI draws this flag.** It used to show as a `?` on the switcher row and a `?N` status-bar counter; both were dropped, because `Stop` fires at the end of every turn — so the marker said "waiting" on sessions that asked for nothing, and it stayed up until the next prompt was submitted even after the pane had been read. What the UI shows instead is unread output (bell / finished command), which is what `Cmd+P`'s `Tab`, the `●N` counter and `Cmd+J`'s first tier all walk. The flag lives on for IPC clients only — `list-panes` and the `pane-status` event, which `/pane-sweep` consumes.

---

### `mark-completed` — light a pane's "finished" indicator

```json
{ "cmd": "mark-completed", "pane_id": 42 }
```

Does what OSC 133;D does: the pane gets the unread "finished command" dot that `Cmd+P`'s `Tab`, the `●N` counter and `Cmd+J` walk, and a pending `wait-for-completion` on the pane returns. Unlike the shell's own 133;D, it is never swallowed as a startup marker, so it works on a pane with no shell integration.

It exists for hooks of an app that owns the tty. Claude Code's `Stop` hook used to print `ESC ] 133;D BEL` straight to the pane's tty; those bytes interleave with Claude Code's output at any point, and landing inside one of its CSI sequences (`ESC [ 10 G`) aborts it, so the parameters are printed as text — `Les 1410Gmide` for `Les 14 min de`. Claude Code's differential renderer never repaints the line, so the garbage stays until something makes it redraw (a mouse selection does). Captures from one day held 30 such splits. Over the socket, nothing reaches the tty.

Response: `{ "ok": true }`.

---

### `mark-started` — clear a pane's "finished" flag

```json
{ "cmd": "mark-started", "pane_id": 42 }
```

Does to the flag what OSC 133;C does: the last completion no longer answers `wait-for-completion`. Claude Code's `UserPromptSubmit` hook sends it, so a Claude pane marked done by one turn's `Stop` does not look done for the whole next turn. It leaves the running indicator alone: a turn interrupted with Esc fires no `Stop`, and the foreground-process probe already tracks it.

Response: `{ "ok": true }`.

---

### `bell` — raise a pane's bell flag

```json
{ "cmd": "bell", "pane_id": 42 }
```

Same effect as a BEL in the pane's output (the unread bell marker), for the same reason as `mark-completed`: a BEL printed on the tty by a hook can land inside one of the app's OSC sequences (a title, a hyperlink) and terminate it early, spilling the rest as text. Claude Code's `Notification` and `Stop` hooks use it.

Response: `{ "ok": true }`.

---

### `focus-pane` — bring a pane into focus

```json
{ "cmd": "focus-pane", "pane_id": 42 }
```

Switches tab and window if needed. A minimized pane is given its space back on
the way — this is the only path that restores one by ID, and the reason the
keyboard jumps (Cmd+J, back/forward) leave minimized panes alone while this
command does not. Response: `{ "ok": true }`.

---

### `wake-pane` — resume the conversation asleep in a pane

```json
{ "cmd": "wake-pane", "pane_id": 42 }
```

Runs the resume line of a pane whose `dormant_session_id` is set (see
`list-panes`), where it is, without focusing it or switching tab. Response:
`{ "ok": true, "data": { "woken": true } }`; `woken` is `false` when the pane
was not asleep, and nothing was done. The agent reports its session in
`list-panes` once it has started, a few seconds later.

---

### `notify` — post a desktop notification that focuses a pane when clicked

```json
{ "cmd": "notify", "pane_id": 42, "title": "Claude Code", "message": "done", "sound": false }
```

Only `message` is required. `title` defaults to `"Kova"`, `sound` to `false`, and
`pane_id` may be omitted for a notification that carries no destination — clicking
it then only brings Kova to the front.

Kova posts the notification itself instead of leaving it to a helper because it
is the only process that can act on the click: the click focuses `pane_id` exactly
as `focus-pane` would, restoring it if it was minimized. `terminal-notifier
--execute` cannot do this on macOS 26 — it still speaks the removed
`NSUserNotification` API, so its notification is delivered but its command never
runs.

`pane_id` is not checked when the notification is posted: the pane may
legitimately be gone by the time the user clicks, and Kova logs the miss then
rather than refusing the notification now. Response: `{ "ok": true }`, or an error
when Kova runs outside its app bundle (notifications need a bundle identifier).

The first notification of a fresh install triggers the system permission prompt;
if the user declines, `notify` still answers `{ "ok": true }` and macOS silently
drops the banner.

A library host (an app that embeds Kova, `include/kova.h`) posts the notification
itself: it registers a handler with `kova_set_notify_handler`, which receives the
pane, title, message and sound, and handles the click (it knows which of its
documents holds the pane). The answer is `{ "ok": true }` once the request is
queued for that handler; a library host that registered none answers
`notify is not supported by this host`.

---

### `ask` — put an agent's question on the user's screen and wait for the answer

```json
{ "cmd": "ask", "question": {
    "id": "6f1c…-uuid", "message": "Deploy to staging?",
    "actions": ["OK", "KO"], "input": true, "asked_at": 1792000000,
    "from": { "name": "routine", "session_id": "…", "pane_id": 12,
              "kova_socket": "/tmp/kova-123.sock", "cwd": "/Users/…/project" } } }
```

Not meant to be spoken by hand: `kova ask "<message>" [--actions OK,KO]` builds it
from its environment (`CLAUDE_CODE_SESSION_ID`, or `PI_SESSION_FILE` /
`PI_SESSION_ID` for Pi and omp, plus `OMPCODE` to tell omp from Pi; `KOVA_PANE_ID`,
`KOVA_SOCKET`) and
`kova ask --help` documents the client. `id` must be a UUID (it names files on
disk), `session_id` must be a plain `[A-Za-z0-9_-]` id (it reaches a command line).

Kova shows the question on a card in the top-right corner of the screen (one
card, oldest question first, a Dock badge counting them) and answers only when
the user does — there is no server-side timeout. When more than one question
waits, the card shows `n / N` in its header with `‹` / `›` (⌘[ / ⌘] while the
card has the keyboard) to browse them; browsing answers nothing, and the card
keeps the question it shows (by id) when another one arrives or leaves. The
response is
`{"ok":true,"data":{"id":…,"action":"OK","text":"…","card_version":1}}` (a decision card with `code`
blocks adds `blocks: [{block, label, file, sha256, edited}]`: the user can edit those blocks, and
`file` holds each one's final text, see § 4.1 of `docs/decision-cards-spec.md`), after which the client must
write the line `ack` within 2 s: without it, the answer is considered lost on
the way and Kova delivers it to the conversation itself:

1. if the conversation sleeps in a pane since a relaunch (`dormant_session_id`,
   looked up in the asker's Kova and in the one delivering), Kova wakes that
   pane (`wake-pane`), waits up to 60 s for its agent to report the session,
   and types the answer there; if the wake fails or the agent does not come
   up, the answer stays on disk, retried at the next launch. Steps 2
   to 4 are skipped then: a resume in a new tab would run the conversation twice
   once the sleeping pane is shown;
2. typed into the asker's pane, if that pane still runs the asker's
   conversation (`agent_session_id`, with the matching `agent`; for Claude an
   older Kova's `claude_session_id` also counts, and the conversation's process
   descending from the pane's shell);
3. if the conversation is open in another process, Kova waits for it to end
   (Claude only: the other agents keep no per-process registry);
4. then reopens it in a new tab with the asker agent's resume line:
   `claude --dangerously-skip-permissions --resume <session_id> '<the answer>'`,
   `codex resume <session_id> '<the answer>'`, `pi --session <session_id>
   '<the answer>'` or `omp --resume <session_id> '<the answer>'`. Claude is
   opened in the directory its transcript records (`claude --resume` needs it);
   the other agents use the asker's `cwd`. No transcript (Claude), or the agent
   no longer running in the new pane 10 s after Enter, and the answer stays on
   disk, retried at the next launch.

**Decision cards.** `question.card` (optional) replaces the one-line message
with a structured card: a title, typed blocks (`text`, `quote`, `code`,
`fields`, `divider`, `context`), up to 6 named actions, an optional text field,
and at most one grant action. Format, limits, keys and errors:
`docs/decision-cards-spec.md`. With a card, `message` is optional (derived from
the title and first `text` block when absent, at most 1,000 chars when given)
and `actions` / `input` are filled from the card for an older Kova. The card is
validated when the question arrives; a refused card answers
`{"ok":false,"error":"<first error>"}` (e.g. `unknown block type image`,
`blocks[2].text too long`, `payload_sha256 does not match block 2`). Kova adds
no `Other` button to a card. A click on a grant action writes
`<ask dir>/grants/<question id>.json` (0600, directory 0700) before the answer
leaves; the outbound gate of the machine reads it. Every answer carries
`card_version`, the version the user saw (plain questions: 1). The late line
for a card reads `[Kova] The user answered your card "<title>" (v<n>): <action>[: <text>]`.

A pane of a library host (an app that embeds Kova) names that host's socket, which answers `ask`
with `command not supported by this host` (or `unknown command: ask` for a
build older than `ask`): `kova ask` then asks Kova.app.

Questions and undelivered answers survive a restart (`~/.config/kova/ask/`,
`KOVA_ASK_DIR` overrides it). Only the Kova holding that directory's lock
(`owner.lock`, taken at launch) writes there and replays it: another Kova
running at the same time keeps its own questions in memory only, since
anything it wrote would be shown and delivered a second time by the holder. Kova.app only: a library host answers `command not
supported by this host`, which sends `kova ask` on to Kova.app.

---

### `list-asks` — the questions waiting on the card

```json
{ "cmd": "list-asks" }
```

For a client that answers somewhere else than the card, such as a companion app
that shows them on a phone. Response:
`{"ok":true,"data":{"asks":[…]}}`, oldest first (the one on the card comes
first), each entry the `question` object of `ask` exactly as it was asked (its
`card` included), plus `"card_version"` and
`"buttons"`: the buttons the card shows, in order (`["Reply"]` when `actions` is
empty; `actions` plus a trailing `"Other"` when the card has a text field; a
decision card's action ids, without `Other`), so a
client never re-derives those defaults. `"asks": []` when nothing
waits. Questions restored after a restart are listed like the others.

Kova.app only: a library host answers `command not supported by this host`.

---

### `ask-dnd` — pause the cards ("Not now")

```json
{ "cmd": "ask-dnd" }
{ "cmd": "ask-dnd", "minutes": 20 }
{ "cmd": "ask-dnd", "minutes": 0 }
```

Without `minutes`, reads; with it, pauses the cards for that many minutes from
now (1 to 1440), or ends the pause (`0`). The card's own "Not now" button, with
its 20 min / 1 h / 3 h choice, does the same. Response:
`{"ok":true,"data":{"paused_until":1764160800,"waiting":3}}`, `paused_until`
being `null` when no pause runs.

While paused, no card shows and the Dock badge keeps counting what waits. Every
question stays in the queue and all come back, unanswered, when the pause ends.
An `ask` that arrives then, and every `ask` still waiting when the pause starts,
is answered at once with the error `paused until <epoch seconds>` when its asker
can receive a late answer (it has a session id); its question stays queued and
its answer is delivered late, as after a timeout. An asker without a session id
keeps waiting, since letting it go would lose the answer. The pause is kept on
disk (`~/.config/kova/ask/paused-until`) and survives a restart.

Kova.app only: a library host answers `command not supported by this host`.

---

### `answer-ask` — answer a pending question as if on the card

```json
{ "cmd": "answer-ask", "id": "6f1c…-uuid", "action": "OK", "text": "go ahead" }
```

`text` is optional (default `""`) and trimmed, as the card trims its field. The answer takes the card's own path: the
waiting `kova ask` client gets it (or it is delivered late, exactly as described
under `ask`), and the card moves on to the next question or disappears. An
answer given here is indistinguishable from a click. Response:
`{"ok":true,"data":{"id":…,"action":"OK","text":"go ahead"}}`.

Errors:

- `"id" must be a UUID`;
- `no pending question <id>`: already answered (on the Mac, or by another
  client), or never asked here;
- `"action" must be one of: OK, KO`: `action` is not one of that question's
  `buttons` (case matters);
- `"text" must be empty: this question has no text field`: the question was
  asked with `input: false`.

On a decision card: `no action <id> in this card`, `<id> needs text` (a
`needs_input` action with empty text), and `a grant action can only be clicked`
(nothing is written, the card stays). The answer carries the current
`card_version`.

Kova.app only: a library host answers `command not supported by this host`.

---

### `withdraw-asks` — take back a conversation's questions, answered elsewhere

```json
{ "cmd": "withdraw-asks", "session_id": "6e67ffdd-…" }
```

The user wrote in the conversation itself (typed a prompt in its pane, or
from a remote client) while it had questions on the card. That message may
answer them or be about something else, so every question that conversation
(`from.session_id`) still has on the card **stays on it**, marked
`superseded: true` (on disk too): the card shows a greyed line above the
message and adds a `Dismiss` button after the others. Dismiss closes it and
delivers nothing; any other button still answers, delivered late like any
answer nobody waits for. A live question is shown before a superseded one.
If the asker proposed a `Dismiss` action itself, no extra button is added and
its `Dismiss` stays an answer. A `kova ask` still waiting gets the error
`withdrawn: the user answered in the conversation instead of on the card` and
exits with code 3. Answers already given and waiting for delivery are not
touched. Response: `{"ok":true,"data":{"withdrawn":1}}`, the number of
questions newly marked (0 when nothing was pending or all were already marked).

Sent by a Claude Code `UserPromptSubmit` hook running
`kova ask --withdraw --session -` (it reads the hook's JSON input for the
`session_id`, prints nothing and always exits 0). Kova.app only: a library host
answers `command not supported by this host`, and the client then asks Kova.app.

---

### `update-ask` — the asker replaces its card

```json
{ "cmd": "update-ask", "id": "6f1c…-uuid", "session_id": "<asker session>", "card": { … }, "message": "…" }
```

Checks, first failure returned: `missing card`, `updating requires an asker
session id`, `no such question` (answered, withdrawn, or never asked here),
`not the asker of this question` (`session_id` ≠ `from.session_id`; a question
asked without a session id never matches), then the card's validation. On
success the card (and `message`, given or derived again) is replaced,
`card_version` goes up by one, the question keeps its place and id, and the
waiting `kova ask` keeps waiting. A plain question may become a card. Response:
`{"ok":true,"data":{"card_version":2}}`. Client: `kova ask --update <id> --card <file|->`.

---

### `withdraw-ask` — the asker takes one question back

```json
{ "cmd": "withdraw-ask", "id": "6f1c…-uuid", "session_id": "<asker session>" }
```

Same asker check as `update-ask` (`withdrawing requires an asker session id`,
`no such question`, `not the asker of this question`). The question leaves the
card, nothing is delivered, and a `kova ask` still waiting gets the error
`withdrawn by the asker`. Client: `kova ask --withdraw-id <id>`.

Both are Kova.app only: a library host answers `command not supported by this host`.

---

### `list-ui-views`, `answer-ui` — the pane UI views, from a remote client

```json
{ "cmd": "list-ui-views" }
{ "cmd": "answer-ui", "view_id": "…uuid", "card_id": "draft-a", "action": "fix", "text": "shorter", "card_version": 2 }
```

For a client that shows the views somewhere else than the panes (a companion app on a phone).
`list-ui-views` answers `{"ok":true,"data":{"views":[{"view_id","title","pane_id","owner_pane_id",
"session_id","cards":[{"id","card_version","locked","card"}]}]}}`: `card` is the card document as
shown, `locked` is true while a click waits for the agent (`ui-update-card`), `session_id` the
conversation that owns the view (`null` when Kova cannot tell).

`answer-ui` takes the window's path: the event reaches a waiting `kova ui wait` or is typed into the
conversation, exactly like a click. Answer: `{"ok":true,"data":{"view_id","card_id","action","card_version"}}`.
`card_version` is optional; when given and not current: `stale card: version N is shown now`.
Errors: `no such view`, `no such card`, `card locked: its last click is not handled yet`,
`no action <id> in this card`, `<id> needs text`, and **`a grant action can only be clicked`**: as
for `answer-ask`, no grant is ever written from the socket, whoever calls (`decision-cards-spec.md`
§ 8.3). Kova.app only.

---

### `ui-show`, `ui-update`, `ui-update-card`, `ui-close`, `ui-wait` — native views in panes

An agent shows a **view** in its own pane: a title and a list of cards (the card documents of
`kova ask --card`), drawn natively, with buttons whose clicks come back to the agent. Spec:
`docs/pane-ui-spec.md`; client: `kova ui --help`. All five are Kova.app only.

```json
{ "cmd": "ui-show", "pane_id": 12, "placement": "dock-bottom", "size": 0.4,
  "view": { "version": 1, "title": "Drafts", "cards": [ { "id": "draft-a", "card": { … } } ] },
  "from": { …the asker, as in ask… } }
{ "cmd": "ui-update", "view_id": "…", "view": { … } }
{ "cmd": "ui-update-card", "view_id": "…", "card_id": "draft-a", "card": { … } }   // "card": null removes it
{ "cmd": "ui-close", "view_id": "…" }
{ "cmd": "ui-wait", "view_id": "…", "timeout_ms": 600000 }
```

- `placement`: `dock-bottom` (default) or `dock-right` docks the view in the pane, which gives it
  `size` of its height or width (0.2 to 0.7, default 0.4; `size out of range` otherwise); the
  terminal is resized to the rest and keeps at least 20 × 6 cells, the view collapsing to a
  one-line bar when less than 80 pt would remain. `pane-right` / `pane-down` open a **UI pane**
  next to it, which holds the view and no terminal (at most 4 per pane: `too many ui panes`), and
  gets `size` of the room the pane had (default 0.5). Once the user drags a docked view's edge,
  a replacing `ui-show` keeps the dragged size.
  `ui-show` never moves the keyboard focus. Answer: `{"ok":true,"data":{"view_id":"…","pane_id":N}}`,
  `pane_id` being the pane holding the view. A second dock `ui-show` on the same pane replaces
  its view and keeps its `view_id`.
- **Who may act**: permissions go by pane, through the process at the other end of the socket
  (`LOCAL_PEERPID`). `ui-show` is accepted only from a process descending from that pane's shell
  (`not your pane`); the other four only from the pane that owns the view: the docking pane, or
  the pane that opened the UI pane (`not the owner of this view`; `no such view`). A resumed
  conversation with a new session id keeps its views.
- The view is validated like a `kova ask` card, card by card (`cards[3].card: blocks[0].text too
  long`), plus `too many cards` (50 at most), `duplicate card id <id>`, `view too large` (512 KiB).
  The card format gains four blocks, also usable in `kova ask --card`: `table`, `bars`,
  `sparkline`, `progress` (`docs/pane-ui-spec.md` § 4.1).
- `ui-update` keeps the version of cards whose JSON did not change and bumps the others;
  `ui-update-card` always bumps (`{"card_version":n}`), appends an unknown card, removes with
  `null`. Both release the card's click lock and delete its unused grants.
- **Events**: a click is `{"view_id","card_id","action","text","card_version"}`; the user closing
  the view (its ✕ or its pane) is `{"view_id","event":"closed"}`. `ui-wait` returns the next one
  (`data: null` on timeout), and the client must write `ack` within 2 s or the event goes back to
  the head of the queue; a second `ui-wait` on the same view gets `already waiting`. With nobody
  waiting (and not within 5 s of a `ui-wait` returning, and no half-typed line in the owner pane)
  the event is typed into the agent's conversation the way a late `ask` answer is:
  `[Kova] UI "<view>", card "<card>" (v<n>): <action>[: <text>]` or
  `[Kova] UI "<view>" was closed by the user`. Each view's last event is also written to
  `<ask dir>/ui/<view_id>.last.json`; undelivered events wait in `<ask dir>/ui/` (7 days).
- After a click the card's buttons are locked (spinner) until the agent updates or removes the
  card, 10 minutes at most. A grant action in a view writes `<ask dir>/grants/<view_id>_<card_id>.json`
  (id `<view_id>:<card_id>`), as the corner card does.
- `list-panes` gives every pane `"kind": "terminal"` or `"ui"`, and `ui_view_id` when it shows a
  view. `send-keys`, `get-pane-content`, `count-pane-content` and `wait-for-completion` on a UI pane
  answer `pane has no terminal`; `ui-show` on it answers `use ui-update`.

---

### `set-anchor` — put a conversation at the head of the anchors

```json
{ "cmd": "set-anchor", "pane_id": 42 }
{ "cmd": "set-anchor", "cwd": "/Users/x/projects/prez", "session_id": "abc123", "agent": "claude", "label": "Release notes" }
```

The anchors are the few conversations today is for: they open `Cmd+P` in their
own section and `Cmd+A` goes to the first of them. This command puts one at the
head, which is how an outside tool that knows the day's work (a task manager, a
calendar) says "today is this one". Kova never calls out: it holds the list and
answers this.

Either name a pane of this Kova with `pane_id` — its conversation, directory and
title are read from the pane — or name the conversation outright with `cwd`,
plus `session_id` and `agent` (`"claude"`, `"codex"`, `"pi"` or `"omp"`) for Kova to be able to
reopen it, and `label` for the row (the directory's name otherwise). A
`session_id` without an `agent` is dropped: nothing could resume it. A
conversation already anchored moves to the head rather than gaining a second
row, so pushing the same anchor twice is harmless. The list is capped at 8; past
that the last anchor of the list falls off and its label comes back in `dropped` — a push
from outside always lands, where `Cmd+Shift+A` on a full list refuses instead
(you are there to drop one). An anchored conversation stops appearing among
the bookmarks below, even when it is bookmarked too.

Response: `{ "ok": true, "data": { "label": "Release notes", "anchors": 3, "dropped": null } }`.

Errors rather than a surprise: a request naming neither `pane_id` nor `cwd`, a
`pane_id` that is not open (or holds neither a conversation nor a directory), and
a `session_id` the agent could not resume.

---

### `clear-anchors` — empty the anchor list

```json
{ "cmd": "clear-anchors" }
```

Kova has no notion of a day and never clears the anchors on its own: this is how
the outside says the day is over. Bookmarks are untouched — a conversation that
was in both lists is simply a bookmark again.

Response: `{ "ok": true, "data": { "removed": 3 } }`.

---

### `reload-config` — re-read the config file without restarting

```json
{ "cmd": "reload-config" }
```

Reads `~/.config/kova/config.toml` again and pushes its appearance half into
every open window: `[colors]`, `[status_bar]`, `[global_status_bar]`, `[tab_bar]`,
`[bookmarks]`, and the fade / focus outline of `[splits]`. The next frame draws
with the new values — around 16 ms later, no restart, no session reload.

Kova.app only: a library host keeps its panes' style from the config it read at
startup and answers `command not supported by this host`.

What it does not touch, because they are read once at startup and would mean
rebuilding the glyph atlas or resizing every PTY: `[font]`, `[terminal]`,
`[window]`, `[keys]`. An invalid TOML file leaves every window as it was (the
loader falls back to defaults and logs the parse error).

Response: `{ "ok": true, "data": { "windows": 2, "needs_restart": ["font", "keys", "terminal", "window"] } }`.

---

### `link-reload` — start listening for linked Macs

```json
{ "cmd": "link-reload" }
```

Sent by `kova link invite` and `kova link join` (`docs/link.md`). Kova starts listening if an invite
or a linked Mac calls for it. Response: `{ "ok": true, "data": { "port": 47821 } }`, `port` being
`null` when there is nobody to listen for.

### `auto-pause` — read or change the automatic pause of idle agents

```json
{ "cmd": "auto-pause" }
{ "cmd": "auto-pause", "enabled": true }
{ "cmd": "auto-pause", "hours": 1.5 }
{ "cmd": "auto-pause", "enabled": true, "hours": 3 }
```

When on, Kova pauses an agent (exactly as `p` in Cmd+P, see `paused` in
`list-panes`) once it has sat idle for `hours`: not working, no background
shells, and not the focused pane of the key window while Kova is the active app.
A working agent is never paused. Focusing an auto-paused pane resumes its
conversation by itself; a pane the user paused with `p` still waits for `p`.

Both fields are optional: with neither, the command only reads. `enabled` is a
boolean, `hours` a number greater than 0 (`0.5` is half an hour). A change
applies at once and is written to `[agents]` in `~/.config/kova/config.toml`
(`auto_pause`, `auto_pause_hours`), leaving the rest of the file as it was; a
config file that does not parse is not rewritten and the command answers an
error. `reload-config` also re-reads the two keys. Off by default, with a
2-hour delay.

Kova.app only: a library host answers `command not supported by this host`.

Response: `{ "ok": true, "data": { "enabled": true, "hours": 3.0 } }` — the
settings now in force.

---

### `frame-stats` — read the frame counters

```json
{ "cmd": "frame-stats" }
{ "cmd": "frame-stats", "reset": true }
```

What the display costs, summed over every window since launch or since the
last `reset` (`seconds` says how long that is). `reset: true` returns the
counters, then zeroes them and starts a new window.

- `tick`: one window tick (`KovaView::tick`), every timer tick, drawn or not.
- `render_drawn` / `render_skipped`: `render_panes` calls that drew a frame,
  and those that decided nothing visible changed.
- `frames_presented`, `frames_skipped`, `frames_dropped` (a frame was due but
  no drawable or command buffer came), `presented_per_second`.
- `causes`: why each drawn frame was drawn, the first that held among
  `not_ready` (a shell still loading), `retry` (a frame that got no drawable
  is redrawn), `pane_output` (a visible pane's grid changed), `pane_key`
  (something else a visible pane shows moved: status bar, focus, hover, a
  visible cursor's blink), `sync` (a pane in a synchronized-output burst with
  no coherent frame to show), `window` (the window asked for one: input in an
  overlay, a tab switch…), `chrome` (the tab bar, global bar or subject strip
  changed), `overlay` (an overlay's content changed), `clock`, `stats` (the
  memory / process / I/O figures of the global bar changed), `animation`
  (flash, fade, loading bar, help hint), `blink`.
- `panes_rebuilt` / `panes_reused`: per pane and per drawn frame, whether its
  vertices were built again or taken from its cache.
- `pane_bytes` / `overlay_bytes`: vertex bytes written into GPU buffers for the
  panes and for the bars and overlays.

- `spikes`: the last 32 ticks or renders that took a second or more, oldest
  first, each `{ "kind": "tick"|"render", "cause", "at", "ms", "wall_ms",
  "slept" }`. `at` is the local end time (`YYYY-MM-DD HH:MM:SS`), `ms` the
  monotonic duration (it stops while the Mac sleeps), `wall_ms` the wall-clock
  one, and `slept` is true when the wall clock ran more than a second past the
  monotonic one: the Mac slept during the call, the main thread was not busy.
  `cause` is the render's frame cause, `null` for a tick or a skipped render.
  `phases` (ticks only) names the steps of the tick that took 50 ms or more,
  slowest first, at most five, as `{ "step", "ms" }`: `sync_docks`,
  `git_branches`, `reap_panes`, `collect_panes`, `renderer_lock`, `render`…
  (the names are the `phase(...)` marks in `src/window/tick.rs`).

Timings are `{ "count", "mean_us", "max_us", "total_ms" }`.

Kova.app only: a library host answers `command not supported by this host`.

Response: `{ "ok": true, "data": { "seconds": 61.2, "tick": { "count": 3672, "mean_us": 41.5, "max_us": 2210.0, "total_ms": 152.4 }, "frames_presented": 120, "causes": { "pane_output": 88, … }, … } }`.

---

### `close-pane` — close a pane by ID

```json
{ "cmd": "close-pane", "pane_id": 42 }
```

Response: `{ "ok": true }`. Closes the tab if it was the last pane.

A closed pane is not lost: the most recent closes (up to ten, in memory for this run only) can be put back with `dispatch-action` `reopen-closed-pane`. What comes back is a fresh shell in the same directory, in the same slot of the same tab (or as a tab of its own when that tab went with it), with the agent conversation it was holding resumed — never the dead terminal's scrollback.

---

### `close-tab` — close a tab by ID

```json
{ "cmd": "close-tab", "tab_id": 7 }
```

Response: `{ "ok": true }`. Returns an error if the target is the **last tab** of its window — closing it would terminate the app, which is too surprising for a remote caller. (To shut down Kova, kill the process or use Cmd-Q on the window.)

---

### `merge-tab` — merge one tab into another

```json
{ "cmd": "merge-tab", "source_tab_id": 7, "target_tab_id": 4 }
```

Appends `source`'s columns to `target`, then removes `source`. Both tabs must be in the same window. The merged result becomes the active tab. Equivalent of the `Cmd+Ctrl+M` keybinding but addressable by ID.

Response: `{ "ok": true }`.

---

### `move-pane` — move panes to another tab, or gather them in a new one

```json
{ "cmd": "move-pane", "pane_id": 42, "tab_id": 4 }
{ "cmd": "move-pane", "pane_ids": [42, 43, 51], "new_tab": true, "title": "SOC2" }
```

Carries the panes, in the order given, to the end of the destination tab, one full-height column each. `pane_id` and `pane_ids` can both be given (they add up; a repeated id counts once). The destination is either `tab_id` (an existing tab, from `list-tabs` or a pane's `tab_id`) or `"new_tab": true`, optionally with `title`; the new tab is inserted right after the tab on screen. `title` without `new_tab` is refused: `set-tab-title` renames an existing tab.

What does not change: the tab on screen stays on screen (a new tab is **not** shown), and the focused pane keeps the keyboard, unless it is one of the panes leaving, in which case its tab focuses another of its own panes. Each pane keeps its process, its Claude session, its custom title and its minimized state; it leaves its subject behind, like any pane changing tab.

A source tab whose every pane leaves closes; its id and title come back in `closed_tabs`. If that tab is the one on screen, the whole move is refused (use `merge-tab`). All panes and the destination must be in one window. Every check runs before anything moves: an error means nothing moved. A pane already in the destination is no error, it is listed in `unchanged`.

Response:

```json
{ "ok": true, "data": {
  "tab_id": 12,
  "moved": [ { "pane_id": 42, "from_tab_id": 3 }, { "pane_id": 43, "from_tab_id": 5 } ],
  "unchanged": [],
  "closed_tabs": [ { "tab_id": 5, "title": "api" } ]
} }
```

`from_tab_id` is what sends a pane back: `{"cmd":"move-pane","pane_id":42,"tab_id":3}`.

---

### `merge-window` — merge a whole window into another

```json
{ "cmd": "merge-window", "source_window": 1, "target_window": 0 }
```

Moves **every tab** of `source_window` into `target_window` (preserving order), then closes the now-empty source window. Windows are addressed by the `window` index reported in `list-tabs` / `list-panes`. The two indices must differ; the target is validated before the source is drained, so an invalid target never loses tabs.

This is the deterministic, scriptable counterpart of the `Cmd+Ctrl+Shift+M` keyboard shortcut (which instead opens an interactive window-picker overlay).

Response: `{ "ok": true }`.

---

### `swap-pane` — swap two panes

```json
{ "cmd": "swap-pane", "pane_id_a": 42, "pane_id_b": 99 }
```

Both panes must be in the same tab.

- **Same column** swaps the two panes within their column.
- **Different columns** swaps whole columns, like `Cmd+Shift+Left/Right`. Adjacent columns linked by a subject move together when swapped with an outside column. Within that group, the two selected columns swap individually.

After either operation Kova regroups any separated members in the order shown in `Cmd+P`.

Response: `{ "ok": true }`.

---

### `resize-pane` — adjust the ratio of a split

```json
{ "cmd": "resize-pane", "pane_id": 42,
  "axis": "horizontal" | "vertical",
  "direction": "grow" | "shrink",
  "amount_pct": 5.0 }
```

| Field | Default | Range | Meaning |
|---|---|---|---|
| `axis` | `"horizontal"` | — | `horizontal` resizes the **column** containing `pane_id`; `vertical` resizes the **row** within its column |
| `direction` | required | `grow` \| `shrink` | what to do to the pane's column/row |
| `amount_pct` | `5.0` | `[0.1, 50.0]` | percentage of weight to transfer (one keyboard nudge ≈ 5%) |

Equivalent of `Cmd+Ctrl+Arrows` keyboard resize, addressable by pane ID. Returns an error if the pane has no neighbor along the chosen axis (e.g. `vertical` on a column with a single row).

Response: `{ "ok": true }`.

---

### `rename-pane` — set a pane's sticky title

```json
{ "cmd": "rename-pane", "pane_id": 42, "title": "agent: claude" }
```

Sets the pane's custom title — the same field that `Cmd+Option+R` and `OSC 1` write to. Sticky: survives OSC 0/2 (window title) sequences emitted by programs running in the pane. Pass `"title": null` to clear (pane falls back to its OSC 0/2 / auto-derived title).

One thing outranks it in the pane's display title: the current agent conversation name (`agent_session_name` in `list-panes`). A sticky title outlives whatever the pane is used for next, so a pane running a named session shows that name, and the custom title reappears once the session ends or its name is cleared. The per-pane status bar uses the separate rule described under `list-panes`.

Response: `{ "ok": true }`.

---

### `set-home-tab`, `set-home-topics`, `get-home` — the home tab

```json
{ "cmd": "set-home-tab", "tab_id": 3 }
{ "cmd": "set-home-topics", "topics": [ { "label": "Search bug: tests to approve", "session_id": "3f2a…", "current": true } ] }
{ "cmd": "get-home" }
```

The home tab is always first in its window, holds a single pane, and shows on its left the panes its
agent talks about (`docs/home-tab-spec.md`). `tab_id: null` unmarks it. `set-home-topics` replaces
the whole list (12 at most, `[]` clears it) and answers `{"topics":1,"unresolved":[],"dismissed":[]}`: `dismissed`
holds the labels the user took off the column, by closing their pane or with their cross (ignored until their conversation is open
again, so stop declaring them), `unresolved`
holds the labels whose pane or conversation is not open. `get-home` answers the rows of the column
with their live state, or no `data` when there is no home tab. `visible` is true when the column is on
screen, in the home tab or, with `[home] column_on_every_tab`, in any tab of its window.

`close-pane`, `close-tab`, `merge-tab`, `move-pane` and `split` answer an error when they would
close, fill or empty the home tab. Without a `tab_id`, `split` acts on the tab on screen: while the user
is on the home tab, give the `tab_id` of another tab, or use `new-tab`. Kova.app only.

---

### `find-panes` — which pane talks about X

```json
{ "cmd": "find-panes", "query": "invoice export", "limit": 8 }
```

Finds the open panes, then the closed conversations, that carry every word of `query` (split on spaces
and commas, case ignored) in their name, directory, subject, conversation or, when none of those has it,
on their screen. It reads the same index as `Cmd+Shift+F`, on a worker thread. `limit` (8 by default, 50
at most) caps each list. The home tab's pane is left out: its agent talks about every subject.

```json
{ "ok": true, "data": {
  "panes": [ { "pane_id": 42, "tab_id": 3, "tab": "Work", "title": "Billing", "cwd": "/src/app",
    "agent": "Claude", "session_id": "3f2a…", "state": "idle", "hidden": false,
    "named": false, "mentions": 12, "snippet": "…the invoice export fails on…" } ],
  "panes_total": 1,
  "closed": [ { "session_id": "9b1c…", "agent": "Claude", "title": "Export the invoices", "cwd": "/src/app",
    "last_active": 1766400000, "hidden": false, "mentions": 3, "snippet": "…" } ],
  "closed_total": 1
} }
```

Ranked: all the words in the name first (`named`), then whole words before pieces of longer ones, then
`mentions`, how often the rarest word is said. `snippet` is the latest line that says it, lowercased.
`state` is the one of `get-home`. `hidden` marks what sits under a `[home] hidden_dirs` folder: a caller
that shows results to others leaves it out. When nothing has every word, the panes that have some of them
come back with the others in `missing`. Conversations of Codex and Pi are not indexed: their panes are
found by name and screen. Kova.app only.

---

### `list-subjects` — the subjects of every tab

```json
{ "cmd": "list-subjects" }
```

A subject is a named group of panes inside one tab, drawn in `Cmd+P` as a box under its name. The same name in two tabs identifies two subjects. Each subject's panes are consecutive in the layout and in `list-panes`, in column then row order. When restoring an older layout, Kova gathers separated members at the first member's position, preserving their relative order and subject assignments.

The response lists one entry per subject, tab by tab, in the order `Cmd+P` draws the boxes. Empty subjects come first, followed by each occupied box where its first member sits.

```json
{ "ok": true, "data": [
  { "tab_id": 3, "window": 0, "tab_index": 0, "name": "idle", "color": 2, "pane_ids": [] },
  { "tab_id": 3, "window": 0, "tab_index": 0, "name": "auth", "color": 4, "pane_ids": [42, 57] }
] }
```

`color` is the subject's color, an index into the tab palette (the same indices as `set-tab-color`): drawn at random when the subject is created, among the colors its tab uses least (ties broken at random), then kept across relaunches. The user can change it (right-click on the band, `c` on the header in `Cmd+P`), and so can `set-subject-color`. It frames the subject's box in `Cmd+P` and paints its band in the strip Kova draws under the tab bar. `pane_ids` follows the tab's order. To follow changes instead of polling, `subscribe` to `subjects`: the event carries this same list whenever anything in it changes. A pane id dies with its pane (see `list-panes`); a client that must remember which conversation sits in which subject keys on the pane's `agent_session_id`. Kova.app only: a library host answers `command not supported by this host`.

---

### `set-pane-subject` — file a pane under a subject, or take it out

```json
{ "cmd": "set-pane-subject", "pane_id": 42, "subject": "auth" }
{ "cmd": "set-pane-subject", "pane_id": 42, "subject": null }
```

With a name, files the pane under that subject of its own tab, as `Cmd+→` does; a name the tab does not have yet creates the subject. A pane already in another subject moves to this one. A pane that is not next to the subject's members moves on screen right after the last one, so the layout shows the box as `Cmd+P` draws it; one already next to the box stays put. With `null`, takes the pane out of its subject, as `Cmd+←` does: a pane from the middle of the box moves past its last member, so it lands right under the box, and the subject stays even left empty. Taking out a pane that is in no subject does nothing and is not an error.

`subject` is required (a forgotten field never reads as "take it out"). The name is trimmed; it must not be empty, hold a control character, or exceed 200 characters. An open `Cmd+P` is redrawn with the new boxes.

Response: `{ "ok": true, "data": { "tab_id": 3, "subject": "auth", "created": false } }`. Error: `pane <id> not found`.

---

### `rename-subject` — rename a subject of a tab

```json
{ "cmd": "rename-subject", "tab_id": 3, "name": "auth", "new_name": "login" }
```

Renames the subject in place, its panes following, as Enter on its header in `Cmd+P` does. A `new_name` the tab already has merges the two: the renamed subject's panes join the other one, which keeps its place, and move on screen right after its members unless they already sit next to them. Names are checked as in `set-pane-subject`.

Response: `{ "ok": true, "data": { "merged": false } }`. Errors: `tab <id> not found`, `tab <id> has no subject "<name>"`.

---

### `delete-subject` — delete a subject of a tab

```json
{ "cmd": "delete-subject", "tab_id": 3, "name": "auth" }
```

Deletes the subject. Its panes stay open where they are, out of any box. Unlike `Cmd+⌫` on the header in `Cmd+P`, nothing is confirmed: the client asked.

Response: `{ "ok": true, "data": { "released": 2 } }` — how many panes the subject held. Errors as in `rename-subject`.

---

### `set-subject-color` — choose a subject's color

```json
{ "cmd": "set-subject-color", "tab_id": 3, "name": "auth", "color": 4 }
```

Gives the subject a color of the tab palette, `0` to `5` (the same indices as `set-tab-color`). It is saved with the session and repaints the subject's box in `Cmd+P` and its band in the strip together. Required and never `null`: a subject always has a color.

Response: `{ "ok": true, "data": { "color": 4 } }`. Errors as in `rename-subject`, plus `"color" must be 0..5`.

---

### `dispatch-action` — trigger any keyboard action by name

```json
{ "cmd": "dispatch-action", "action": "next-tab", "pane_id": 42 }
```

Runs the exact same handler as the corresponding keyboard shortcut — this is the generic bridge that makes **every** keybinding scriptable, so Kova can be fully driven from Claude Code / shell. The typed commands above (`split`, `resize-pane`, `swap-pane`, `move-pane`, `merge-tab`, `merge-window`, `rename-pane`, `close-tab`, `close-pane`) remain the preferred path when you want to address a specific pane/tab/window by ID; `dispatch-action` covers everything else and acts on the *focused* pane / active tab.

| Field | Default | Meaning |
|---|---|---|
| `action` | required | one of the action names below |
| `pane_id` | omitted | if given, that pane's window is focused first and the action runs there; otherwise the action runs against the key window |

Response: `{ "ok": true }`, or `{ "ok": false, "error": "unknown action: ..." }`.

**Action names** (kebab-case; the table is `action_from_ipc_name` in `src/keybindings.rs`):

```
new-tab  close-pane-or-tab  close-tab  close-window  kill-window  new-window
reopen-closed-pane                 (put the last closed pane back, conversation included)
vsplit  hsplit  vsplit-root  hsplit-root  equalize  repaint-pane
prev-tab  next-tab  switch-tab-1 … switch-tab-9
navigate-up|down|left|right        (move focus between panes)
swap-up|down|left|right            (swap panes/columns)
reparent-up|down|left|right        (move a pane across the tree)
resize-left|right|up|down          (ratio resize, ±5%)
edge-grow-left|right               (grow the focused pane's edge)
minimize-pane  restore-minimized
next-attention                     (focus the next unread pane, else an idle Claude session; skips minimized panes)
history-back|history-forward       (walk the panes you visited, back then forward; skips minimized panes)
detach-tab  break-pane  merge-tab  merge-window
rename-tab  rename-pane            (open the inline rename editor)
open-recent-project  open-search  open-pane-switcher   (open an overlay)
open-unread-switcher               (the pane switcher, listing only panes with a bell, an unread completion or a question)
open-working-switcher              (the pane switcher, listing only panes where something runs: agent working or waiting on its background shells, or a program with no agent)
toggle-bookmark                    (bookmark the focused pane's conversation)
toggle-anchor  focus-anchor         (anchor the focused pane; jump to the first anchor)
copy  copy-raw  paste  toggle-filter
toggle-help  mem-report
```

Note: a few actions open an **interactive overlay** that then expects keyboard input — `merge-tab`, `merge-window`, `detach-tab` (when several windows exist), `rename-tab`, `rename-pane`, `open-recent-project`, `open-search`, `open-pane-switcher`, `open-unread-switcher`, `open-working-switcher`. For headless automation, prefer the deterministic typed commands where one exists (e.g. `merge-window` with explicit indices, `rename-pane` with a title).

---

### `send-keys` — write text to a pane's PTY

```json
{ "cmd": "send-keys", "pane_id": 42, "text": "ls -la\n" }
```

Sends raw bytes to the shell's stdin. Use `\n` to submit a command line. Control bytes are forwarded verbatim — e.g. send the byte `0x03` for Ctrl-C, `0x1b` for Esc.

Response: `{ "ok": true }`.

---

### `set-tab-title` — override the auto-derived tab title

```json
{ "cmd": "set-tab-title", "pane_id": 42, "title": "build watch" }
```

Pass `"title": null` to clear the override (tab falls back to the auto title, e.g. shell CWD).

Response: `{ "ok": true }`.

---

### `set-tab-color` — color the tab holding a pane

```json
{ "cmd": "set-tab-color", "pane_id": 42, "color": 4 }
```

`color` is an index into the same six-color palette the tab bar's right-click menu offers:
`0` red, `1` orange, `2` yellow, `3` green, `4` blue, `5` violet. Pass `"color": null` to
clear it (tab falls back to the default background). Anything outside `0..5` is refused
rather than wrapped.

Response: `{ "ok": true }`.

---

### `get-pane-content` — capture the rendered text of one or more panes

```json
{ "cmd": "get-pane-content",
  "panes": "all" | [42, 43, ...],
  "mode": "visible" | "scrollback" | "all",
  "trim_trailing_blank_lines": true }
```

| Field | Default | Meaning |
|---|---|---|
| `panes` | `"all"` | which panes to dump (string `"all"`, integer array, or omitted) |
| `pane_id` | | one pane, same as `"panes": [N]`; not with `panes` |
| `mode` | `"visible"` | `visible` = current grid only; `scrollback` = scrollback only; `all` = scrollback + grid |
| `trim_trailing_blank_lines` | `true` | drop fully-blank lines at the very end of each pane's output |

Per-line trailing whitespace from grid padding is always stripped. Wrapped grid lines (long output rewrapped at column boundary) are reassembled into a single logical line.

Response:

```json
{ "data": { "panes": [
  { "id": 42, "text": "...", "cols": 80, "rows": 24, "cursor": { "row": 1, "col": 20 } },
  { "id": 99, "error": "not found" }
] } }
```

`cols` and `rows` are the pane's terminal size. A pane scrolled entirely off-screen (a tab wider than the window) keeps the size it had until it is on screen again: a window resize does not reach it, so it does not redraw for nothing.

Per-pane errors don't fail the whole request — missing IDs come back as `{ "id": ..., "error": "not found" }` entries inside the array.

---

### `count-pane-content` — measure what `get-pane-content` would return

Same input fields as `get-pane-content`. Returns sizes only (no `text`):

```json
{ "data": {
  "total_chars": 12345, "total_bytes": 13800,
  "panes": [
    { "id": 42, "chars": 4000, "bytes": 4500 },
    { "id": 99, "error": "not found" }
  ]
} }
```

`chars` is Unicode code points (useful for LLM cost estimation), `bytes` is the UTF-8 byte length (useful for sizing network buffers). They differ when the pane contains multi-byte characters (emoji, box-drawing, accents).

Use this **before** `get-pane-content` to decide whether the payload is worth fetching — there is no server-side cap on response size.

---

### `wait-for-completion` — block until a shell command finishes

```json
{ "cmd": "wait-for-completion", "pane_id": 42, "timeout_ms": 30000 }
```

| Field | Default | Max | Meaning |
|---|---|---|---|
| `pane_id` | required | — | pane to watch |
| `timeout_ms` | `30000` | `300000` | give up after this many ms |

Returns when the pane is marked completed — by the shell's **OSC 133;D** or by the IPC `mark-completed` command (Claude Code's `Stop` hook) — or when the deadline passes.

Response:

```json
{ "data": { "completed": true,  "pane_id": 42, "timed_out": false } }
{ "data": { "completed": false, "pane_id": 42, "timed_out": true  } }
{ "ok": false, "error": "pane 42 closed during wait" }
```

**Requires something to mark completion.** For a shell, that is shell integration emitting OSC 133 sequences; most modern prompt frameworks (Starship, Powerlevel10k, fig/atuin, vscode-shell-integration) do this automatically. For a Claude Code session, the `Stop` hook's `mark-completed`. With neither, this command always times out.

**Semantics — sticky flag.** Kova's `command_completed` flag is set on OSC 133;D or `mark-completed`, and stays set until the next command or turn starts: OSC 133;C, `mark-started`, or a `send-keys` whose text contains a newline or carriage return. Implications:

- If the wait arrives **after** the command already finished, it returns `completed: true` immediately.
- Calling `wait-for-completion` twice in a row without sending a new command in between returns `completed: true` both times. The flag isn't consumed by observation. The intended pattern is `send-keys` → `wait-for-completion`, never two waits without a send in between.
- Focusing the pane doesn't consume it either. The completion *dot* is acknowledged when you look at the pane, but that ack is a separate flag — a user switching panes can't make a pending `wait-for-completion` miss its event.

**Long timeouts.** The connection-thread timeout is automatically extended to `timeout_ms + 2s`, so you can ask for a long wait without the connection dying first.

---

### `subscribe` — stream state changes as they happen

```json
{ "cmd": "subscribe", "events": ["focus", "pane-status", "pane-working", "pane-open", "pane-close", "subjects"] }
```

Turns this connection into an event stream. `events` is optional — omit it to get
every topic. An unknown name is an error, not a silently ignored entry: a typo
would otherwise leave the client waiting forever for events that never come.

The **response is a snapshot** of the current state, so a subscriber never needs a
separate `list-panes` to bootstrap, and has no gap between "what is true now" and
"what changed since":

```json
{ "ok": true, "data": {
  "events": ["focus", "pane-status", "pane-working", "pane-open", "pane-close", "subjects"],
  "app_active": true,
  "focus": { ...pane object, or null... },
  "panes": [ ...same objects as `list-panes`... ],
  "subjects": [ ...same entries as `list-subjects`... ]
} }
```

Every line after that is one event, told apart from a response by its `event` key:

| `event` | Payload | Fires when |
|---|---|---|
| `focus` | `app_active`, `reason`, `pane` (a pane object, or `null`) | the pane holding the user's attention changed |
| `pane-status` | `pane_id`, `awaiting`, `awaiting_since` | a pane raised or retracted its `awaiting` flag |
| `pane-working` | `pane_id`, `working` | a pane started or stopped working |
| `pane-open` | `pane` | a pane appeared |
| `pane-close` | `pane_id`, `window`, `tab` | a pane went away |
| `subjects` | `subjects` (the whole `list-subjects` answer) | a subject was created, renamed, recolored, deleted or moved, or a pane was filed into or out of one — from Cmd+P, a split inheriting its subject, a closed pane or tab, or IPC |
| `ping` | — | 30 s of silence (see below) |

**`focus` folds "is Kova even frontmost" into the same stream.** Leaving Kova for
another app emits `focus` with `pane: null` and `reason: "app-inactive"`; coming
back emits the pane with `reason: "app-active"`. A client tracking where the
user's attention goes therefore doesn't have to join this stream with the system's
active-app notifications — "which pane is focused" and "you are actually looking
at it" are one fact here. `reason` is one of `pane`, `tab`, `window`, `session`,
`app-active`, `app-inactive`, `no-key-window`, and always names the *coarsest*
true hop: a pane change that is also a tab change reads `tab`.

`session` is the one that does not involve moving: the focused pane is the same,
but the agent conversation in it changed — you launched an agent, it ended,
or its name changed through `/rename`, right where you already were. The conversation is deliberately part of the focused
pane's identity rather than just its payload, because a client keyed on
conversations would otherwise hear about a session started in place only when the
user next happened to leave the pane and come back.

Notes that matter when writing a client:

- **Redundant edges, never gaps.** The subscription is registered before the
  snapshot is built, so an event firing in between is delivered right after the
  snapshot instead of being lost. Every event carries absolute state, so applying
  one you already knew about changes nothing.
- **A `ping` every 30 s of silence.** It is how Kova notices a client that died
  without closing, and how a client notices Kova is gone — treat a long silence
  (say 90 s) as a dead link, reconnect, and re-subscribe.
- **Falling behind gets you disconnected.** Each subscriber has a bounded queue
  (256 events). A client that stops reading is dropped rather than served a hole:
  it has to reconnect, and the fresh snapshot resyncs it. This is what keeps a
  slow client from ever stalling Kova's render loop — the main thread only pushes
  to those queues, and the connection's own thread does the socket write.
- **The connection is one-way once subscribed.** Kova stops reading it. Open a
  second connection for commands.
- **`focus` is compared every frame; the pane sweep runs at ~4 Hz.** So
  `pane-status` / `pane-working` / `pane-open` / `pane-close` / `subjects` can lag a change by
  up to ~250 ms, while `focus` is reported on the next frame.
- **The socket name carries Kova's pid**, so a Kova restart moves it. A long-lived
  subscriber needs to re-glob `/tmp/kova-*.sock` and re-subscribe.
- **A library host serves it too**, over its panes in the socket's model (window 0,
  one tab per pane). Its `focus` is the pane whose view has the keyboard in the
  host's key window, and `app_active` is the host app being frontmost: `app-inactive`
  means the host went to the background, `no-key-window` that the host is in front
  but the keyboard is elsewhere in it (an editor next to the terminal), and moving
  between two panes reads `tab`. Its sweep runs every fps/4 calls of the host's
  poll, so the ~250 ms holds when the host polls at Kova's frame rate.

## Common patterns

### Run a command and capture its output

```bash
SOCK=$KOVA_SOCKET
PID=$KOVA_PANE_ID

# 1. Send the command
printf '%s' "{\"cmd\":\"send-keys\",\"pane_id\":$PID,\"text\":\"make build\\n\"}" | nc -U $SOCK

# 2. Wait for it to finish (max 5 min)
printf '%s' "{\"cmd\":\"wait-for-completion\",\"pane_id\":$PID,\"timeout_ms\":300000}" | nc -U $SOCK

# 3. Fetch what was printed
printf '%s' "{\"cmd\":\"get-pane-content\",\"panes\":[$PID],\"mode\":\"all\"}" | nc -U $SOCK \
  | jq -r '.data.panes[0].text'
```

### Follow the user's attention

```bash
# One line per change; the first line is the snapshot.
printf '%s' '{"cmd":"subscribe","events":["focus"]}' | nc -U $KOVA_SOCKET \
  | jq -r 'if .ok then "snapshot: \(.data.focus.cwd // "-")" else "\(.reason): \(.pane.cwd // "-")" end'
```

### Spawn an agent in a new tab

```bash
printf '%s' '{"cmd":"new-tab","cwd":"/Users/me/projects/foo","command":"claude --resume"}' \
  | nc -U $KOVA_SOCKET
```

### Decide whether to fetch a large dump

```bash
SIZE=$(printf '%s' '{"cmd":"count-pane-content","panes":"all","mode":"all"}' \
  | nc -U $KOVA_SOCKET | jq '.data.total_chars')

if [ "$SIZE" -lt 100000 ]; then
  printf '%s' '{"cmd":"get-pane-content","panes":"all","mode":"all"}' | nc -U $KOVA_SOCKET
else
  echo "skipping — $SIZE chars is too much"
fi
```

## Notes

- All operations run on Kova's main thread (AppKit requirement). The IPC listener thread forwards parsed commands via an mpsc channel; the main thread processes them on its render tick (~60 Hz). End-to-end latency for a request is typically a single-digit number of milliseconds.
- `wait-for-completion` is the only command that can defer its response across multiple ticks — it doesn't block the main thread or freeze the UI.
- `subscribe` is the only command that keeps writing after its response. Events are produced on the main thread by diffing the previous state on the render tick — there is no single mutation site to hook, since focus moves from a dozen places and `working` / `awaiting` are derived rather than set. They are then handed to per-subscriber bounded queues; the socket write happens on the subscriber's own connection thread, so no client can slow the terminal down. When nobody is subscribed, the whole path costs one atomic load per tick.
- The socket file is removed both on graceful shutdown and on panic (via a guard); a stale socket from a previous crash is cleaned up at startup.
