//! Unix socket IPC server for external process control.
//!
//! Listens on `/tmp/kova-{pid}.sock` and accepts JSON commands from clients.
//! A connection is a stream of newline-delimited JSON requests, each answered by
//! one response line. All window/pane mutations are forwarded to the main thread
//! via mpsc channel.
//!
//! One command breaks that shape: `subscribe` turns the connection into a
//! one-way event stream (see the "Event subscriptions" section at the bottom).
//! After its response — a snapshot of the current state — Kova pushes one JSON
//! line per state change and never reads from that connection again.
//!
//! The commands that only need panes and tabs are run by `host::dispatch`
//! against whatever app holds them (`host::IpcHost`); the app keeps the rest.

pub mod host;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};

/// Maximum length of a single JSON line from a client (64 KB).
/// A `ui-show` carries a view of up to 512 KiB (`docs/pane-ui-spec.md` § 4).
const MAX_LINE_LEN: usize = 1024 * 1024;

/// How many colors the tab palette holds. Mirrors `tab_colors::TAB_COLORS`, which is what
/// the right-click menu offers; an index outside it would be silently wrapped at draw time.
const TAB_COLOR_COUNT: usize = crate::tab_colors::TAB_COLORS.len();

/// Filter for commands that act on a set of panes.
pub enum PaneFilter {
    /// All panes across all windows.
    All,
    /// Specific pane IDs (preserves caller's order, including duplicates).
    Ids(Vec<u32>),
}

/// A command received from an IPC client.
pub enum IpcCommand {
    /// Create a new split in the focused pane of the active window, or, with
    /// `tab_id`, a last column in that tab without showing it.
    Split {
        direction: String,
        cmd: Option<String>,
        cwd: Option<String>,
        tab_id: Option<u32>,
        /// Stands for the tab holding this pane: turned into `tab_id` before
        /// the command runs.
        pane_id: Option<u32>,
        /// Press Enter after `cmd` once the shell is ready.
        run: bool,
    },
    /// List all panes across all windows.
    ListPanes,
    /// Close a pane by its ID.
    ClosePaneById(u32),
    /// Write text to a pane's PTY.
    SendKeys { pane_id: u32, text: String },
    /// Focus a pane by its ID (switching tab/window if needed).
    FocusPane(u32),
    /// Resume the agent a launch restore left asleep in a pane, without
    /// focusing it (`Surface::wake`).
    WakePane(u32),
    /// Pause the agent in a pane to free what it holds, as `p` in Cmd+P does
    /// (`Surface::pause`): refused while the agent works.
    PausePane(u32),
    /// A pane UI command (`ui-show`, `ui-update`, `ui-update-card`,
    /// `ui-close`, `ui-wait`), served on the main thread by `crate::ui_board`.
    /// `ui-wait` is served by `handle_connection` itself, like `ask`.
    Ui(Box<crate::ui_board::UiRequest>),
    /// Create a new tab with an optional CWD and command.
    NewTab {
        cwd: Option<String>,
        cmd: Option<String>,
    },
    /// Set the custom title of the tab containing the given pane.
    /// `title: None` clears the custom title (falls back to auto-derived title).
    SetTabTitle { pane_id: u32, title: Option<String> },
    /// Set the color of the tab containing the given pane.
    /// `color: None` clears it (tab falls back to the default background).
    SetTabColor { pane_id: u32, color: Option<usize> },
    /// Return the rendered text of the requested panes.
    GetPaneContent {
        panes: PaneFilter,
        mode: String,
        trim_trailing_blank_lines: bool,
    },
    /// Return the size (chars + bytes) the equivalent `GetPaneContent` would produce.
    /// Lets the caller decide whether the payload is worth fetching — no cap is enforced.
    CountPaneContent {
        panes: PaneFilter,
        mode: String,
        trim_trailing_blank_lines: bool,
    },
    /// Block until `pane_id` is marked completed (OSC 133;D from the shell, or
    /// the `mark-completed` command), or until `timeout_ms` elapses. Returns immediately if the flag is already set.
    WaitForCompletion { pane_id: u32, timeout_ms: u64 },
    /// List all tabs across all windows.
    ListTabs,
    /// Close a tab by ID. Refuses if it would close the last tab (would terminate the app).
    CloseTab(u32),
    /// Merge `source_tab_id` into `target_tab_id`: source columns are appended to target,
    /// then the source tab is removed. Both tabs must live in the same window.
    MergeTab {
        source_tab_id: u32,
        target_tab_id: u32,
    },
    /// Move panes, in order, to the end of an existing tab or of a new one,
    /// without changing the tab on screen. All the panes and the tab must
    /// live in one window.
    MovePanes {
        pane_ids: Vec<u32>,
        target: crate::window::MoveTarget,
    },
    /// Swap two panes. Both must live in the same tab.
    /// Same column → swap inside the column. Different columns → swap the whole columns.
    SwapPane { pane_id_a: u32, pane_id_b: u32 },
    /// Adjust the ratio of the split containing `pane_id`.
    /// `axis = "horizontal"` resizes the column; `axis = "vertical"` resizes the row.
    /// `direction = "grow" | "shrink"`. `amount_pct` is in [0.1, 50.0].
    ResizePane {
        pane_id: u32,
        axis: String,
        direction: String,
        amount_pct: f32,
    },
    /// Set/clear a pane's custom title (sticky — equivalent to OSC 1 or Cmd+Option+R).
    /// `title: None` clears the custom title (pane falls back to OSC 0/2 or auto-derived).
    RenamePane { pane_id: u32, title: Option<String> },
    /// Set/clear the "this pane is waiting for the user" flag. Pushed by the
    /// app running in the pane (Claude Code's hooks) rather than guessed by
    /// Kova. `waiting: false` retracts it; Kova also retracts it on its own
    /// when the pane contradicts the claim (see `Pane::is_awaiting`).
    SetPaneStatus { pane_id: u32, waiting: bool },
    /// Light the pane's "finished command" indicator, as OSC 133;D does.
    /// For apps that must not print on the tty they share with a running
    /// program (Claude Code's `Stop` hook): a write there lands in the middle
    /// of the app's own escape sequences and corrupts the grid.
    MarkCompleted { pane_id: u32 },
    /// Raise the pane's bell flag, as a BEL on its tty does, without writing
    /// to the tty (same reason as `MarkCompleted`: a BEL there can cut one of
    /// the running app's OSC sequences short).
    Bell { pane_id: u32 },
    /// Clear the pane's "finished" flag, as OSC 133;C does when a command
    /// starts. Claude Code's `UserPromptSubmit` hook sends it, so a
    /// `wait-for-completion` issued after a prompt waits for that turn's
    /// `mark-completed` instead of answering at once with the previous one.
    /// Leaves the running indicator to the foreground-process probe: a turn
    /// cut short with Esc fires no `Stop` hook and would strand it.
    MarkStarted { pane_id: u32 },
    /// Trigger any keyboard action by its stable name (see `action_from_ipc_name`).
    /// `pane_id` optionally targets (and focuses) a specific pane's window first;
    /// without it, the action runs against the key window.
    DispatchAction {
        action: String,
        pane_id: Option<u32>,
    },
    /// Merge every tab of `source_window` into `target_window`, then close the
    /// now-empty source window. Windows are addressed by the index reported in
    /// `list-tabs` / `list-panes` (`"window"` field).
    MergeWindow {
        source_window: usize,
        target_window: usize,
    },
    /// Post a desktop notification. Clicking it focuses `pane_id`.
    /// Kova posts it itself because it is the only process that can act on the
    /// click — see `crate::notification`.
    Notify {
        pane_id: Option<u32>,
        title: String,
        message: String,
        sound: bool,
    },
    /// Put a conversation at the head of the anchors — the list Cmd+P opens
    /// with and Cmd+A jumps to. Either a pane of this Kova (`pane_id`), or a
    /// conversation named outright (`cwd`, plus `session_id`/`agent` to reopen
    /// it). Already anchored, it moves to the head rather than appearing twice.
    ///
    /// This is the whole of what an outside tool needs to say "today is this
    /// one". Kova never calls out: it holds its own list and answers this.
    SetAnchor {
        pane_id: Option<u32>,
        cwd: Option<String>,
        session_id: Option<String>,
        agent: Option<String>,
        label: Option<String>,
    },
    /// Empty the anchor list. What a day-boundary looks like from outside —
    /// Kova has no notion of one and never clears the list on its own.
    ClearAnchors,
    /// Re-read `~/.config/kova/config.toml` and apply what can change without
    /// a restart (colors, pane fade, focus outline). Font, keybindings and
    /// terminal geometry keep the values they were started with.
    ReloadConfig,
    /// `kova link invite` or `join` changed the links: listen if they call for
    /// it (`crate::link`). Answered on the connection thread.
    LinkReload,
    /// Read the auto-pause settings (`crate::auto_pause`), or set either or
    /// both and save them to `config.toml`. Kova.app only.
    AutoPause { enabled: Option<bool>, hours: Option<f64> },
    /// Read the frame counters (`crate::renderer::frame_stats`): tick and
    /// frame timings, frames presented or skipped by cause, panes rebuilt,
    /// vertex bytes copied. `reset` zeroes them after the read.
    FrameStats { reset: bool },
    /// Turn this connection into an event stream for the given topics.
    /// The main thread answers with a snapshot of the current state; every
    /// change after that is pushed as its own line. See `topic`.
    Subscribe { topics: u32 },
    /// An agent's question for the user (`kova ask`, `crate::ask`). Kova.app
    /// shows it on a card and answers only when the user does, however long
    /// that takes; the connection then waits for the client's `ack` before the
    /// answer counts as handed over. Served by `handle_connection` itself.
    Ask(Box<crate::ask::Question>),
    /// The questions still waiting on this Kova's card, oldest first (a remote
    /// client shows them on a phone). Served on the main thread from the `Board`.
    ListAsks,
    /// Read the pause of the cards ("Not now"), or set it: `minutes` from now,
    /// 0 ends it. Served on the main thread from the `Board`.
    AskDnd { minutes: Option<u64> },
    /// Answer a pending question from elsewhere than the card (a remote client): the same
    /// `Board` path as a click, so the asker gets it the same way. `action`
    /// and `text` are checked against the question there, not here.
    AnswerAsk {
        id: String,
        action: String,
        text: String,
    },
    /// Take back every question a conversation still has on the card: the user
    /// answered it in the conversation itself (a prompt typed in the pane, or
    /// from a remote client), so the card would only deliver a stale answer.
    /// Nothing is delivered late; a `kova ask` still waiting exits with code 3.
    WithdrawAsks { session_id: String },
    /// The asker replaces the card of one of its questions still on the board
    /// (`docs/decision-cards-spec.md` § 7). `card` is validated on the main
    /// thread, where the question's asker is known.
    UpdateAsk {
        id: String,
        session_id: String,
        card: serde_json::Value,
        message: Option<String>,
    },
    /// The asker takes one of its questions back. Nothing is delivered.
    WithdrawAsk { id: String, session_id: String },
    /// Every pane UI view shown, for a remote client (a phone). Served on the
    /// main thread from the `UiBoard`.
    ListUiViews,
    /// A click on a view's card from a remote client: the window's path, never
    /// a grant (`UiBoard::answer_remote`).
    AnswerUi { view_id: String, card_id: String, action: String, text: String, card_version: Option<u32> },
    /// Every subject of every tab, with the panes filed under it, in the order
    /// Cmd+P draws them.
    ListSubjects,
    /// Make a tab the home tab (`docs/home-tab-spec.md`), or unmark it.
    SetHomeTab { tab_id: Option<u32> },
    /// What the home tab's agent is talking about: the whole list.
    SetHomeTopics(Vec<crate::home::Topic>),
    /// The home tab and its column, as shown.
    GetHome,
    /// Which panes, and which closed conversations, talk about `query`
    /// (`crate::pane_search`). Answered from a worker thread.
    FindPanes { query: String, limit: usize },
    /// File a pane under a subject of its tab, created when the tab has none by
    /// that name (Cmd+Right / Cmd+Shift+Right). `subject: None` takes it out of
    /// its subject, as Cmd+Left does.
    SetPaneSubject {
        pane_id: u32,
        subject: Option<String>,
    },
    /// Rename a subject of a tab; a name the tab already has merges the two
    /// (Enter on the subject's header in Cmd+P).
    RenameSubject {
        tab_id: u32,
        name: String,
        new_name: String,
    },
    /// Delete a subject of a tab. Its panes stay open, out of any box
    /// (Cmd+Backspace on the header, without the confirmation).
    DeleteSubject { tab_id: u32, name: String },
    /// Give a subject of a tab a color of the tab palette (the strip's
    /// right-click menu, Cmd+P's `c`).
    SetSubjectColor {
        tab_id: u32,
        name: String,
        color: usize,
    },
}

/// How long the IPC connection thread should wait for the main thread's response.
/// Most commands reply within microseconds; `wait-for-completion` may legitimately
/// take up to its requested timeout, so we extend the deadline accordingly.
pub fn command_recv_timeout(cmd: &IpcCommand) -> std::time::Duration {
    match cmd {
        IpcCommand::WaitForCompletion { timeout_ms, .. } => {
            // Add a 2s buffer so the main thread always has time to send back
            // the timeout response itself before the connection gives up.
            std::time::Duration::from_millis(timeout_ms.saturating_add(2_000))
        }
        // The first search of a machine reads every transcript.
        IpcCommand::FindPanes { .. } => std::time::Duration::from_secs(60),
        _ => std::time::Duration::from_secs(10),
    }
}

/// Response sent back to the IPC client.
pub enum IpcResponse {
    Ok { data: Option<serde_json::Value> },
    Error { message: String },
}

impl IpcResponse {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        match self {
            IpcResponse::Ok { data } => {
                let mut obj = serde_json::json!({"ok": true});
                if let Some(d) = data {
                    obj["data"] = d.clone();
                }
                obj
            }
            IpcResponse::Error { message } => {
                serde_json::json!({"ok": false, "error": message})
            }
        }
    }
}

/// `get-pane-content` reply: one entry per requested id, in request order
/// (duplicates kept), `{"id", "error": "not found"}` for an id `find` misses.
pub fn pane_content_response(
    ids: Vec<u32>,
    mut find: impl FnMut(u32) -> Option<serde_json::Value>,
) -> IpcResponse {
    let mut entries: Vec<serde_json::Value> = Vec::with_capacity(ids.len());
    for pane_id in ids {
        match find(pane_id) {
            Some(entry) => entries.push(entry),
            None => entries.push(serde_json::json!({
                "id": pane_id,
                "error": "not found",
            })),
        }
    }

    IpcResponse::Ok {
        data: Some(serde_json::json!({ "panes": entries })),
    }
}

/// `count-pane-content` reply: per-pane `(chars, bytes)` from `measure`, totals
/// over the panes found, and a "not found" entry for each id it misses.
pub fn pane_count_response(
    ids: Vec<u32>,
    mut measure: impl FnMut(u32) -> Option<(usize, usize)>,
) -> IpcResponse {
    let mut entries: Vec<serde_json::Value> = Vec::with_capacity(ids.len());
    let mut total_chars: u64 = 0;
    let mut total_bytes: u64 = 0;

    for pane_id in ids {
        match measure(pane_id) {
            Some((chars, bytes)) => {
                total_chars += chars as u64;
                total_bytes += bytes as u64;
                entries.push(serde_json::json!({
                    "id": pane_id,
                    "chars": chars,
                    "bytes": bytes,
                }));
            }
            None => entries.push(serde_json::json!({
                "id": pane_id,
                "error": "not found",
            })),
        }
    }

    IpcResponse::Ok {
        data: Some(serde_json::json!({
            "total_chars": total_chars,
            "total_bytes": total_bytes,
            "panes": entries,
        })),
    }
}

/// A pending IPC request: the command plus a channel to send the response back.
pub type IpcRequest = (IpcCommand, mpsc::Sender<IpcResponse>);

/// Guard that removes the socket file on drop.
struct SocketCleanup {
    path: PathBuf,
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        log::debug!("IPC socket removed: {}", self.path.display());
    }
}

/// Start the IPC server on a background thread.
///
/// Returns the receiver end of the channel — the main thread polls this
/// in its timer tick to process commands.
pub fn start() -> mpsc::Receiver<IpcRequest> {
    start_at(socket_path())
}

/// `start`, listening on `path`. Kova.app listens on `socket_path()`. The
/// bind happens on the listener thread, so a failure is only logged: Kova.app
/// runs on without a socket.
pub fn start_at(path: PathBuf) -> mpsc::Receiver<IpcRequest> {
    let (tx, rx) = mpsc::channel::<IpcRequest>();

    std::thread::Builder::new()
        .name("ipc-listener".into())
        .spawn(move || {
            let listener = match bind(&path) {
                Ok(l) => l,
                Err(e) => {
                    log::error!("IPC: failed to bind {}: {}", path.display(), e);
                    return;
                }
            };
            serve(listener, path, tx);
        })
        .expect("failed to spawn IPC listener thread");

    rx
}

/// `start_at` for a host linking the library (`crate::embed`): the socket is
/// bound on the calling thread, so the caller learns whether it is served;
/// only accepting runs on the listener thread.
pub fn start_bound(path: PathBuf) -> std::io::Result<mpsc::Receiver<IpcRequest>> {
    let listener = match bind(&path) {
        Ok(l) => l,
        Err(e) => {
            log::error!("IPC: failed to bind {}: {}", path.display(), e);
            return Err(e);
        }
    };
    let (tx, rx) = mpsc::channel::<IpcRequest>();
    let thread_path = path.clone();
    let spawned = std::thread::Builder::new()
        .name("ipc-listener".into())
        .spawn(move || serve(listener, thread_path, tx));
    if let Err(e) = spawned {
        // The listener died with the closure; nothing serves the file.
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(rx)
}

/// Bind the socket at `path`, owner-only, replacing a stale file left by a
/// crash.
fn bind(path: &std::path::Path) -> std::io::Result<UnixListener> {
    // Remove stale socket from a previous crash
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }

    // Tighten umask so the socket inode is born owner-only (closes the
    // TOCTOU window between bind() and the chmod below).
    #[cfg(unix)]
    let prev_umask = unsafe { libc::umask(0o077) };

    let bound = UnixListener::bind(path);

    #[cfg(unix)]
    unsafe {
        libc::umask(prev_umask);
    }

    let listener = bound?;

    // Belt and suspenders: enforce 0o600 even if umask didn't take.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }

    Ok(listener)
}

/// Accept connections forever, one thread per connection, each request sent
/// to the main thread through `tx`. The socket file is removed when this
/// returns or panics.
fn serve(listener: UnixListener, path: PathBuf, tx: mpsc::Sender<IpcRequest>) {
    // Guard ensures cleanup even on panic
    let _cleanup = SocketCleanup { path: path.clone() };

    log::info!("IPC: listening on {}", path.display());

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                log::warn!("IPC: accept error: {}", e);
                continue;
            }
        };

        let tx = tx.clone();
        std::thread::Builder::new()
            .name("ipc-conn".into())
            .spawn(move || {
                handle_connection(stream, tx);
            })
            .ok();
    }
}

/// Handle a single client connection: read one JSON line, dispatch, respond.
fn handle_connection(stream: std::os::unix::net::UnixStream, tx: mpsc::Sender<IpcRequest>) {
    // Set a read timeout so a misbehaving client doesn't block the thread forever
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));

    let mut reader = BufReader::new(&stream);
    let mut writer = &stream;

    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        // Bound each read so an unterminated line can't grow memory without
        // limit — the length check must happen BEFORE the full line is buffered.
        match std::io::Read::by_ref(&mut reader)
            .take((MAX_LINE_LEN + 2) as u64)
            .read_until(b'\n', &mut buf)
        {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                log::debug!("IPC: read error: {}", e);
                break;
            }
        }
        while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
            buf.pop();
        }
        if buf.len() > MAX_LINE_LEN {
            let resp = IpcResponse::Error {
                message: "request too large".to_string(),
            };
            let _ = writeln!(writer, "{}", resp.to_json());
            break;
        }

        let line = String::from_utf8_lossy(&buf).trim().to_string();
        if line.is_empty() {
            continue;
        }

        let response = match parse_command(&line) {
            Ok(IpcCommand::Subscribe { topics }) => {
                // Register BEFORE asking the main thread for the snapshot. An event
                // that fires in between then lands in this subscriber's queue and is
                // delivered just after the snapshot: the client may see an edge it
                // already knows about (harmless — every event carries absolute state,
                // so applying it twice changes nothing), but it can never miss one.
                // The reverse order would open a real gap.
                let (sub_id, events) = register_subscriber(topics);
                let response = dispatch(&tx, IpcCommand::Subscribe { topics });
                // Only stream behind a snapshot the client actually got. If the
                // main thread refused (shutting down, timed out), streaming would
                // park this thread on a subscription no tick will ever feed.
                let live = matches!(response, IpcResponse::Ok { .. });
                let sent =
                    writeln!(writer, "{}", response.to_json()).is_ok() && writer.flush().is_ok();
                if live && sent {
                    // From here the connection is one-way: we never read from it
                    // again. A client that also needs to issue commands opens a
                    // second connection.
                    stream_events(&stream, events);
                }
                unregister_subscriber(sub_id);
                return;
            }
            Ok(IpcCommand::Ask(question)) => {
                serve_ask(&stream, &tx, *question);
                return;
            }
            Ok(IpcCommand::Ui(mut req)) => {
                // Permissions go by pane: through the process that connected.
                req.peer_pid = peer_pid(&stream);
                if let crate::ui_board::UiOp::Wait { timeout_ms, .. } = req.op {
                    serve_ui_wait(&stream, &tx, *req, timeout_ms);
                    return;
                }
                dispatch(&tx, IpcCommand::Ui(req))
            }
            Ok(IpcCommand::LinkReload) => match crate::link::reload_app() {
                Ok(data) => IpcResponse::Ok { data: Some(data) },
                Err(message) => IpcResponse::Error { message },
            },
            Ok(cmd) => dispatch(&tx, cmd),
            Err(msg) => IpcResponse::Error { message: msg },
        };

        let json = response.to_json().to_string();
        if writeln!(writer, "{}", json).is_err() {
            break;
        }
        let _ = writer.flush();
    }
}

/// The pid of the process at the other end of a Unix socket (`LOCAL_PEERPID`),
/// 0 when the system does not say.
pub fn peer_pid(stream: &UnixStream) -> i32 {
    use std::os::fd::AsRawFd;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            &mut pid as *mut libc::pid_t as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 { pid } else { 0 }
}

/// Serve one `ui-wait`: hand the request to the main thread, wait for the
/// view's next event (or the timeout), write it, then wait for the client's
/// `ack`; without it the event goes back to the head of the view's queue.
fn serve_ui_wait(stream: &UnixStream, tx: &mpsc::Sender<IpcRequest>, req: crate::ui_board::UiRequest, timeout_ms: u64) {
    use crate::ui_board::{UiOp, UiRequest};
    let mut writer = stream;
    let view_id = match &req.op {
        UiOp::Wait { view_id, .. } => view_id.clone(),
        _ => return,
    };
    let internal = |op: UiOp| UiRequest { peer_pid: req.peer_pid, from: req.from.clone(), op };
    let (resp_tx, resp_rx) = mpsc::channel::<IpcResponse>();
    if tx.send((IpcCommand::Ui(Box::new(req.clone())), resp_tx)).is_err() {
        let _ = writeln!(writer, "{}", IpcResponse::Error { message: "app shutting down".into() }.to_json());
        return;
    }
    let timeout = std::time::Duration::from_millis(timeout_ms.max(1));
    let response = match resp_rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => {
            // Withdraw the waiter, then take what may have been handed meanwhile.
            let _ = dispatch(tx, IpcCommand::Ui(Box::new(internal(UiOp::Unwait { view_id: view_id.clone() }))));
            match resp_rx.try_recv() {
                Ok(r) => r,
                Err(_) => IpcResponse::Ok { data: None },
            }
        }
    };
    let handed = matches!(&response, IpcResponse::Ok { data: Some(_) });
    let sent = writeln!(writer, "{}", response.to_json()).is_ok() && writer.flush().is_ok();
    if !handed {
        return;
    }
    let _ = stream.set_read_timeout(Some(ASK_ACK_TIMEOUT));
    let mut ack = String::new();
    let acked = sent && BufReader::new(stream).read_line(&mut ack).is_ok() && ack.trim() == "ack";
    let _ = dispatch(tx, IpcCommand::Ui(Box::new(internal(UiOp::Ack { view_id, ok: acked }))));
}

/// How long a client gets to acknowledge an answer before Kova delivers it late.
const ASK_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Serve one `ask`: hand the question to the main thread, wait for the user's
/// answer for as long as it takes, write it, then wait for the client's `ack`.
///
/// Without the `ack` the answer is not considered handed over: a write lands in
/// the socket buffer of a client whose timeout fired an instant before, and
/// nobody would ever read it. In that case this thread delivers it late itself
/// (`crate::ask::deliver_late`, which may block for hours).
fn serve_ask(stream: &UnixStream, tx: &mpsc::Sender<IpcRequest>, question: crate::ask::Question) {
    let mut writer = stream;
    let (resp_tx, resp_rx) = mpsc::channel::<IpcResponse>();
    if tx
        .send((IpcCommand::Ask(Box::new(question.clone())), resp_tx))
        .is_err()
    {
        let resp = IpcResponse::Error {
            message: "app shutting down".to_string(),
        };
        let _ = writeln!(writer, "{}", resp.to_json());
        return;
    }
    // No timeout: the user answers when they answer. The main thread keeps the
    // sender until then; dropping it (Kova quitting) ends the wait.
    let Ok(response) = resp_rx.recv() else { return };
    let IpcResponse::Ok { data: Some(data) } = &response else {
        let _ = writeln!(writer, "{}", response.to_json());
        return;
    };
    let Ok(answer) = serde_json::from_value::<crate::ask::Answer>(data.clone()) else {
        log::error!("IPC ask: the main thread answered with something that is not an answer");
        return;
    };
    let store = crate::ask::AskStore::new(crate::ask::AskStore::default_root());
    let sent = writeln!(writer, "{}", response.to_json()).is_ok() && writer.flush().is_ok();
    let _ = stream.set_read_timeout(Some(ASK_ACK_TIMEOUT));
    let mut ack = String::new();
    let acked = sent && BufReader::new(stream).read_line(&mut ack).is_ok() && ack.trim() == "ack";
    if acked {
        log::info!(
            "ask {}: answer returned to the waiting asker: {}",
            question.id,
            answer.line()
        );
        store.remove_delivery(&question.id);
    } else {
        log::info!(
            "ask {}: the asker no longer waits, delivering late",
            question.id
        );
        let own = socket_path().to_string_lossy().into_owned();
        crate::ask::deliver_late(&store, &question, &answer, &own);
    }
}

/// Hand one command to the main thread and block on its answer.
///
/// The main thread drains these in its render tick, so the wait is normally
/// microseconds; `command_recv_timeout` gives `wait-for-completion` the longer
/// deadline it legitimately needs.
fn dispatch(tx: &mpsc::Sender<IpcRequest>, cmd: IpcCommand) -> IpcResponse {
    let timeout = command_recv_timeout(&cmd);
    let (resp_tx, resp_rx) = mpsc::channel::<IpcResponse>();
    if tx.send((cmd, resp_tx)).is_err() {
        return IpcResponse::Error {
            message: "app shutting down".to_string(),
        };
    }
    match resp_rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => IpcResponse::Error {
            message: "timeout waiting for response".to_string(),
        },
    }
}

/// The set of accepted top-level fields for a command (besides `cmd`, which is
/// always legitimate). Returns `None` for an unknown command, so the dispatcher's
/// `unknown command` arm handles it instead of an `unknown field` error.
///
/// Must stay in sync with the per-command parsing in `parse_command` (and with
/// `parse_pane_content_args` for the two pane-content commands).
fn allowed_fields(cmd: &str) -> Option<&'static [&'static str]> {
    Some(match cmd {
        "split" => &["direction", "command", "cwd", "tab_id", "pane_id", "run"],
        "list-panes" => &[],
        "close-pane" => &["pane_id"],
        "send-keys" => &["pane_id", "text"],
        "focus-pane" => &["pane_id"],
        "wake-pane" => &["pane_id"],
        "pause-pane" => &["pane_id"],
        "ui-show" => &["session_id", "pane_id", "placement", "size", "view", "from"],
        "ui-update" => &["view_id", "session_id", "view", "from"],
        "ui-update-card" => &["view_id", "session_id", "card_id", "card", "from"],
        "ui-close" => &["view_id", "session_id", "from"],
        "ui-wait" => &["view_id", "session_id", "timeout_ms", "from"],
        "new-tab" => &["cwd", "command"],
        "set-tab-title" => &["pane_id", "title"],
        "set-tab-color" => &["pane_id", "color"],
        "get-pane-content" | "count-pane-content" => {
            &["panes", "pane_id", "mode", "trim_trailing_blank_lines"]
        }
        "wait-for-completion" => &["pane_id", "timeout_ms"],
        "list-tabs" => &[],
        "close-tab" => &["tab_id"],
        "merge-tab" => &["source_tab_id", "target_tab_id"],
        "move-pane" => &["pane_id", "pane_ids", "tab_id", "new_tab", "title"],
        "swap-pane" => &["pane_id_a", "pane_id_b"],
        "resize-pane" => &["pane_id", "axis", "direction", "amount_pct"],
        "rename-pane" => &["pane_id", "title"],
        "set-pane-status" => &["pane_id", "status"],
        "mark-completed" => &["pane_id"],
        "bell" => &["pane_id"],
        "mark-started" => &["pane_id"],
        "dispatch-action" => &["action", "pane_id"],
        "merge-window" => &["source_window", "target_window"],
        "notify" => &["pane_id", "title", "message", "sound"],
        "set-anchor" => &["pane_id", "cwd", "session_id", "agent", "label"],
        "clear-anchors" => &[],
        "reload-config" => &[],
        "link-reload" => &[],
        "auto-pause" => &["enabled", "hours"],
        "frame-stats" => &["reset"],
        "subscribe" => &["events"],
        "ask" => &["question"],
        "list-asks" => &[],
        "ask-dnd" => &["minutes"],
        "answer-ask" => &["id", "action", "text"],
        "list-ui-views" => &[],
        "answer-ui" => &["view_id", "card_id", "action", "text", "card_version"],
        "withdraw-asks" => &["session_id"],
        "update-ask" => &["id", "session_id", "card", "message"],
        "withdraw-ask" => &["id", "session_id"],
        "list-subjects" => &[],
        "set-home-tab" => &["tab_id"],
        "set-home-topics" => &["topics"],
        "get-home" => &[],
        "find-panes" => &["query", "limit"],
        "set-pane-subject" => &["pane_id", "subject"],
        "rename-subject" => &["tab_id", "name", "new_name"],
        "delete-subject" => &["tab_id", "name"],
        "set-subject-color" => &["tab_id", "name", "color"],
        _ => return None,
    })
}

/// Parse a JSON line into an IpcCommand.
/// A required id field. Absent is "missing"; present but not a u32 (a string,
/// a negative, a float, or a number past u32::MAX that `as` would wrap onto
/// another pane) says so instead of pretending the field was not sent.
fn required_u32(v: &serde_json::Value, key: &str) -> Result<u32, String> {
    optional_u32(v, key)?.ok_or_else(|| format!("missing \"{key}\" field"))
}

/// An optional id field: absent or null is `None`, anything but a u32 is an error.
fn optional_u32(v: &serde_json::Value, key: &str) -> Result<Option<u32>, String> {
    match v.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(n) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "\"{key}\" must be a non-negative integer up to {}",
                    u32::MAX
                )
            }),
    }
}

/// Longest subject name accepted, in chars: a box header in Cmd+P is one line.
const MAX_SUBJECT_NAME_CHARS: usize = 200;

/// A subject name: a string, trimmed as the Cmd+P prompt trims it, not empty,
/// no control character (a newline would break the one-line header).
fn subject_name(v: &serde_json::Value, key: &str) -> Result<String, String> {
    let raw = match v.get(key) {
        None => return Err(format!("missing \"{key}\" field")),
        Some(serde_json::Value::String(s)) => s,
        Some(_) => return Err(format!("\"{key}\" must be a string")),
    };
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("\"{key}\" must not be empty"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("\"{key}\" must not contain control characters"));
    }
    if name.chars().count() > MAX_SUBJECT_NAME_CHARS {
        return Err(format!(
            "\"{key}\" is longer than {MAX_SUBJECT_NAME_CHARS} characters"
        ));
    }
    Ok(name.to_string())
}

/// The `ui-*` commands (`docs/pane-ui-spec.md` § 5). The view and card
/// documents are validated on the main thread, where the owner is known.
fn parse_ui(cmd: &str, v: &serde_json::Value) -> Result<IpcCommand, String> {
    use crate::ui_board::{UiOp, UiRequest};
    let string = |key: &str| -> Result<String, String> {
        v.get(key)
            .ok_or_else(|| format!("missing \"{}\" field", key))?
            .as_str()
            .map(String::from)
            .ok_or_else(|| format!("\"{}\" must be a string", key))
    };
    let view_id = || -> Result<String, String> {
        let id = string("view_id")?;
        if !crate::ask::is_safe_question_id(&id) {
            return Err("\"view_id\" must be a UUID".to_string());
        }
        Ok(id)
    };
    let mut from: crate::ask::Asker = match v.get("from") {
        None | Some(serde_json::Value::Null) => crate::ask::Asker::default(),
        Some(f) => serde_json::from_value(f.clone()).map_err(|e| format!("invalid \"from\": {}", e))?,
    };
    if let Some(session) = v.get("session_id").and_then(|s| s.as_str()) {
        from.session_id = Some(session.to_string());
    }
    if from.session_id.as_deref().is_some_and(|s| !crate::ask::is_safe_session_id(s)) {
        return Err("\"session_id\" must be a plain session id".to_string());
    }
    let op = match cmd {
        "ui-show" => {
            let pane_id = required_u32(v, "pane_id")?;
            let placement = match v.get("placement").and_then(|p| p.as_str()) {
                None => crate::pane_ui::Placement::DockBottom,
                Some(p) => crate::pane_ui::Placement::parse(p).ok_or_else(|| format!("unknown placement {}", p))?,
            };
            let size = match v.get("size") {
                None | Some(serde_json::Value::Null) => None,
                Some(s) => {
                    let size = s.as_f64().ok_or("\"size\" must be a number")? as f32;
                    if !(0.2..=0.7).contains(&size) {
                        return Err("size out of range".to_string());
                    }
                    Some(size)
                }
            };
            let view = v.get("view").cloned().ok_or("missing \"view\" field")?;
            UiOp::Show { pane_id, placement, size, view }
        }
        "ui-update" => UiOp::Update { view_id: view_id()?, view: v.get("view").cloned().ok_or("missing \"view\" field")? },
        "ui-update-card" => UiOp::UpdateCard {
            view_id: view_id()?,
            card_id: string("card_id")?,
            card: v.get("card").filter(|c| !c.is_null()).cloned(),
        },
        "ui-close" => UiOp::Close { view_id: view_id()? },
        _ => {
            let timeout_ms = v.get("timeout_ms").and_then(|t| t.as_u64()).unwrap_or(600_000);
            UiOp::Wait { view_id: view_id()?, timeout_ms }
        }
    };
    Ok(IpcCommand::Ui(Box::new(UiRequest { peer_pid: 0, from, op })))
}

/// The hint is the point: a key the command does not take is refused either way, and a message
/// that names the accepted fields spares the caller a trip to the docs.
fn unknown_field_error(key: &str, cmd: &str, allowed: &[&str]) -> String {
    if allowed.is_empty() {
        format!("unknown field \"{key}\" for command \"{cmd}\" (accepts no field besides \"cmd\")")
    } else {
        format!(
            "unknown field \"{key}\" for command \"{cmd}\" (accepts: {})",
            allowed.join(", ")
        )
    }
}

pub(crate) fn parse_command(line: &str) -> Result<IpcCommand, String> {
    let v: serde_json::Value =
        serde_json::from_str(line).map_err(|e| format!("invalid JSON: {}", e))?;

    let cmd = v
        .get("cmd")
        .and_then(|c| c.as_str())
        .ok_or_else(|| "missing \"cmd\" field".to_string())?;

    // Reject unknown fields BEFORE the per-command parsing below. Without this,
    // a stray key (e.g. `pane_id` on a command that expects `panes`) is silently
    // ignored and the command does something other than asked — a muted failure.
    // Unknown commands are left to the match's `unknown command` arm.
    if let Some(allowed) = allowed_fields(cmd) {
        if let Some(obj) = v.as_object() {
            for key in obj.keys() {
                if key != "cmd" && !allowed.contains(&key.as_str()) {
                    return Err(unknown_field_error(key, cmd, allowed));
                }
            }
        }
    }

    match cmd {
        "split" => {
            let direction = v
                .get("direction")
                .and_then(|d| d.as_str())
                .unwrap_or("horizontal")
                .to_string();
            if direction != "horizontal" && direction != "vertical" {
                return Err(format!("invalid direction: {}", direction));
            }
            let cmd_str = v.get("command").and_then(|c| c.as_str()).map(String::from);
            let cwd = v.get("cwd").and_then(|c| c.as_str()).map(String::from);
            if let Some(ref p) = cwd {
                let path = std::path::Path::new(p);
                if !path.is_absolute() {
                    return Err(format!("cwd must be absolute: {}", p));
                }
                if !path.is_dir() {
                    return Err(format!("cwd does not exist or is not a directory: {}", p));
                }
            }
            let tab_id = match v.get("tab_id") {
                None => None,
                Some(_) => Some(required_u32(&v, "tab_id")?),
            };
            let pane_id = match v.get("pane_id") {
                None => None,
                Some(_) => Some(required_u32(&v, "pane_id")?),
            };
            if tab_id.is_some() && pane_id.is_some() {
                return Err("give \"tab_id\" or \"pane_id\", not both".to_string());
            }
            if (tab_id.is_some() || pane_id.is_some()) && direction == "vertical" {
                return Err("with \"tab_id\" or \"pane_id\" the pane is a new column: \"direction\" can only be horizontal".to_string());
            }
            let run = match v.get("run") {
                None => false,
                Some(r) => r.as_bool().ok_or_else(|| "\"run\" must be a boolean".to_string())?,
            };
            if run && cmd_str.is_none() {
                return Err("\"run\" needs a \"command\"".to_string());
            }
            Ok(IpcCommand::Split {
                direction,
                cmd: cmd_str,
                cwd,
                tab_id,
                pane_id,
                run,
            })
        }
        "list-panes" => Ok(IpcCommand::ListPanes),
        "close-pane" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::ClosePaneById(pane_id))
        }
        "send-keys" => {
            let pane_id = required_u32(&v, "pane_id")?;
            let text = v
                .get("text")
                .and_then(|t| t.as_str())
                .ok_or_else(|| "missing \"text\" field".to_string())?
                .to_string();
            Ok(IpcCommand::SendKeys { pane_id, text })
        }
        "focus-pane" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::FocusPane(pane_id))
        }
        "wake-pane" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::WakePane(pane_id))
        }
        "pause-pane" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::PausePane(pane_id))
        }
        "ui-show" | "ui-update" | "ui-update-card" | "ui-close" | "ui-wait" => parse_ui(cmd, &v),
        "new-tab" => {
            let cwd = v.get("cwd").and_then(|c| c.as_str()).map(String::from);
            let cmd_str = v.get("command").and_then(|c| c.as_str()).map(String::from);
            Ok(IpcCommand::NewTab { cwd, cmd: cmd_str })
        }
        "set-tab-title" => {
            let pane_id = required_u32(&v, "pane_id")?;
            let title = match v.get("title") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) => Some(s.clone()),
                Some(_) => return Err("\"title\" must be a string or null".to_string()),
            };
            Ok(IpcCommand::SetTabTitle { pane_id, title })
        }
        "set-tab-color" => {
            let pane_id = required_u32(&v, "pane_id")?;
            let color = match v.get("color") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::Number(n)) => {
                    let index = n
                        .as_u64()
                        .ok_or_else(|| "\"color\" must be a palette index".to_string())?;
                    if index as usize >= TAB_COLOR_COUNT {
                        return Err(format!(
                            "\"color\" must be 0..{} or null",
                            TAB_COLOR_COUNT - 1
                        ));
                    }
                    Some(index as usize)
                }
                Some(_) => return Err("\"color\" must be a number or null".to_string()),
            };
            Ok(IpcCommand::SetTabColor { pane_id, color })
        }
        "get-pane-content" => {
            let (panes, mode, trim) = parse_pane_content_args(&v)?;
            Ok(IpcCommand::GetPaneContent {
                panes,
                mode,
                trim_trailing_blank_lines: trim,
            })
        }
        "count-pane-content" => {
            let (panes, mode, trim) = parse_pane_content_args(&v)?;
            Ok(IpcCommand::CountPaneContent {
                panes,
                mode,
                trim_trailing_blank_lines: trim,
            })
        }
        "wait-for-completion" => {
            let pane_id = required_u32(&v, "pane_id")?;
            // Default 30s, capped at 5 min — keeps the connection thread from
            // sitting on a half-dead client indefinitely.
            let timeout_ms = match v.get("timeout_ms") {
                None | Some(serde_json::Value::Null) => 30_000,
                Some(t) => t
                    .as_u64()
                    .ok_or_else(|| "\"timeout_ms\" must be a non-negative integer".to_string())?,
            };
            const MAX_TIMEOUT_MS: u64 = 300_000;
            if timeout_ms > MAX_TIMEOUT_MS {
                return Err(format!(
                    "\"timeout_ms\" too large ({}ms) — max is {}ms",
                    timeout_ms, MAX_TIMEOUT_MS
                ));
            }
            Ok(IpcCommand::WaitForCompletion {
                pane_id,
                timeout_ms,
            })
        }
        "list-tabs" => Ok(IpcCommand::ListTabs),
        "close-tab" => {
            let tab_id = required_u32(&v, "tab_id")?;
            Ok(IpcCommand::CloseTab(tab_id))
        }
        "merge-tab" => {
            let source_tab_id = required_u32(&v, "source_tab_id")?;
            let target_tab_id = required_u32(&v, "target_tab_id")?;
            if source_tab_id == target_tab_id {
                return Err("source_tab_id and target_tab_id must differ".to_string());
            }
            Ok(IpcCommand::MergeTab {
                source_tab_id,
                target_tab_id,
            })
        }
        "move-pane" => {
            let mut pane_ids: Vec<u32> = Vec::new();
            if let Some(id) = v.get("pane_id") {
                pane_ids.push(id.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or("\"pane_id\" must be a pane id")?);
            }
            if let Some(list) = v.get("pane_ids") {
                let list = list.as_array().ok_or("\"pane_ids\" must be an array of pane ids")?;
                for id in list {
                    pane_ids.push(id.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or("\"pane_ids\" must be an array of pane ids")?);
                }
            }
            if pane_ids.is_empty() {
                return Err("missing \"pane_id\" or \"pane_ids\"".to_string());
            }
            let new_tab = v.get("new_tab").and_then(|b| b.as_bool()).unwrap_or(false);
            let title = v.get("title").and_then(|t| t.as_str()).map(str::trim).filter(|t| !t.is_empty()).map(String::from);
            let target = match (v.get("tab_id"), new_tab) {
                (Some(_), true) => return Err("give \"tab_id\" or \"new_tab\", not both".to_string()),
                (Some(_), false) => {
                    if title.is_some() {
                        return Err("\"title\" names a new tab: use it with \"new_tab\": true (set-tab-title renames an existing one)".to_string());
                    }
                    crate::window::MoveTarget::Tab(required_u32(&v, "tab_id")?)
                }
                (None, true) => crate::window::MoveTarget::NewTab { title },
                (None, false) => return Err("missing \"tab_id\" (or \"new_tab\": true)".to_string()),
            };
            Ok(IpcCommand::MovePanes { pane_ids, target })
        }
        "swap-pane" => {
            let pane_id_a = required_u32(&v, "pane_id_a")?;
            let pane_id_b = required_u32(&v, "pane_id_b")?;
            if pane_id_a == pane_id_b {
                return Err("pane_id_a and pane_id_b must differ".to_string());
            }
            Ok(IpcCommand::SwapPane {
                pane_id_a,
                pane_id_b,
            })
        }
        "resize-pane" => {
            let pane_id = required_u32(&v, "pane_id")?;
            let axis = v
                .get("axis")
                .and_then(|a| a.as_str())
                .unwrap_or("horizontal")
                .to_string();
            if axis != "horizontal" && axis != "vertical" {
                return Err(format!(
                    "\"axis\" must be \"horizontal\" or \"vertical\" (got \"{}\")",
                    axis
                ));
            }
            let direction = v
                .get("direction")
                .and_then(|d| d.as_str())
                .ok_or_else(|| "missing \"direction\" field".to_string())?
                .to_string();
            if direction != "grow" && direction != "shrink" {
                return Err(format!(
                    "\"direction\" must be \"grow\" or \"shrink\" (got \"{}\")",
                    direction
                ));
            }
            let amount_pct = match v.get("amount_pct") {
                None | Some(serde_json::Value::Null) => 5.0_f32,
                Some(a) => {
                    let f = a
                        .as_f64()
                        .ok_or_else(|| "\"amount_pct\" must be a number".to_string())?
                        as f32;
                    if !(0.1..=50.0).contains(&f) {
                        return Err(format!("\"amount_pct\" must be in [0.1, 50.0] (got {})", f));
                    }
                    f
                }
            };
            Ok(IpcCommand::ResizePane {
                pane_id,
                axis,
                direction,
                amount_pct,
            })
        }
        "rename-pane" => {
            let pane_id = required_u32(&v, "pane_id")?;
            let title = match v.get("title") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) => Some(s.clone()),
                Some(_) => return Err("\"title\" must be a string or null".to_string()),
            };
            Ok(IpcCommand::RenamePane { pane_id, title })
        }
        "set-pane-status" => {
            let pane_id = required_u32(&v, "pane_id")?;
            let waiting = match v.get("status").and_then(|s| s.as_str()) {
                Some("waiting") => true,
                Some("none") => false,
                _ => return Err("\"status\" must be \"waiting\" or \"none\"".to_string()),
            };
            Ok(IpcCommand::SetPaneStatus { pane_id, waiting })
        }
        "mark-completed" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::MarkCompleted { pane_id })
        }
        "bell" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::Bell { pane_id })
        }
        "mark-started" => {
            let pane_id = required_u32(&v, "pane_id")?;
            Ok(IpcCommand::MarkStarted { pane_id })
        }
        "dispatch-action" => {
            let action = v
                .get("action")
                .and_then(|a| a.as_str())
                .ok_or_else(|| "missing \"action\" field".to_string())?
                .to_string();
            let pane_id = optional_u32(&v, "pane_id")?;
            Ok(IpcCommand::DispatchAction { action, pane_id })
        }
        "merge-window" => {
            let source_window = v
                .get("source_window")
                .and_then(|p| p.as_u64())
                .ok_or_else(|| "missing \"source_window\" field".to_string())?
                as usize;
            let target_window = v
                .get("target_window")
                .and_then(|p| p.as_u64())
                .ok_or_else(|| "missing \"target_window\" field".to_string())?
                as usize;
            if source_window == target_window {
                return Err("source_window and target_window must differ".to_string());
            }
            Ok(IpcCommand::MergeWindow {
                source_window,
                target_window,
            })
        }
        "notify" => {
            let message = v
                .get("message")
                .and_then(|m| m.as_str())
                .ok_or_else(|| "missing \"message\" field".to_string())?
                .to_string();
            let title = v
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("Kova")
                .to_string();
            // Optional: a notification with no pane just brings Kova to the front.
            let pane_id = optional_u32(&v, "pane_id")?;
            let sound = match v.get("sound") {
                None | Some(serde_json::Value::Null) => false,
                Some(serde_json::Value::Bool(b)) => *b,
                Some(_) => return Err("\"sound\" must be a boolean".to_string()),
            };
            Ok(IpcCommand::Notify {
                pane_id,
                title,
                message,
                sound,
            })
        }
        "set-anchor" => {
            let text = |key: &str| -> Result<Option<String>, String> {
                match v.get(key) {
                    None | Some(serde_json::Value::Null) => Ok(None),
                    Some(serde_json::Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
                    Some(_) => Err(format!("\"{key}\" must be a non-empty string")),
                }
            };
            let pane_id = optional_u32(&v, "pane_id")?;
            let cwd = text("cwd")?;
            let agent = text("agent")?;
            if let Some(a) = agent.as_deref() {
                if a != "claude" && a != "codex" && a != "pi" && a != "omp" {
                    return Err("\"agent\" must be \"claude\", \"codex\", \"pi\" or \"omp\"".to_string());
                }
            }
            if pane_id.is_none() && cwd.is_none() {
                return Err("set-anchor needs \"pane_id\" or \"cwd\"".to_string());
            }
            Ok(IpcCommand::SetAnchor {
                pane_id,
                cwd,
                session_id: text("session_id")?,
                agent,
                label: text("label")?,
            })
        }
        "clear-anchors" => Ok(IpcCommand::ClearAnchors),
        "reload-config" => Ok(IpcCommand::ReloadConfig),
        "link-reload" => Ok(IpcCommand::LinkReload),
        "frame-stats" => match v.get("reset") {
            None | Some(serde_json::Value::Null) => Ok(IpcCommand::FrameStats { reset: false }),
            Some(serde_json::Value::Bool(b)) => Ok(IpcCommand::FrameStats { reset: *b }),
            Some(_) => Err("'reset' must be a boolean".to_string()),
        },
        "auto-pause" => {
            let enabled = match v.get("enabled") {
                None | Some(serde_json::Value::Null) => None,
                Some(b) => Some(b.as_bool().ok_or("\"enabled\" must be true or false")?),
            };
            let hours = match v.get("hours") {
                None | Some(serde_json::Value::Null) => None,
                Some(h) => Some(
                    h.as_f64()
                        .filter(|h| crate::auto_pause::valid_hours(*h))
                        .ok_or("\"hours\" must be a number greater than 0")?,
                ),
            };
            Ok(IpcCommand::AutoPause { enabled, hours })
        }
        "subscribe" => {
            // Omitted / null = every topic. An explicit list is validated name by
            // name: a typo must fail loudly, exactly like an unknown field, rather
            // than leave the client waiting forever for events it will never get.
            let topics = match v.get("events") {
                None | Some(serde_json::Value::Null) => topic::ALL,
                Some(serde_json::Value::Array(items)) => {
                    if items.is_empty() {
                        return Err(
                            "\"events\" must not be empty (omit it to get every topic)".to_string()
                        );
                    }
                    let mut mask = 0u32;
                    for item in items {
                        let name = item
                            .as_str()
                            .ok_or_else(|| "\"events\" must be an array of strings".to_string())?;
                        match topic::from_name(name) {
                            Some(bit) => mask |= bit,
                            None => {
                                return Err(format!(
                                    "unknown event \"{}\" — known events: {}",
                                    name,
                                    topic::ALL_NAMES.join(", ")
                                ));
                            }
                        }
                    }
                    mask
                }
                Some(_) => return Err("\"events\" must be an array of strings".to_string()),
            };
            Ok(IpcCommand::Subscribe { topics })
        }
        "ask" => {
            let raw = v
                .get("question")
                .ok_or_else(|| "missing \"question\" field".to_string())?;
            // The card is validated on its own (decision_card::validate), with
            // the spec's error messages rather than serde's.
            let mut raw = raw.clone();
            let card = raw
                .as_object_mut()
                .and_then(|o| o.remove("card"))
                .filter(|c| !c.is_null());
            let message_given = raw
                .get("message")
                .and_then(|m| m.as_str())
                .filter(|m| !m.trim().is_empty())
                .map(String::from);
            if card.is_some() && raw.get("message").is_none() {
                raw["message"] = serde_json::json!("");
            }
            let mut question: crate::ask::Question = serde_json::from_value(raw)
                .map_err(|e| format!("invalid \"question\": {}", e))?;
            // The id names files on disk; the session id may end up on a command line.
            if !crate::ask::is_safe_question_id(&question.id) {
                return Err("\"question.id\" must be a UUID".to_string());
            }
            if card.is_none() && question.message.trim().is_empty() {
                return Err("\"question.message\" must not be empty".to_string());
            }
            if question
                .from
                .session_id
                .as_deref()
                .is_some_and(|s| !crate::ask::is_safe_session_id(s))
            {
                return Err("\"question.from.session_id\" must be a plain session id".to_string());
            }
            if let Some(card) = card {
                let facts = crate::decision_card::AskerFacts {
                    session_id: question.from.session_id.as_deref(),
                    claude: question.from.agent == crate::agent_session::Agent::Claude,
                };
                let card = crate::decision_card::validate(&card, message_given.as_deref(), &facts)?;
                question.set_card(card, message_given);
            }
            Ok(IpcCommand::Ask(Box::new(question)))
        }
        "list-asks" => Ok(IpcCommand::ListAsks),
        "ask-dnd" => match v.get("minutes") {
            None | Some(serde_json::Value::Null) => Ok(IpcCommand::AskDnd { minutes: None }),
            Some(m) => match m.as_u64() {
                Some(m) if m <= 24 * 60 => Ok(IpcCommand::AskDnd { minutes: Some(m) }),
                _ => Err("\"minutes\" must be a number of minutes from 0 (end the pause) to 1440".to_string()),
            },
        },
        "list-ui-views" => Ok(IpcCommand::ListUiViews),
        "answer-ui" => {
            let field = |key: &str| -> Result<Option<String>, String> {
                match v.get(key) {
                    None | Some(serde_json::Value::Null) => Ok(None),
                    Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
                    Some(_) => Err(format!("\"{key}\" must be a string")),
                }
            };
            let view_id = field("view_id")?.ok_or_else(|| "missing \"view_id\" field".to_string())?;
            if !crate::ask::is_safe_question_id(&view_id) {
                return Err("\"view_id\" must be a UUID".to_string());
            }
            let card_id = field("card_id")?.ok_or_else(|| "missing \"card_id\" field".to_string())?;
            let action = field("action")?.ok_or_else(|| "missing \"action\" field".to_string())?;
            let text = field("text")?.unwrap_or_default();
            let card_version = match v.get("card_version") {
                None | Some(serde_json::Value::Null) => None,
                Some(n) => Some(n.as_u64().filter(|n| *n <= u32::MAX as u64).ok_or("\"card_version\" must be a positive integer")? as u32),
            };
            Ok(IpcCommand::AnswerUi { view_id, card_id, action, text, card_version })
        }
        "answer-ask" => {
            let text_field = |key: &str| -> Result<Option<String>, String> {
                match v.get(key) {
                    None | Some(serde_json::Value::Null) => Ok(None),
                    Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
                    Some(_) => Err(format!("\"{key}\" must be a string")),
                }
            };
            let id = text_field("id")?.ok_or_else(|| "missing \"id\" field".to_string())?;
            if !crate::ask::is_safe_question_id(&id) {
                return Err("\"id\" must be a UUID".to_string());
            }
            let action =
                text_field("action")?.ok_or_else(|| "missing \"action\" field".to_string())?;
            let text = text_field("text")?.unwrap_or_default();
            Ok(IpcCommand::AnswerAsk { id, action, text })
        }
        "withdraw-asks" => {
            let session_id = v
                .get("session_id")
                .ok_or_else(|| "missing \"session_id\" field".to_string())?
                .as_str()
                .ok_or_else(|| "\"session_id\" must be a string".to_string())?
                .to_string();
            if !crate::ask::is_safe_session_id(&session_id) {
                return Err("\"session_id\" must be a plain session id".to_string());
            }
            Ok(IpcCommand::WithdrawAsks { session_id })
        }
        "update-ask" | "withdraw-ask" => {
            let id = v
                .get("id")
                .and_then(|i| i.as_str())
                .ok_or_else(|| "missing \"id\" field".to_string())?
                .to_string();
            if !crate::ask::is_safe_question_id(&id) {
                return Err("\"id\" must be a UUID".to_string());
            }
            let card = v.get("card").filter(|c| !c.is_null()).cloned();
            if cmd == "update-ask" && card.is_none() {
                return Err("missing card".to_string());
            }
            let what = if cmd == "update-ask" { "updating" } else { "withdrawing" };
            let session_id = v
                .get("session_id")
                .and_then(|s| s.as_str())
                .filter(|s| crate::ask::is_safe_session_id(s))
                .map(String::from)
                .ok_or_else(|| format!("{} requires an asker session id", what))?;
            if cmd == "withdraw-ask" {
                return Ok(IpcCommand::WithdrawAsk { id, session_id });
            }
            let message = match v.get("message") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(m)) => Some(m.clone()).filter(|m| !m.trim().is_empty()),
                Some(_) => return Err("\"message\" must be a string".to_string()),
            };
            Ok(IpcCommand::UpdateAsk { id, session_id, card: card.unwrap_or_default(), message })
        }
        "list-subjects" => Ok(IpcCommand::ListSubjects),
        "set-home-tab" => {
            // Required, so a forgotten field never reads as "unmark it".
            if v.get("tab_id").is_none() {
                return Err("missing \"tab_id\" field (null unmarks the home tab)".to_string());
            }
            Ok(IpcCommand::SetHomeTab { tab_id: optional_u32(&v, "tab_id")? })
        }
        "set-home-topics" => Ok(IpcCommand::SetHomeTopics(crate::home::parse_topics(v.get("topics"))?)),
        "get-home" => Ok(IpcCommand::GetHome),
        "find-panes" => {
            let query = v.get("query").and_then(|q| q.as_str()).unwrap_or_default().trim().to_string();
            if crate::claude_history::split_terms(&query).is_empty() {
                return Err("\"query\" must be a non-empty string".to_string());
            }
            let limit = optional_u32(&v, "limit")?.map_or(crate::pane_search::DEFAULT_LIMIT, |n| n as usize);
            if !(1..=crate::pane_search::MAX_LIMIT).contains(&limit) {
                return Err(format!("\"limit\" must be between 1 and {}", crate::pane_search::MAX_LIMIT));
            }
            Ok(IpcCommand::FindPanes { query, limit })
        }
        "set-pane-subject" => {
            let pane_id = required_u32(&v, "pane_id")?;
            // Required, so a forgotten field never reads as "take it out".
            let subject = match v.get("subject") {
                None => {
                    return Err(
                        "missing \"subject\" field (null takes the pane out of its subject)"
                            .to_string(),
                    );
                }
                Some(serde_json::Value::Null) => None,
                Some(_) => Some(subject_name(&v, "subject")?),
            };
            Ok(IpcCommand::SetPaneSubject { pane_id, subject })
        }
        "rename-subject" => {
            let tab_id = required_u32(&v, "tab_id")?;
            let name = subject_name(&v, "name")?;
            let new_name = subject_name(&v, "new_name")?;
            Ok(IpcCommand::RenameSubject {
                tab_id,
                name,
                new_name,
            })
        }
        "delete-subject" => {
            let tab_id = required_u32(&v, "tab_id")?;
            let name = subject_name(&v, "name")?;
            Ok(IpcCommand::DeleteSubject { tab_id, name })
        }
        "set-subject-color" => {
            let tab_id = required_u32(&v, "tab_id")?;
            let name = subject_name(&v, "name")?;
            // Required and never null: a subject always has a color.
            let color = v
                .get("color")
                .ok_or_else(|| "missing \"color\" field".to_string())?
                .as_u64()
                .filter(|&c| (c as usize) < TAB_COLOR_COUNT)
                .ok_or_else(|| format!("\"color\" must be 0..{}", TAB_COLOR_COUNT - 1))?
                as usize;
            Ok(IpcCommand::SetSubjectColor {
                tab_id,
                name,
                color,
            })
        }
        other => Err(format!("unknown command: {}", other)),
    }
}

/// Shared parser for `get-pane-content` and `count-pane-content` arguments.
///
/// Returns `(panes, mode, trim_trailing_blank_lines)`. Defaults:
/// - `panes`: omitted / null → `All`; `"all"` → `All`; array of integers → `Ids`.
/// - `mode`: `"visible"` (must be one of `visible|scrollback|all`).
/// - `trim_trailing_blank_lines`: `true`.
fn parse_pane_content_args(v: &serde_json::Value) -> Result<(PaneFilter, String, bool), String> {
    // `pane_id` is what every other pane command takes: it means that one pane.
    if v.get("pane_id").is_some() && v.get("panes").is_some() {
        return Err("give \"panes\" or \"pane_id\", not both".to_string());
    }
    let panes = match v.get("panes") {
        None if v.get("pane_id").is_some() => PaneFilter::Ids(vec![required_u32(v, "pane_id")?]),
        None | Some(serde_json::Value::Null) => PaneFilter::All,
        Some(serde_json::Value::String(s)) if s == "all" => PaneFilter::All,
        Some(serde_json::Value::String(s)) => {
            return Err(format!("\"panes\" string must be \"all\", got \"{}\"", s));
        }
        Some(serde_json::Value::Array(arr)) => {
            let mut ids = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let id = item
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| format!("\"panes\"[{}] must be a non-negative integer", i))?;
                ids.push(id);
            }
            PaneFilter::Ids(ids)
        }
        Some(_) => {
            return Err(
                "\"panes\" must be the string \"all\" or an array of integer ids".to_string(),
            );
        }
    };

    let mode = v
        .get("mode")
        .and_then(|m| m.as_str())
        .unwrap_or("visible")
        .to_string();
    if mode != "visible" && mode != "scrollback" && mode != "all" {
        return Err(format!(
            "\"mode\" must be one of \"visible\", \"scrollback\", \"all\" (got \"{}\")",
            mode
        ));
    }

    let trim = match v.get("trim_trailing_blank_lines") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(_) => {
            return Err("\"trim_trailing_blank_lines\" must be a boolean".to_string());
        }
    };

    Ok((panes, mode, trim))
}

/// The canonical socket path for this process.
pub fn socket_path() -> PathBuf {
    Path::new("/tmp").join(format!("kova-{}.sock", std::process::id()))
}

/// Remove the socket file (called from will_terminate for explicit cleanup).
pub fn cleanup() {
    let path = socket_path();
    if path.exists() {
        let _ = std::fs::remove_file(&path);
        log::debug!("IPC: socket cleaned up at {}", path.display());
    }
}

// ─── Event subscriptions ────────────────────────────────────────────────────

/// The topics a client can subscribe to.
///
/// A bitmask rather than a list of strings because the publisher's "is anyone
/// listening?" test runs on Kova's render tick: it has to be one relaxed atomic
/// load, and cost nothing at all when nobody is subscribed (the normal case).
pub mod topic {
    /// The pane holding the user's attention changed — including losing it
    /// entirely when Kova stops being the active app.
    pub const FOCUS: u32 = 1 << 0;
    /// A pane's `awaiting` flag was raised or retracted.
    pub const PANE_STATUS: u32 = 1 << 1;
    /// A pane started or stopped working (the Braille spinner in its title).
    pub const PANE_WORKING: u32 = 1 << 2;
    /// A pane appeared.
    pub const PANE_OPEN: u32 = 1 << 3;
    /// A pane went away.
    pub const PANE_CLOSE: u32 = 1 << 4;
    /// The subjects of Cmd+P changed: one created, renamed, deleted, moved, or
    /// a pane filed into or out of one, whoever did it.
    pub const SUBJECTS: u32 = 1 << 5;

    pub const ALL: u32 = FOCUS | PANE_STATUS | PANE_WORKING | PANE_OPEN | PANE_CLOSE | SUBJECTS;

    /// Wire names, in bit order — `names()` relies on that ordering.
    pub const ALL_NAMES: [&str; 6] = [
        "focus",
        "pane-status",
        "pane-working",
        "pane-open",
        "pane-close",
        "subjects",
    ];

    pub fn from_name(name: &str) -> Option<u32> {
        let bit = ALL_NAMES.iter().position(|n| *n == name)?;
        Some(1 << bit)
    }

    /// The names covered by `mask`, in bit order (echoed back in the subscribe
    /// snapshot so a client can see what it actually got).
    pub fn names(mask: u32) -> Vec<&'static str> {
        ALL_NAMES
            .iter()
            .enumerate()
            .filter(|(bit, _)| mask & (1 << bit) != 0)
            .map(|(_, name)| *name)
            .collect()
    }
}

/// How many events a subscriber may fall behind before Kova gives up on it.
const EVENT_QUEUE_CAP: usize = 256;

/// Silence after which a subscribed connection is sent a `ping`.
const EVENT_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a write to a subscriber may block before we call the client dead.
/// Only reached if it stopped reading and the socket buffer filled up.
const EVENT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

struct Subscriber {
    id: u64,
    topics: u32,
    /// Bounded on purpose: `publish` runs on the main thread and must never
    /// block, so it `try_send`s and drops the client when the queue is full.
    tx: mpsc::SyncSender<String>,
}

static SUBSCRIBERS: Mutex<Vec<Subscriber>> = Mutex::new(Vec::new());
/// Union of every subscriber's topics — what `has_subscribers` reads.
static SUBSCRIBED_TOPICS: AtomicU32 = AtomicU32::new(0);
static NEXT_SUBSCRIBER_ID: AtomicU64 = AtomicU64::new(1);

/// A poisoned lock must not disable the event system for the rest of the run:
/// the data behind it is a plain Vec, and a panic mid-publish leaves it valid.
fn subscribers() -> std::sync::MutexGuard<'static, Vec<Subscriber>> {
    SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner())
}

fn refresh_topic_mask(subs: &[Subscriber]) {
    let mask = subs.iter().fold(0u32, |acc, sub| acc | sub.topics);
    SUBSCRIBED_TOPICS.store(mask, Ordering::Relaxed);
}

fn register_subscriber(topics: u32) -> (u64, mpsc::Receiver<String>) {
    let (tx, rx) = mpsc::sync_channel::<String>(EVENT_QUEUE_CAP);
    let id = NEXT_SUBSCRIBER_ID.fetch_add(1, Ordering::Relaxed);
    let mut subs = subscribers();
    subs.push(Subscriber { id, topics, tx });
    refresh_topic_mask(&subs);
    log::info!(
        "IPC: subscriber {} listening on {:?}",
        id,
        topic::names(topics)
    );
    (id, rx)
}

fn unregister_subscriber(id: u64) {
    let mut subs = subscribers();
    subs.retain(|sub| sub.id != id);
    refresh_topic_mask(&subs);
    log::info!("IPC: subscriber {} gone", id);
}

/// True if at least one client wants any of `topics`. Lets the main thread skip
/// the whole state-diffing pass when nobody is listening.
pub fn has_subscribers(topics: u32) -> bool {
    SUBSCRIBED_TOPICS.load(Ordering::Relaxed) & topics != 0
}

/// Push one event to every subscriber of `topic`. Called from the main thread.
///
/// Never blocks and never touches a socket: it fills bounded queues that the
/// connection threads drain. A client too slow to keep up is dropped rather than
/// served a hole — it must reconnect, and a fresh `subscribe` hands it a
/// snapshot, so it resyncs instead of carrying a silently wrong view of the world.
pub fn publish(topic: u32, event: serde_json::Value) {
    if !has_subscribers(topic) {
        return;
    }
    let line = event.to_string();
    let mut subs = subscribers();
    let before = subs.len();
    subs.retain(|sub| {
        if sub.topics & topic == 0 {
            return true;
        }
        match sub.tx.try_send(line.clone()) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                log::warn!(
                    "IPC: subscriber {} fell {} events behind — dropping it",
                    sub.id,
                    EVENT_QUEUE_CAP
                );
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    });
    if subs.len() != before {
        refresh_topic_mask(&subs);
    }
}

/// Pump queued events to a subscribed client until its connection dies.
///
/// Runs on that connection's own thread, which is the whole point: the socket
/// write happens here, never on the main thread that produced the event.
fn stream_events(stream: &UnixStream, events: mpsc::Receiver<String>) {
    let mut writer = stream;
    let _ = stream.set_write_timeout(Some(EVENT_WRITE_TIMEOUT));
    loop {
        let line = match events.recv_timeout(EVENT_HEARTBEAT) {
            Ok(line) => line,
            // Nothing happened for a while. The ping is how we notice a client
            // that died without closing (the write fails), and how a client
            // notices Kova is gone (silence past its own watchdog).
            Err(mpsc::RecvTimeoutError::Timeout) => r#"{"event":"ping"}"#.to_string(),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if writeln!(writer, "{}", line).is_err() || writer.flush().is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(line: &str) -> String {
        parse_command(line).err().expect("expected an error")
    }

    #[test]
    fn move_pane_parses_one_or_many_panes_to_a_tab_or_a_new_tab() {
        use crate::window::MoveTarget;
        match parse_command(r#"{"cmd":"move-pane","pane_id":4,"tab_id":2}"#).unwrap() {
            IpcCommand::MovePanes { pane_ids, target } => {
                assert_eq!(pane_ids, vec![4]);
                assert_eq!(target, MoveTarget::Tab(2));
            }
            _ => panic!("expected MovePanes"),
        }
        match parse_command(r#"{"cmd":"move-pane","pane_ids":[4,5],"new_tab":true,"title":" SOC2 "}"#).unwrap() {
            IpcCommand::MovePanes { pane_ids, target } => {
                assert_eq!(pane_ids, vec![4, 5]);
                assert_eq!(target, MoveTarget::NewTab { title: Some("SOC2".into()) });
            }
            _ => panic!("expected MovePanes"),
        }
        assert!(err(r#"{"cmd":"move-pane","tab_id":2}"#).contains("pane_id"));
        assert!(err(r#"{"cmd":"move-pane","pane_id":4}"#).contains("tab_id"));
        assert!(err(r#"{"cmd":"move-pane","pane_id":4,"tab_id":2,"new_tab":true}"#).contains("not both"));
        assert!(err(r#"{"cmd":"move-pane","pane_id":4,"tab_id":2,"title":"x"}"#).contains("new_tab"));
        assert!(err(r#"{"cmd":"move-pane","pane_ids":"4","tab_id":2}"#).contains("array"));
    }

    // --- Characterization of the pane commands (13/10/2026, docs/embedding.md) ---

    #[test]
    fn response_json_shape() {
        assert_eq!(
            IpcResponse::Ok { data: None }.to_json(),
            serde_json::json!({"ok": true})
        );
        assert_eq!(
            IpcResponse::Ok {
                data: Some(serde_json::json!([1]))
            }
            .to_json(),
            serde_json::json!({"ok": true, "data": [1]})
        );
        assert_eq!(
            IpcResponse::Error {
                message: "pane 3 not found".into()
            }
            .to_json(),
            serde_json::json!({"ok": false, "error": "pane 3 not found"})
        );
    }

    fn data(r: IpcResponse) -> serde_json::Value {
        match r {
            IpcResponse::Ok { data: Some(d) } => d,
            _ => panic!("expected ok with data"),
        }
    }

    #[test]
    fn pane_content_keeps_request_order_duplicates_and_misses() {
        let d = data(pane_content_response(vec![2, 9, 2], |id| {
            (id == 2).then(|| serde_json::json!({"id": 2, "text": "x"}))
        }));
        assert_eq!(
            d,
            serde_json::json!({"panes": [
                {"id": 2, "text": "x"},
                {"id": 9, "error": "not found"},
                {"id": 2, "text": "x"},
            ]})
        );
        assert_eq!(
            data(pane_content_response(vec![], |_| None)),
            serde_json::json!({"panes": []})
        );
    }

    #[test]
    fn pane_count_totals_only_the_panes_found() {
        let d = data(pane_count_response(vec![1, 5, 2], |id| match id {
            1 => Some((3, 4)),
            2 => Some((10, 12)),
            _ => None,
        }));
        assert_eq!(
            d,
            serde_json::json!({
                "total_chars": 13,
                "total_bytes": 16,
                "panes": [
                    {"id": 1, "chars": 3, "bytes": 4},
                    {"id": 5, "error": "not found"},
                    {"id": 2, "chars": 10, "bytes": 12},
                ],
            })
        );
    }

    #[test]
    fn withdraw_asks_parses_and_refuses_odd_session_ids() {
        match parse_command(r#"{"cmd":"withdraw-asks","session_id":"7cc50c49-61e0"}"#) {
            Ok(IpcCommand::WithdrawAsks { session_id }) => assert_eq!(session_id, "7cc50c49-61e0"),
            _ => panic!("withdraw-asks"),
        }
        assert_eq!(
            err(r#"{"cmd":"withdraw-asks"}"#),
            "missing \"session_id\" field"
        );
        assert_eq!(
            err(r#"{"cmd":"withdraw-asks","session_id":3}"#),
            "\"session_id\" must be a string"
        );
        assert_eq!(
            err(r#"{"cmd":"withdraw-asks","session_id":"a b"}"#),
            "\"session_id\" must be a plain session id"
        );
    }

    #[test]
    fn ask_with_a_card_and_the_asker_commands_parse() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let card = r#"{"version":1,"title":"T","blocks":[{"type":"text","text":"b"}],"actions":[{"id":"ok","label":"OK"}]}"#;
        let ask = format!(r#"{{"cmd":"ask","question":{{"id":"{id}","from":{{"name":"x","session_id":"s1"}},"card":{card}}}}}"#);
        match parse_command(&ask) {
            Ok(IpcCommand::Ask(q)) => {
                assert_eq!(q.message, "T — b", "derived when the caller gives none");
                assert_eq!(q.actions, vec!["ok", "other"]);
                assert!(q.card.is_some());
            }
            other => panic!("{:?}", other.err()),
        }
        let bad = ask.replace(r#""version":1"#, r#""version":2"#);
        assert_eq!(err(&bad), "unknown card version 2");
        let update = format!(r#"{{"cmd":"update-ask","id":"{id}","session_id":"s1","card":{card}}}"#);
        assert!(matches!(parse_command(&update), Ok(IpcCommand::UpdateAsk { .. })));
        assert_eq!(err(&format!(r#"{{"cmd":"update-ask","id":"{id}","session_id":"s1"}}"#)), "missing card");
        assert_eq!(err(&format!(r#"{{"cmd":"update-ask","id":"{id}","card":{card}}}"#)), "updating requires an asker session id");
        assert!(matches!(
            parse_command(&format!(r#"{{"cmd":"withdraw-ask","id":"{id}","session_id":"s1"}}"#)),
            Ok(IpcCommand::WithdrawAsk { .. })
        ));
        assert_eq!(err(&format!(r#"{{"cmd":"withdraw-ask","id":"{id}"}}"#)), "withdrawing requires an asker session id");
        assert_eq!(err(r#"{"cmd":"withdraw-ask","id":"../x","session_id":"s1"}"#), "\"id\" must be a UUID");
    }

    #[test]
    fn ask_board_commands_parse() {
        assert!(matches!(
            parse_command(r#"{"cmd":"list-asks"}"#),
            Ok(IpcCommand::ListAsks)
        ));
        assert_eq!(
            err(r#"{"cmd":"list-asks","id":"x"}"#),
            "unknown field \"id\" for command \"list-asks\" (accepts no field besides \"cmd\")"
        );
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        match parse_command(&format!(
            r#"{{"cmd":"answer-ask","id":"{id}","action":"OK","text":"go"}}"#
        )) {
            Ok(IpcCommand::AnswerAsk {
                id: got,
                action,
                text,
            }) => {
                assert_eq!(
                    (got.as_str(), action.as_str(), text.as_str()),
                    (id, "OK", "go")
                )
            }
            _ => panic!("answer-ask"),
        }
        match parse_command(&format!(
            r#"{{"cmd":"answer-ask","id":"{id}","action":"KO"}}"#
        )) {
            Ok(IpcCommand::AnswerAsk { text, .. }) => {
                assert_eq!(text, "", "text defaults to empty")
            }
            _ => panic!("answer-ask without text"),
        }
        assert_eq!(
            err(r#"{"cmd":"answer-ask","action":"OK"}"#),
            "missing \"id\" field"
        );
        assert_eq!(
            err(r#"{"cmd":"answer-ask","id":"../x","action":"OK"}"#),
            "\"id\" must be a UUID"
        );
        assert_eq!(
            err(&format!(r#"{{"cmd":"answer-ask","id":"{id}"}}"#)),
            "missing \"action\" field"
        );
        assert_eq!(
            err(&format!(r#"{{"cmd":"answer-ask","id":"{id}","action":1}}"#)),
            "\"action\" must be a string"
        );
        assert_eq!(
            err(&format!(
                r#"{{"cmd":"answer-ask","id":"{id}","action":"OK","pane_id":1}}"#
            )),
            "unknown field \"pane_id\" for command \"answer-ask\" (accepts: id, action, text)"
        );
    }

    #[test]
    fn pane_commands_parse() {
        assert!(matches!(
            parse_command(r#"{"cmd":"list-panes"}"#),
            Ok(IpcCommand::ListPanes)
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"close-pane","pane_id":4}"#),
            Ok(IpcCommand::ClosePaneById(4))
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"focus-pane","pane_id":4}"#),
            Ok(IpcCommand::FocusPane(4))
        ));
        match parse_command(r#"{"cmd":"send-keys","pane_id":4,"text":"ls\r"}"#) {
            Ok(IpcCommand::SendKeys { pane_id: 4, text }) => assert_eq!(text, "ls\r"),
            _ => panic!("send-keys"),
        }
        assert_eq!(
            err(r#"{"cmd":"send-keys","pane_id":4}"#),
            "missing \"text\" field"
        );
        assert!(parse_command(r#"{"cmd":"close-pane"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"focus-pane","pane_id":"4"}"#).is_err());
    }

    #[test]
    fn pane_content_args_defaults_and_errors() {
        match parse_command(r#"{"cmd":"get-pane-content"}"#) {
            Ok(IpcCommand::GetPaneContent {
                panes: PaneFilter::All,
                mode,
                trim_trailing_blank_lines: true,
            }) => {
                assert_eq!(mode, "visible")
            }
            _ => panic!("defaults"),
        }
        match parse_command(
            r#"{"cmd":"count-pane-content","panes":[3,1,3],"mode":"scrollback","trim_trailing_blank_lines":false}"#,
        ) {
            Ok(IpcCommand::CountPaneContent {
                panes: PaneFilter::Ids(ids),
                mode,
                trim_trailing_blank_lines: false,
            }) => {
                assert_eq!(ids, vec![3, 1, 3]);
                assert_eq!(mode, "scrollback");
            }
            _ => panic!("explicit args"),
        }
        assert!(matches!(
            parse_command(r#"{"cmd":"get-pane-content","panes":"all","mode":"all"}"#),
            Ok(IpcCommand::GetPaneContent {
                panes: PaneFilter::All,
                ..
            })
        ));
        assert_eq!(
            err(r#"{"cmd":"get-pane-content","panes":"some"}"#),
            "\"panes\" string must be \"all\", got \"some\""
        );
        assert_eq!(
            err(r#"{"cmd":"get-pane-content","panes":[1,-2]}"#),
            "\"panes\"[1] must be a non-negative integer"
        );
        assert_eq!(
            err(r#"{"cmd":"get-pane-content","mode":"grid"}"#),
            "\"mode\" must be one of \"visible\", \"scrollback\", \"all\" (got \"grid\")"
        );
        assert_eq!(
            err(r#"{"cmd":"get-pane-content","trim_trailing_blank_lines":"no"}"#),
            "\"trim_trailing_blank_lines\" must be a boolean"
        );
    }

    #[test]
    fn rejects_unknown_field() {
        // A typo on a normal command.
        assert_eq!(
            err(r#"{"cmd":"send-keys","pane_id":1,"text":"x","panes":"all"}"#),
            "unknown field \"panes\" for command \"send-keys\" (accepts: pane_id, text)"
        );
        // A command that takes no fields at all.
        assert_eq!(
            err(r#"{"cmd":"list-panes","pane_id":1}"#),
            "unknown field \"pane_id\" for command \"list-panes\" (accepts no field besides \"cmd\")"
        );
    }

    #[test]
    fn pane_id_stands_for_one_pane() {
        for cmd in ["get-pane-content", "count-pane-content"] {
            let line = format!(r#"{{"cmd":"{cmd}","pane_id":232}}"#);
            assert!(matches!(
                parse_command(&line),
                Ok(IpcCommand::GetPaneContent { panes: PaneFilter::Ids(ids), .. }
                    | IpcCommand::CountPaneContent { panes: PaneFilter::Ids(ids), .. }) if ids == [232]
            ));
        }
        assert!(matches!(
            parse_command(r#"{"cmd":"split","pane_id":7}"#),
            Ok(IpcCommand::Split { tab_id: None, pane_id: Some(7), .. })
        ));
        for refused in [
            r#"{"cmd":"get-pane-content","pane_id":1,"panes":[1]}"#,
            r#"{"cmd":"get-pane-content","pane_id":"1"}"#,
            r#"{"cmd":"split","pane_id":7,"tab_id":4}"#,
            r#"{"cmd":"split","pane_id":7,"direction":"vertical"}"#,
        ] {
            assert!(parse_command(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn accepts_documented_fields() {
        assert!(parse_command(
            r#"{"cmd":"get-pane-content","panes":[1,2],"mode":"all","trim_trailing_blank_lines":false}"#
        )
        .is_ok());
        // `split`/`new-tab` use `command`, not `cmd`, for the shell command.
        assert!(parse_command(r#"{"cmd":"split","direction":"vertical","command":"ls"}"#).is_ok());
        assert!(matches!(
            parse_command(r#"{"cmd":"split","command":"ls"}"#),
            Ok(IpcCommand::Split { tab_id: None, run: false, .. })
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"split","tab_id":4,"command":"ls","run":true}"#),
            Ok(IpcCommand::Split { tab_id: Some(4), run: true, .. })
        ));
        for refused in [
            r#"{"cmd":"split","tab_id":"4"}"#,
            r#"{"cmd":"split","tab_id":4,"direction":"vertical"}"#,
            r#"{"cmd":"split","tab_id":4,"run":true}"#,
            r#"{"cmd":"split","command":"ls","run":"yes"}"#,
        ] {
            assert!(parse_command(refused).is_err(), "{refused}");
        }
        assert!(parse_command(r#"{"cmd":"list-panes"}"#).is_ok());
    }

    #[test]
    fn set_pane_status_parses_both_states() {
        assert!(matches!(
            parse_command(r#"{"cmd":"set-pane-status","pane_id":7,"status":"waiting"}"#),
            Ok(IpcCommand::SetPaneStatus {
                pane_id: 7,
                waiting: true
            })
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"set-pane-status","pane_id":7,"status":"none"}"#),
            Ok(IpcCommand::SetPaneStatus {
                pane_id: 7,
                waiting: false
            })
        ));
    }

    #[test]
    fn notify_defaults_title_pane_and_sound() {
        // A hook only has to supply the message; the rest has sane defaults so
        // that the shortest possible call still produces a usable notification.
        let parsed = parse_command(r#"{"cmd":"notify","message":"done"}"#);
        match parsed {
            Ok(IpcCommand::Notify {
                pane_id,
                title,
                message,
                sound,
            }) => {
                assert_eq!(pane_id, None);
                assert_eq!(title, "Kova");
                assert_eq!(message, "done");
                assert!(!sound);
            }
            _ => panic!("notify should parse with only a message"),
        }
    }

    #[test]
    fn set_anchor_takes_a_pane_or_a_named_conversation() {
        assert!(matches!(
            parse_command(r#"{"cmd":"set-anchor","pane_id":3}"#),
            Ok(IpcCommand::SetAnchor {
                pane_id: Some(3),
                ..
            })
        ));
        match parse_command(
            r#"{"cmd":"set-anchor","cwd":"/w","session_id":"abc","agent":"codex","label":"prez"}"#,
        ) {
            Ok(IpcCommand::SetAnchor {
                cwd,
                session_id,
                agent,
                label,
                ..
            }) => {
                assert_eq!(cwd.as_deref(), Some("/w"));
                assert_eq!(session_id.as_deref(), Some("abc"));
                assert_eq!(agent.as_deref(), Some("codex"));
                assert_eq!(label.as_deref(), Some("prez"));
            }
            _ => panic!("expected a named conversation"),
        }
    }

    #[test]
    fn set_anchor_refuses_what_it_cannot_make_sense_of() {
        // Nothing to anchor at all, an agent Kova cannot resume, an empty string
        // where a path was expected, and a field nobody reads. A session id with
        // no agent is not here: it parses, and the handler drops the id (see
        // `anchors::from_named`), because the directory alone is still an anchor.
        assert_eq!(
            err(r#"{"cmd":"set-anchor"}"#),
            "set-anchor needs \"pane_id\" or \"cwd\""
        );
        assert!(parse_command(r#"{"cmd":"set-anchor","cwd":"/w","agent":"aider"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"set-anchor","cwd":""}"#).is_err());
        assert!(parse_command(r#"{"cmd":"set-anchor","cwd":"/w","project":"x"}"#).is_err());
    }

    #[test]
    fn wake_pane_takes_a_pane_id() {
        assert!(matches!(
            parse_command(r#"{"cmd":"wake-pane","pane_id":4}"#),
            Ok(IpcCommand::WakePane(4))
        ));
        assert!(parse_command(r#"{"cmd":"wake-pane"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"wake-pane","pane_id":4,"focus":true}"#).is_err());
    }

    #[test]
    fn pause_pane_takes_a_pane_id() {
        assert!(matches!(
            parse_command(r#"{"cmd":"pause-pane","pane_id":4}"#),
            Ok(IpcCommand::PausePane(4))
        ));
        assert!(parse_command(r#"{"cmd":"pause-pane"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"pause-pane","pane_id":4,"force":true}"#).is_err());
    }

    #[test]
    fn clear_anchors_takes_no_argument() {
        assert!(matches!(
            parse_command(r#"{"cmd":"clear-anchors"}"#),
            Ok(IpcCommand::ClearAnchors)
        ));
        assert!(parse_command(r#"{"cmd":"clear-anchors","all":true}"#).is_err());
    }

    #[test]
    fn ask_dnd_reads_or_sets_the_pause() {
        assert!(matches!(parse_command(r#"{"cmd":"ask-dnd"}"#), Ok(IpcCommand::AskDnd { minutes: None })));
        assert!(matches!(parse_command(r#"{"cmd":"ask-dnd","minutes":20}"#), Ok(IpcCommand::AskDnd { minutes: Some(20) })));
        assert!(matches!(parse_command(r#"{"cmd":"ask-dnd","minutes":0}"#), Ok(IpcCommand::AskDnd { minutes: Some(0) })));
        assert!(parse_command(r#"{"cmd":"ask-dnd","minutes":-5}"#).is_err());
        assert!(parse_command(r#"{"cmd":"ask-dnd","minutes":"20"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"ask-dnd","minutes":5000}"#).is_err());
        assert!(parse_command(r#"{"cmd":"ask-dnd","pane_id":1}"#).is_err());
    }

    #[test]
    fn auto_pause_reads_or_sets_its_two_settings() {
        assert!(matches!(
            parse_command(r#"{"cmd":"auto-pause"}"#),
            Ok(IpcCommand::AutoPause { enabled: None, hours: None })
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"auto-pause","enabled":true}"#),
            Ok(IpcCommand::AutoPause { enabled: Some(true), hours: None })
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"auto-pause","hours":1.5}"#),
            Ok(IpcCommand::AutoPause { enabled: None, hours: Some(h) }) if h == 1.5
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"auto-pause","enabled":false,"hours":3}"#),
            Ok(IpcCommand::AutoPause { enabled: Some(false), hours: Some(h) }) if h == 3.0
        ));
        assert!(parse_command(r#"{"cmd":"auto-pause","hours":0}"#).is_err());
        assert!(parse_command(r#"{"cmd":"auto-pause","hours":-2}"#).is_err());
        assert!(parse_command(r#"{"cmd":"auto-pause","enabled":"yes"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"auto-pause","minutes":30}"#).is_err());
    }

    #[test]
    fn reload_config_takes_no_argument() {
        assert!(matches!(
            parse_command(r#"{"cmd":"reload-config"}"#),
            Ok(IpcCommand::ReloadConfig)
        ));
        assert!(parse_command(r#"{"cmd":"reload-config","path":"/tmp/x"}"#).is_err());
    }

    #[test]
    fn notify_reads_pane_title_and_sound() {
        let parsed = parse_command(
            r#"{"cmd":"notify","pane_id":42,"title":"Claude Code","message":"terminé","sound":true}"#,
        );
        match parsed {
            Ok(IpcCommand::Notify {
                pane_id,
                title,
                message,
                sound,
            }) => {
                assert_eq!(pane_id, Some(42));
                assert_eq!(title, "Claude Code");
                assert_eq!(message, "terminé");
                assert!(sound);
            }
            _ => panic!("notify should parse all its fields"),
        }
    }

    #[test]
    fn notify_rejects_a_missing_or_mistyped_message() {
        assert_eq!(
            err(r#"{"cmd":"notify","pane_id":1}"#),
            "missing \"message\" field"
        );
        assert_eq!(
            err(r#"{"cmd":"notify","message":"x","sound":"yes"}"#),
            "\"sound\" must be a boolean"
        );
        assert_eq!(
            err(r#"{"cmd":"notify","message":"x","pane":1}"#),
            "unknown field \"pane\" for command \"notify\" (accepts: pane_id, title, message, sound)"
        );
    }

    #[test]
    fn mark_completed_takes_only_a_pane_id() {
        assert!(matches!(
            parse_command(r#"{"cmd":"mark-completed","pane_id":7}"#),
            Ok(IpcCommand::MarkCompleted { pane_id: 7 })
        ));
        assert_eq!(
            err(r#"{"cmd":"mark-completed"}"#),
            "missing \"pane_id\" field"
        );
        assert_eq!(
            err(r#"{"cmd":"mark-completed","pane_id":7,"status":"done"}"#),
            "unknown field \"status\" for command \"mark-completed\" (accepts: pane_id)"
        );
    }

    #[test]
    fn bell_takes_only_a_pane_id() {
        assert!(matches!(
            parse_command(r#"{"cmd":"bell","pane_id":7}"#),
            Ok(IpcCommand::Bell { pane_id: 7 })
        ));
        assert_eq!(err(r#"{"cmd":"bell"}"#), "missing \"pane_id\" field");
        assert_eq!(
            err(r#"{"cmd":"bell","pane_id":7,"status":"done"}"#),
            "unknown field \"status\" for command \"bell\" (accepts: pane_id)"
        );
    }

    #[test]
    fn mark_started_takes_only_a_pane_id() {
        assert!(matches!(
            parse_command(r#"{"cmd":"mark-started","pane_id":7}"#),
            Ok(IpcCommand::MarkStarted { pane_id: 7 })
        ));
        assert_eq!(
            err(r#"{"cmd":"mark-started"}"#),
            "missing \"pane_id\" field"
        );
    }

    #[test]
    fn ids_out_of_u32_or_of_the_wrong_type_are_rejected_not_wrapped() {
        let bad = "\"pane_id\" must be a non-negative integer up to 4294967295";
        // 2^32 + 7 used to wrap onto pane 7.
        assert_eq!(err(r#"{"cmd":"bell","pane_id":4294967303}"#), bad);
        assert_eq!(err(r#"{"cmd":"bell","pane_id":"7"}"#), bad);
        assert_eq!(err(r#"{"cmd":"focus-pane","pane_id":-1}"#), bad);
        assert_eq!(err(r#"{"cmd":"notify","message":"m","pane_id":7.5}"#), bad);
        assert!(matches!(
            parse_command(r#"{"cmd":"bell","pane_id":4294967295}"#),
            Ok(IpcCommand::Bell {
                pane_id: 4294967295
            })
        ));
    }

    #[test]
    fn set_pane_status_rejects_anything_else() {
        // A hook that mistypes the state must fail loudly rather than silently
        // clearing (or setting) the flag.
        assert_eq!(
            err(r#"{"cmd":"set-pane-status","pane_id":7,"status":"busy"}"#),
            "\"status\" must be \"waiting\" or \"none\""
        );
        assert_eq!(
            err(r#"{"cmd":"set-pane-status","pane_id":7}"#),
            "\"status\" must be \"waiting\" or \"none\""
        );
        assert_eq!(
            err(r#"{"cmd":"set-pane-status","status":"waiting"}"#),
            "missing \"pane_id\" field"
        );
    }

    #[test]
    fn unknown_command_takes_precedence_over_field_check() {
        assert_eq!(
            err(r#"{"cmd":"bogus","whatever":1}"#),
            "unknown command: bogus"
        );
    }

    #[test]
    fn the_home_tab_commands_parse_and_never_guess() {
        assert!(matches!(
            parse_command(r#"{"cmd":"set-home-tab","tab_id":3}"#),
            Ok(IpcCommand::SetHomeTab { tab_id: Some(3) })
        ));
        assert!(matches!(
            parse_command(r#"{"cmd":"set-home-tab","tab_id":null}"#),
            Ok(IpcCommand::SetHomeTab { tab_id: None })
        ));
        assert!(parse_command(r#"{"cmd":"set-home-tab"}"#).is_err_and(|e| e.contains("missing")));
        assert!(matches!(
            parse_command(r#"{"cmd":"set-home-topics","topics":[{"label":"a","pane_id":2}]}"#),
            Ok(IpcCommand::SetHomeTopics(t)) if t[0].pane_id == Some(2)
        ));
        assert!(parse_command(r#"{"cmd":"set-home-topics"}"#).is_err());
        assert!(matches!(parse_command(r#"{"cmd":"get-home"}"#), Ok(IpcCommand::GetHome)));
        assert!(matches!(
            parse_command(r#"{"cmd":"find-panes","query":" a b "}"#),
            Ok(IpcCommand::FindPanes { query, limit: crate::pane_search::DEFAULT_LIMIT }) if query == "a b"
        ));
        for bad in [r#"{"cmd":"find-panes"}"#, r#"{"cmd":"find-panes","query":" , "}"#, r#"{"cmd":"find-panes","query":"a","limit":0}"#] {
            assert!(parse_command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn subject_commands_parse_and_check_their_names() {
        assert!(matches!(
            parse_command(r#"{"cmd":"list-subjects"}"#),
            Ok(IpcCommand::ListSubjects)
        ));
        match parse_command(r#"{"cmd":"set-pane-subject","pane_id":4,"subject":"  auth  "}"#) {
            Ok(IpcCommand::SetPaneSubject {
                pane_id: 4,
                subject,
            }) => {
                assert_eq!(
                    subject.as_deref(),
                    Some("auth"),
                    "trimmed as the Cmd+P prompt trims"
                );
            }
            _ => panic!("set-pane-subject with a name"),
        }
        assert!(matches!(
            parse_command(r#"{"cmd":"set-pane-subject","pane_id":4,"subject":null}"#),
            Ok(IpcCommand::SetPaneSubject {
                pane_id: 4,
                subject: None
            })
        ));
        let err = |line: &str| match parse_command(line) {
            Err(e) => e,
            Ok(_) => panic!("{line} must be refused"),
        };
        assert!(
            err(r#"{"cmd":"set-pane-subject","pane_id":4}"#).contains("missing \"subject\""),
            "a forgotten field never reads as taking the pane out"
        );
        assert_eq!(
            err(r#"{"cmd":"set-pane-subject","pane_id":4,"subject":"  "}"#),
            "\"subject\" must not be empty"
        );
        assert_eq!(
            err(r#"{"cmd":"set-pane-subject","pane_id":4,"subject":"a\nb"}"#),
            "\"subject\" must not contain control characters"
        );
        assert_eq!(
            err(r#"{"cmd":"set-pane-subject","pane_id":4,"subject":3}"#),
            "\"subject\" must be a string"
        );
        let long = format!(
            r#"{{"cmd":"set-pane-subject","pane_id":4,"subject":"{}"}}"#,
            "x".repeat(201)
        );
        assert!(err(&long).contains("longer than 200"));

        match parse_command(
            r#"{"cmd":"rename-subject","tab_id":2,"name":"auth","new_name":"login"}"#,
        ) {
            Ok(IpcCommand::RenameSubject {
                tab_id: 2,
                name,
                new_name,
            }) => {
                assert_eq!((name.as_str(), new_name.as_str()), ("auth", "login"));
            }
            _ => panic!("rename-subject"),
        }
        assert_eq!(
            err(r#"{"cmd":"rename-subject","tab_id":2,"name":"auth"}"#),
            "missing \"new_name\" field"
        );
        match parse_command(r#"{"cmd":"delete-subject","tab_id":2,"name":"auth"}"#) {
            Ok(IpcCommand::DeleteSubject { tab_id: 2, name }) => assert_eq!(name, "auth"),
            _ => panic!("delete-subject"),
        }
        assert_eq!(
            err(r#"{"cmd":"delete-subject","name":"auth"}"#),
            "missing \"tab_id\" field"
        );
        match parse_command(r#"{"cmd":"set-subject-color","tab_id":2,"name":"auth","color":5}"#) {
            Ok(IpcCommand::SetSubjectColor {
                tab_id: 2,
                name,
                color: 5,
            }) => assert_eq!(name, "auth"),
            _ => panic!("set-subject-color"),
        }
        assert_eq!(
            err(r#"{"cmd":"set-subject-color","tab_id":2,"name":"auth","color":6}"#),
            "\"color\" must be 0..5"
        );
        assert_eq!(
            err(r#"{"cmd":"set-subject-color","tab_id":2,"name":"auth","color":null}"#),
            "\"color\" must be 0..5"
        );
        assert_eq!(
            err(r#"{"cmd":"set-subject-color","tab_id":2,"name":"auth"}"#),
            "missing \"color\" field"
        );
        assert_eq!(
            err(r#"{"cmd":"delete-subject","tab_id":2,"name":"auth","pane_id":1}"#),
            "unknown field \"pane_id\" for command \"delete-subject\" (accepts: tab_id, name)"
        );
    }

    #[test]
    fn subscribe_without_events_takes_every_topic() {
        assert!(matches!(
            parse_command(r#"{"cmd":"subscribe"}"#),
            Ok(IpcCommand::Subscribe { topics }) if topics == topic::ALL
        ));
    }

    #[test]
    fn subscribe_builds_the_mask_from_the_named_events() {
        assert!(matches!(
            parse_command(r#"{"cmd":"subscribe","events":["focus","pane-close"]}"#),
            Ok(IpcCommand::Subscribe { topics }) if topics == topic::FOCUS | topic::PANE_CLOSE
        ));
    }

    #[test]
    fn subscribe_rejects_an_unknown_event() {
        // A typo here would otherwise leave the client waiting forever for events
        // that will never come — the failure has to be loud and immediate.
        assert_eq!(
            err(r#"{"cmd":"subscribe","events":["focous"]}"#),
            "unknown event \"focous\" — known events: focus, pane-status, pane-working, pane-open, pane-close, subjects"
        );
        assert_eq!(
            err(r#"{"cmd":"subscribe","events":[]}"#),
            "\"events\" must not be empty (omit it to get every topic)"
        );
        assert_eq!(
            err(r#"{"cmd":"subscribe","events":"focus"}"#),
            "\"events\" must be an array of strings"
        );
    }

    #[test]
    fn topic_names_round_trip_through_the_mask() {
        for name in topic::ALL_NAMES {
            let bit = topic::from_name(name).expect("every listed name must parse");
            assert_eq!(topic::names(bit), vec![name]);
        }
        assert_eq!(topic::names(topic::ALL), topic::ALL_NAMES.to_vec());
        assert_eq!(topic::from_name("nope"), None);
    }
}
