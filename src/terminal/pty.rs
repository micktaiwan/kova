use parking_lot::RwLock;
use rustix::termios::{self, Winsize};
use rustix_openpty::openpty;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use super::parser::VteHandler;
use super::TerminalState;

/// Entry in the global PTY registry.
struct PtyEntry {
    child_pid: u32,
    /// Raw fd of the master PTY. Valid as long as this entry is in the registry.
    /// SAFETY: `Pty::drop` removes the entry *before* `OwnedFd` is dropped,
    /// so the fd is always valid while the entry exists.
    master_fd: i32,
    shutdown: Arc<AtomicBool>,
}

impl Clone for PtyEntry {
    fn clone(&self) -> Self {
        PtyEntry { child_pid: self.child_pid, master_fd: self.master_fd, shutdown: self.shutdown.clone() }
    }
}

/// Global cumulative I/O counters (persist across pane lifetimes).
pub static GLOBAL_INPUT_CHARS: AtomicU64 = AtomicU64::new(0);

/// How long `Pty::write` may spend pushing bytes into the PTY before dropping the tail.
/// It runs on the main thread, so an unresponsive child must never block it for long.
const WRITE_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);
pub static GLOBAL_PRINTABLE_CHARS: AtomicU64 = AtomicU64::new(0);

/// Global registry of live PTYs.
/// Used by `shutdown_all()` on app termination to signal every PTY reader thread,
/// and by `foreground_process_count()` to check running processes globally.
static PTY_REGISTRY: parking_lot::Mutex<Vec<PtyEntry>> =
    parking_lot::Mutex::new(Vec::new());

/// The reaper threads of dropped PTYs that may still be running, so that
/// `wait_for_reapers` can wait for them. Finished ones are pruned whenever a
/// new one is added.
static REAPERS: parking_lot::Mutex<Vec<std::thread::JoinHandle<()>>> =
    parking_lot::Mutex::new(Vec::new());

/// Wait until every PTY dropped so far is reaped: its shell and its
/// foreground job gone (a job that ignores SIGHUP is killed after
/// `JOB_GRACE`, so this takes at most about that long). Returns how many
/// reapers were still running. For a library host quitting (`crate::embed::
/// shutdown`); Kova.app's quit path is `shutdown_all`.
pub fn wait_for_reapers() -> usize {
    let handles = std::mem::take(&mut *REAPERS.lock());
    let running = handles.iter().filter(|h| !h.is_finished()).count();
    for h in handles {
        let _ = h.join();
    }
    running
}

/// Returns the foreground process group ID if it differs from the shell's PID
/// (i.e. a command like vim, cargo, etc. is running).
fn foreground_pgid(master_fd: i32, child_pid: u32) -> Option<i32> {
    let fg_pgid = unsafe { libc::tcgetpgrp(master_fd) };
    if fg_pgid > 0 && fg_pgid != child_pid as i32 {
        Some(fg_pgid)
    } else {
        None
    }
}

/// What a process is: the program's name, plus its version when the way it is
/// installed on disk reveals one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub name: String,
    pub version: Option<String>,
    /// A one-shot Codex command runs without the interactive title spinner.
    pub codex_batch: bool,
}

impl ProcessInfo {
    /// One string for display: "claude 2.1.226", or just "vim" when the
    /// version is unknown. Empty when the name could not be resolved.
    pub fn label(&self) -> String {
        match &self.version {
            Some(v) if !self.name.is_empty() => format!("{} {}", self.name, v),
            _ => self.name.clone(),
        }
    }
}

/// The direct children of `pid`, via `proc_listchildpids`.
fn child_pids(pid: i32) -> Vec<i32> {
    // First call to get count
    let count = unsafe { libc::proc_listchildpids(pid, std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0i32; count as usize];
    let actual = unsafe {
        libc::proc_listchildpids(
            pid,
            pids.as_mut_ptr() as *mut libc::c_void,
            (pids.len() * std::mem::size_of::<i32>()) as i32,
        )
    };
    if actual <= 0 {
        return Vec::new();
    }
    // proc_listchildpids returns a *count* of PIDs written, not a byte
    // length — dividing by size_of::<i32>() truncated every shell with
    // fewer than four children down to zero.
    pids.truncate(actual as usize);
    pids.retain(|&p| p > 0);
    pids
}

/// Resident size of one process in bytes, 0 when it cannot be read (gone, or
/// not ours).
fn resident_bytes(pid: i32) -> u64 {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
    let ret = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, &mut info as *mut _ as *mut libc::c_void, size)
    };
    if ret == size { info.pti_resident_size } else { 0 }
}

/// Resident memory of `root` and all its descendants, in bytes. A pid seen
/// twice is counted once, so a process that moves while the tree is walked
/// cannot double the total.
pub fn tree_resident_bytes(root: i32) -> u64 {
    if root <= 0 {
        return 0;
    }
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![root];
    let mut total = 0u64;
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        total += resident_bytes(pid);
        stack.extend(child_pids(pid));
    }
    total
}

/// The name and version of the program running as `pid`.
///
/// The obvious source, `proc_name`, returns the kernel's `p_comm`: the basename
/// of the *file* that was executed, truncated to 16 characters. Claude Code
/// installs its binary as `~/.local/share/claude/versions/2.1.226`, so `p_comm`
/// there is a version number and never the word "claude" — every caller reading
/// a program name out of it got `2.1.226`.
///
/// argv[0] is the name the program was invoked under, which is what `ps` shows
/// and what a human calls the program, so that is the name. The executable's
/// own basename is then worth keeping when it looks like a version: that is
/// exactly the case that broke the name, and it answers "which version of
/// Claude is this pane running".
pub fn process_info(pid: u32) -> ProcessInfo {
    let args = proc_args(pid);
    let name = args
        .as_ref()
        .map(|(_, argv0, _)| program_name(argv0))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| proc_comm(pid));
    let version = args.as_ref().and_then(|(exe_path, _, _)| version_from_exe_path(exe_path));
    let codex_batch = name == "codex" && args.is_some_and(|(_, _, batch)| batch);
    ProcessInfo { name, version, codex_batch }
}

/// Which process names the foreground group: the agent when it belongs to
/// that group (`agent` = its pid and pgid), else the group leader. An agent
/// suspended or sent to the background has another pgid and is not described.
fn described_pid(fg_pgid: i32, agent: Option<(u32, i32)>) -> u32 {
    match agent {
        Some((pid, pgid)) if pgid == fg_pgid => pid,
        _ => fg_pgid as u32,
    }
}

/// The executable path, argv[0] and whether argv[1] names a batch subcommand.
///
/// The area is laid out as: argc (i32), the executable path, NUL padding, then
/// argv[0], argv[1]… The fields we need sit at the
/// front, so a small buffer is enough — the kernel copies out what fits instead
/// of failing, which avoids allocating `KERN_ARGMAX` (1 MiB) per probe.
fn proc_args(pid: u32) -> Option<(String, String, bool)> {
    let mut buf = vec![0u8; 4096];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len <= std::mem::size_of::<libc::c_int>() {
        return None;
    }
    parse_proc_args(&buf[..len])
}

/// Check argc before inspecting argv[1] so we never read the environment
/// as a command. Keep only the mode, never the prompt or other arguments.
fn parse_proc_args(buf: &[u8]) -> Option<(String, String, bool)> {
    let (argc, body) = buf.split_first_chunk::<4>()?;
    let argc = libc::c_int::from_ne_bytes(*argc);
    let end = body.iter().position(|&b| b == 0)?;
    let exe_path = String::from_utf8_lossy(&body[..end]).into_owned();
    // The path is followed by one or more NULs before argv[0] starts.
    let rest = &body[end..];
    let start = rest.iter().position(|&b| b != 0)?;
    let rest = &rest[start..];
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let batch = argc > 1 && rest.get(end + 1..).is_some_and(|args| {
        args.starts_with(b"exec\0") || args.starts_with(b"e\0") || args.starts_with(b"review\0")
    });
    Some((exe_path, String::from_utf8_lossy(&rest[..end]).into_owned(), batch))
}

/// The kernel's `p_comm` for `pid` — the fallback when argv[0] is unreadable.
fn proc_comm(pid: u32) -> String {
    let mut name_buf = [0u8; 256];
    let len = unsafe {
        libc::proc_name(pid as i32, name_buf.as_mut_ptr() as *mut libc::c_void, 256)
    };
    if len > 0 {
        String::from_utf8_lossy(&name_buf[..len as usize]).into_owned()
    } else {
        String::new()
    }
}

/// The program name inside an argv[0]: its last path component, without the
/// leading dash a login shell is exec'd with.
fn program_name(argv0: &str) -> String {
    argv0.rsplit('/').next().unwrap_or(argv0).trim_start_matches('-').to_string()
}

/// The version an executable path carries in its own name, if any.
///
/// Only a basename that is nothing but a version number counts (`2.1.226`,
/// `v1.0`); anything a program could plausibly be called is not a version.
fn version_from_exe_path(exe_path: &str) -> Option<String> {
    let base = exe_path.rsplit('/').next().unwrap_or(exe_path);
    let digits = base.strip_prefix('v').unwrap_or(base);
    let parts: Vec<&str> = digits.split('.').collect();
    let numeric = parts.len() >= 2
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    numeric.then(|| base.to_string())
}

/// What a spawned shell is told beyond Kova's own variables: the socket its
/// `KOVA_SOCKET` names, and the host's extra variables.
///
/// Kova.app always spawns with `SpawnEnv::default()` — its own socket, nothing
/// extra. A library host (`crate::embed`) names the socket it serves, so the
/// hooks running in its panes talk to it rather than to Kova.app.
pub struct SpawnEnv {
    pub socket: std::path::PathBuf,
    /// `(name, value)`, set before Kova's own variables (which win).
    pub vars: Vec<(String, String)>,
    /// The shell to run; `None` = `$SHELL` (else `/bin/zsh`), what Kova.app
    /// always runs. Tests name `/bin/sh` so no user setup plays a part.
    pub shell: Option<String>,
}

impl Default for SpawnEnv {
    fn default() -> Self {
        SpawnEnv { socket: crate::ipc::socket_path(), vars: Vec::new(), shell: None }
    }
}

/// The half-typed count after the user sent `data`: printable characters
/// add up; Return, Ctrl-C, Ctrl-U and a lone Escape reset it; escape
/// sequences (arrows, function keys) do not count. A paste counts its
/// characters, newlines included as text.
pub fn typed_after(prev: u32, data: &[u8], paste: bool) -> u32 {
    if paste {
        return prev.saturating_add(data.iter().filter(|b| (**b & 0xC0) != 0x80).count() as u32);
    }
    match data {
        [b'\r'] | [b'\n'] | [0x03] | [0x15] | [0x1b] => 0,
        [0x1b, ..] => prev,
        _ => {
            let printable = std::str::from_utf8(data).map(|t| t.chars().filter(|c| !c.is_control()).count()).unwrap_or(0);
            if data.contains(&b'\r') {
                0
            } else {
                prev.saturating_add(printable as u32)
            }
        }
    }
}

/// Most bytes the reader applies in one batch (one write lock).
const READ_BATCH: usize = 32 * 1024;

/// Read once (the caller polled: data is there), then keep reading while
/// more is already readable and `buf` has room, without waiting. Returns the
/// bytes read and whether the stream ended after them. A PTY read returns
/// whatever the kernel holds, often a kilobyte or less; output arriving fast
/// used to take the terminal's write lock once per such read.
fn read_batch(file: &mut std::fs::File, fd: std::os::fd::RawFd, buf: &mut [u8]) -> std::io::Result<(usize, bool)> {
    let mut n = loop {
        match file.read(buf) {
            Ok(n) => break n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    };
    if n == 0 {
        return Ok((0, true));
    }
    while n < buf.len() {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, 0) } <= 0 || pfd.revents & libc::POLLIN == 0 {
            break;
        }
        match file.read(&mut buf[n..]) {
            Ok(0) => return Ok((n, true)),
            Ok(m) => n += m,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // What was read is applied; the error shows on the next read.
            Err(_) => break,
        }
    }
    Ok((n, false))
}

pub struct Pty {
    master_fd: OwnedFd,
    child_pid: u32,
    shutdown: Arc<AtomicBool>,
    pub input_chars: Arc<AtomicU64>,
    /// Characters the user typed or pasted since his last Return (Ctrl-C,
    /// Ctrl-U and Escape reset it): a pane UI event is not typed over a
    /// half-written line (`docs/pane-ui-spec.md` § 12).
    pub typed_pending: AtomicU32,
    /// Shared with TerminalState — updated on every write (input) and by the
    /// parser (output) so the status bar can show time since last interaction.
    pub last_activity_secs: Arc<AtomicU64>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    /// True for placeholder PTYs that have no child process.
    is_dummy: bool,
}

impl Pty {
    pub fn spawn(
        cols: u16,
        rows: u16,
        terminal: Arc<RwLock<TerminalState>>,
        shell_exited: Arc<AtomicBool>,
        shell_ready: Arc<AtomicBool>,
        working_dir: Option<&str>,
        pane_id: u32,
        open_timer: Arc<crate::surface::PaneOpenTimer>,
        env: &SpawnEnv,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let pty_pair = openpty(None, None)?;

        let master_fd = pty_pair.controller;
        let slave_fd = pty_pair.user;

        // Set initial window size
        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let _ = termios::tcsetwinsize(master_fd.as_fd(), winsize);

        let shell = env
            .shell
            .clone()
            .unwrap_or_else(|| std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string()));
        // Login shell: arg0 = "-" + shell name (e.g. "-zsh")
        let shell_name = std::path::Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("zsh");
        let arg0 = format!("-{}", shell_name);

        let start_dir = working_dir
            .map(String::from)
            .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| "/".to_string()));

        // Raw fd values for use inside pre_exec (which is async-signal-safe)
        let slave_raw = slave_fd.as_raw_fd();
        let master_raw = master_fd.as_raw_fd();

        // Spawn shell using Command + pre_exec (like Alacritty).
        // pre_exec runs in the child after fork, before exec — the correct
        // place for setsid + TIOCSCTTY to establish the controlling terminal.
        let mut command = std::process::Command::new(&shell);
        // An app started from an agent's shell inherits its NO_COLOR, and every
        // program in its panes would then draw in monochrome. A host that wants
        // it still can: its variables come next.
        command.env_remove("NO_COLOR");
        // The host's variables first, so the ones Kova sets below win: a host
        // cannot point KOVA_SOCKET / KOVA_PANE_ID somewhere else by accident.
        for (key, value) in &env.vars {
            command.env(key, value);
        }
        let child = unsafe {
            command
                .arg0(&arg0)
                .stdin(std::process::Stdio::from(std::fs::File::from_raw_fd(libc::dup(slave_raw))))
                .stdout(std::process::Stdio::from(std::fs::File::from_raw_fd(libc::dup(slave_raw))))
                .stderr(std::process::Stdio::from(std::fs::File::from_raw_fd(libc::dup(slave_raw))))
                .env("TERM", "xterm-256color")
                // Kova renders 24-bit SGR (38;2;r;g;b), but every program that
                // sniffs its colours from the environment — Pi, chalk, most
                // TUIs — only believes COLORTERM. Without this line they all
                // quantize their theme to the 256-colour palette.
                .env("COLORTERM", "truecolor")
                .env("TERM_PROGRAM", "Kova")
                .env("KOVA_SHELL_INTEGRATION", "1")
                .env("KOVA_SOCKET", &env.socket)
                .env("KOVA_PANE_ID", pane_id.to_string())
                .current_dir(&start_dir)
                .pre_exec(move || {
                    // New session — required before TIOCSCTTY
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }

                    // Set the slave PTY as controlling terminal
                    // (stdin fd 0 is the slave after Command sets it up)
                    if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }

                    // Close fds that the child doesn't need
                    libc::close(slave_raw);
                    libc::close(master_raw);

                    // Reset signal handlers
                    libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::signal(libc::SIGALRM, libc::SIG_DFL);

                    Ok(())
                })
                .spawn()?
        };

        let child_pid = child.id();
        drop(slave_fd);

        let shutdown = Arc::new(AtomicBool::new(false));
        PTY_REGISTRY.lock().push(PtyEntry { child_pid, master_fd: master_fd.as_raw_fd(), shutdown: shutdown.clone() });

        // Every copy of the master must be close-on-exec. A plain `dup` is not,
        // so each shell spawned later inherited the masters of every pane open
        // at the time: closing a pane then left its master open in those other
        // shells, the terminal was never hung up, and whatever ran in it (a
        // Claude session, typically) lived on with no pane — stuck in exit,
        // even after SIGKILL, waiting for output nobody would ever read.
        let dup_fd = dup_cloexec(master_fd.as_raw_fd());
        if dup_fd < 0 {
            return Err("dup() failed".into());
        }
        let reader_fd = unsafe { OwnedFd::from_raw_fd(dup_fd) };

        // Dup for VteHandler write-back (CSI responses)
        let writer_dup = dup_cloexec(master_fd.as_raw_fd());
        if writer_dup < 0 {
            return Err("dup() failed for writer".into());
        }
        let writer_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(writer_dup) });

        let input_chars = Arc::new(AtomicU64::new(0));
        let last_activity_secs = terminal.read().last_activity_secs.clone();

        let reader_shutdown = shutdown.clone();
        let reader_handle = std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut file = unsafe { std::fs::File::from_raw_fd(reader_fd.into_raw_fd()) };
                let raw_fd = file.as_raw_fd();
                let mut parser = vte::Parser::new();
                let mut handler = VteHandler::new(terminal, writer_fd);
                // One read, then whatever else is already readable, up to
                // READ_BATCH bytes: parsed and applied under one write lock
                // instead of one lock per kernel read (`read_batch`).
                let mut buf = vec![0u8; READ_BATCH];
                let mut eof = false;

                // Raw PTY capture for offline replay through the `drive()` test
                // harness (see notes/display-glitches.md). ON by default so the
                // alt-screen "hole" bug — which nobody can reproduce on demand —
                // is already being recorded when it strikes. Bytes are the exact
                // stream fed to the parser, so the file replays verbatim.
                //
                // Disabled with KOVA_PTY_CAPTURE=0 (or off/false/no). The path
                // embeds the app process id: pane_ids restart at 1 each launch,
                // so two concurrent instances would otherwise truncate each
                // other's live captures. When a chunk reaches CAPTURE_CHUNK_CAP
                // it is rotated to "<path>.1" and a fresh chunk starts, so
                // capture never stops on long-lived panes while disk stays
                // bounded at 2 chunks per pane; replay = ".1" then current.
                // Stale files are pruned at startup (see main.rs).
                let capture_enabled = match std::env::var("KOVA_PTY_CAPTURE") {
                    Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no" | ""),
                    Err(_) => true,
                };
                const CAPTURE_CHUNK_CAP: u64 = 128 * 1024 * 1024; // 2 chunks kept => <=256 MiB per pane
                let capture_path = format!(
                    "{}/Library/Logs/Kova/pty-capture-{}-{}.raw",
                    std::env::var("HOME").unwrap_or_default(),
                    std::process::id(),
                    pane_id
                );
                let mut capture_written: u64 = 0;
                let mut capture: Option<std::fs::File> = if capture_enabled {
                    match std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&capture_path) {
                        Ok(f) => {
                            log::info!("PTY capture enabled: {}", capture_path);
                            Some(f)
                        }
                        Err(e) => {
                            log::warn!("PTY capture open failed for {}: {}", capture_path, e);
                            None
                        }
                    }
                } else {
                    None
                };

                loop {
                    if reader_shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    // Wait for data with a timeout instead of a bare blocking
                    // read(): EOF on the master requires *every* slave fd to
                    // close, so a HUP-ignoring descendant (nohup, disowned
                    // job) keeps read() blocked forever — and Pty::drop joins
                    // this thread from the AppKit main thread, freezing the
                    // whole app. The timeout guarantees the shutdown flag is
                    // re-checked within ~100ms.
                    let mut pfd = libc::pollfd { fd: raw_fd, events: libc::POLLIN, revents: 0 };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        log::warn!("PTY poll error: {}", err);
                        eof = true;
                        break;
                    }
                    if rc == 0 {
                        continue; // timeout — re-check shutdown
                    }
                    match read_batch(&mut file, raw_fd, &mut buf) {
                        Ok((0, _)) => { eof = true; break; }
                        Ok((n, ended)) => {
                            eof = ended;
                            if !shell_ready.load(Ordering::Relaxed) {
                                shell_ready.store(true, Ordering::Relaxed);
                                // First byte from the shell = first prompt is ready.
                                open_timer.mark_shell_ready(pane_id);
                            }
                            if capture.is_some() {
                                if capture_written + n as u64 > CAPTURE_CHUNK_CAP {
                                    capture = None; // close current chunk before rename
                                    let rotated = format!("{}.1", capture_path);
                                    let _ = std::fs::rename(&capture_path, &rotated);
                                    match std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&capture_path) {
                                        Ok(f) => {
                                            log::info!("PTY capture rotated for pane {} at {} MiB", pane_id, CAPTURE_CHUNK_CAP / (1024 * 1024));
                                            capture = Some(f);
                                        }
                                        Err(e) => log::warn!("PTY capture rotation reopen failed for {}: {}", capture_path, e),
                                    }
                                    capture_written = 0;
                                }
                                if let Some(f) = capture.as_mut() {
                                    let _ = f.write_all(&buf[..n]);
                                    capture_written += n as u64;
                                }
                            }
                            parser.advance(&mut handler, &buf[..n]);
                            handler.apply_ops();
                            if eof {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => { log::warn!("PTY read error: {}", e); eof = true; break; }
                    }
                }
                if eof {
                    shell_exited.store(true, Ordering::Relaxed);
                }
                log::info!("PTY reader thread exiting");
            })?;

        Ok(Pty {
            master_fd,
            child_pid,
            shutdown,
            input_chars,
            typed_pending: AtomicU32::new(0),
            last_activity_secs,
            reader_thread: Some(reader_handle),
            is_dummy: false,
        })
    }

    /// Create a lightweight dummy PTY with no child process.
    /// Used for placeholder tabs during deferred restore — avoids spawning
    /// a shell process that would compete with the active tab's shell for
    /// zshrc/plugin loading time.
    pub fn dummy() -> Result<Self, Box<dyn std::error::Error>> {
        let pty_pair = openpty(None, None)?;
        Ok(Pty {
            master_fd: pty_pair.controller,
            child_pid: 0,
            shutdown: Arc::new(AtomicBool::new(false)),
            input_chars: Arc::new(AtomicU64::new(0)),
            typed_pending: AtomicU32::new(0),
            last_activity_secs: Arc::new(AtomicU64::new(0)),
            reader_thread: None,
            is_dummy: true,
        })
    }

    /// Test-only: a childless PTY whose other end is handed back in raw mode, so a
    /// test can read exactly the bytes Kova wrote (no echo, no CR/LF translation).
    #[cfg(test)]
    pub fn capture() -> (Self, OwnedFd) {
        let pair = openpty(None, None).expect("openpty");
        let mut tio = termios::tcgetattr(&pair.user).expect("tcgetattr");
        tio.make_raw();
        termios::tcsetattr(&pair.user, termios::OptionalActions::Now, &tio).expect("tcsetattr");
        let pty = Pty {
            master_fd: pair.controller,
            child_pid: 0,
            shutdown: Arc::new(AtomicBool::new(false)),
            input_chars: Arc::new(AtomicU64::new(0)),
            typed_pending: AtomicU32::new(0),
            last_activity_secs: Arc::new(AtomicU64::new(0)),
            reader_thread: None,
            is_dummy: true,
        };
        (pty, pair.user)
    }

    /// Returns true if this PTY has a real child process (not a dummy).
    pub fn is_live(&self) -> bool {
        !self.is_dummy
    }

    /// Write every byte, looping on short writes, without ever hanging the UI thread.
    ///
    /// A PTY master takes only what fits in the line discipline's input buffer — a few
    /// kilobytes at most — and returns how much it took. A single `write` therefore drops
    /// the tail of anything larger, silently, with no error: that is how a long message
    /// pushed through the IPC `send-keys` path arrived truncated.
    ///
    /// Looping alone is not enough: the fd is blocking and this runs on the main thread
    /// (key input, and IPC commands served from the tick loop), so a child that has
    /// stopped reading its stdin would freeze the whole app. Every attempt therefore
    /// waits for writability through `poll`, under a total budget: past it the tail is
    /// dropped, loudly, which is what the old code did on the very first short write.
    ///
    /// Returns how many bytes actually reached the PTY.
    fn write_bounded(&self, data: &[u8]) -> usize {
        let raw_fd = self.master_fd.as_raw_fd();
        let deadline = std::time::Instant::now() + WRITE_BUDGET;
        let mut done = 0usize;
        while done < data.len() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                log::warn!("PTY write timed out, dropped {} bytes", data.len() - done);
                break;
            }
            let mut pfd = libc::pollfd { fd: raw_fd, events: libc::POLLOUT, revents: 0 };
            let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("PTY poll failed, dropped {} bytes", data.len() - done);
                break;
            }
            if ready == 0 {
                log::warn!("PTY write timed out, dropped {} bytes", data.len() - done);
                break;
            }
            match rustix::io::write(&self.master_fd, &data[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(rustix::io::Errno::INTR) | Err(rustix::io::Errno::AGAIN) => continue,
                Err(err) => {
                    log::warn!("PTY write dropped {} bytes: {err}", data.len() - done);
                    break;
                }
            }
        }
        done
    }

    /// The user typed (or pasted) `data`: keep the half-typed count.
    pub fn note_typed(&self, data: &[u8], paste: bool) {
        let prev = self.typed_pending.load(Ordering::Relaxed);
        self.typed_pending.store(typed_after(prev, data, paste), Ordering::Relaxed);
    }

    pub fn write(&self, data: &[u8]) {
        let written = self.write_bounded(data);
        // Count UTF-8 characters (non-continuation bytes) actually written
        let n = data[..written].iter().filter(|b| (*b & 0xC0) != 0x80).count() as u64;
        self.input_chars.fetch_add(n, Ordering::Relaxed);
        GLOBAL_INPUT_CHARS.fetch_add(n, Ordering::Relaxed);
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.last_activity_secs.store(now_secs, Ordering::Relaxed);
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        log::trace!("PTY resize: pid={}, cols={}, rows={}", self.child_pid, cols, rows);
        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let _ = termios::tcsetwinsize(self.master_fd.as_fd(), winsize);
        // TIOCSWINSZ (via tcsetwinsize) automatically sends SIGWINCH to the
        // foreground process group when the controlling terminal is properly
        // established (setsid + TIOCSCTTY in pre_exec).
    }

    /// Foreground process *and* its name in a single tcgetpgrp probe, for
    /// callers that need both (the status bar and the pane switcher show the
    /// name; `check_running` needs the yes/no).
    ///
    /// `None` = the shell itself owns the terminal. `Some(info)` = another
    /// process does; `info.name` is empty when the name could not be resolved,
    /// so an empty name must never be read as "no foreground process".
    pub fn foreground_process(&self) -> Option<ProcessInfo> {
        self.foreground_process_preferring(None)
    }

    /// `foreground_process`, but describing `agent_pid` instead of the group
    /// leader when the agent runs in the foreground group. A launcher script
    /// (`#!/usr/bin/env bash` that sets up a proxy, then runs `claude`) leads
    /// the group, so its argv[0] — `bash` — would otherwise name the pane.
    pub fn foreground_process_preferring(&self, agent_pid: Option<u32>) -> Option<ProcessInfo> {
        if self.is_dummy {
            return None;
        }
        let fg_pgid = foreground_pgid(self.master_fd.as_raw_fd(), self.child_pid)?;
        let agent = agent_pid.map(|pid| (pid, unsafe { libc::getpgid(pid as i32) }));
        Some(process_info(described_pid(fg_pgid, agent)))
    }

    /// Hang up the job running in the foreground, leaving the shell alive: what
    /// pausing a pane does to its agent. Same escalation as a closed pane
    /// (`reap_foreground_job`: SIGHUP, then SIGKILL after `JOB_GRACE`), run on
    /// its own thread so the UI does not wait out the grace. False when the
    /// shell itself owns the terminal, and nothing was signalled.
    pub fn hang_up_foreground_job(&self) -> bool {
        if self.is_dummy {
            return false;
        }
        let Some(pgid) = foreground_pgid(self.master_fd.as_raw_fd(), self.child_pid) else {
            return false;
        };
        std::thread::spawn(move || reap_foreground_job(pgid));
        true
    }

    /// Returns the name of the foreground process if it differs from the shell
    /// (i.e. a command like vim, cargo, etc. is running).
    pub fn foreground_process_name(&self) -> Option<String> {
        self.foreground_process().map(|p| p.name).filter(|name| !name.is_empty())
    }

    /// Returns the PID of the child shell process.
    pub fn pid(&self) -> u32 {
        self.child_pid
    }

    /// Returns the list of child processes of the shell (pid, name + version).
    /// Uses macOS `proc_listchildpids`, then `process_info` for each child.
    pub fn child_processes(&self) -> Vec<(u32, ProcessInfo)> {
        child_pids(self.child_pid as i32)
            .into_iter()
            .map(|cpid| (cpid as u32, process_info(cpid as u32)))
            .collect()
    }

    /// Resident memory of the pane: the shell and every process below it
    /// (the agent, and the MCP servers and tools it started), in bytes. Zero
    /// for a pane with no real child.
    pub fn tree_resident_bytes(&self) -> u64 {
        if self.is_dummy {
            return 0;
        }
        tree_resident_bytes(self.child_pid as i32)
    }

    /// Returns the current working directory of the child shell process.
    /// Uses macOS `proc_pidinfo` with `PROC_PIDVNODEPATHINFO`.
    pub fn cwd(&self) -> Option<String> {
        unsafe {
            let mut vpi: libc::proc_vnodepathinfo = std::mem::zeroed();
            let ret = libc::proc_pidinfo(
                self.child_pid as i32,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                &mut vpi as *mut _ as *mut libc::c_void,
                std::mem::size_of::<libc::proc_vnodepathinfo>() as i32,
            );
            if ret <= 0 {
                return None;
            }
            let path = std::ffi::CStr::from_ptr(vpi.pvi_cdir.vip_path.as_ptr() as *const i8);
            path.to_str().ok().map(String::from)
        }
    }
}

/// `dup` with close-on-exec set atomically, so no child spawned meanwhile on
/// another thread can inherit the copy. -1 on failure, like `dup`.
fn dup_cloexec(fd: i32) -> i32 {
    unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) }
}

/// Escalate signals to reap a child process: SIGHUP → SIGTERM → SIGKILL.
/// Each step waits `step_ms` before checking with `waitpid(WNOHANG)`.
fn reap_child(pid: i32, step_ms: u64) {
    let signals = [
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGKILL, "SIGKILL"),
    ];
    for (sig, name) in &signals {
        unsafe {
            if libc::kill(pid, *sig) != 0 {
                log::debug!("reap_child: pid {} already gone before {}", pid, name);
                return;
            }
        }
        log::debug!("reap_child: sent {} to pid {}", name, pid);
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
        let ret = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        if ret != 0 {
            log::info!("reap_child: pid {} reaped after {}", pid, name);
            return;
        }
    }
    log::warn!("reap_child: pid {} still alive after SIGKILL (should not happen)", pid);
}

/// How long the job a pane was running gets to exit on its own once its pane
/// is closed, before it is killed. Long enough for Claude Code to finish
/// writing its transcript, short enough that nothing outlives its pane.
const JOB_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Make sure the foreground job of a closed pane dies with it.
///
/// The hangup only reaches the shell, which may be killed before it passes it
/// on, and a program can ignore it anyway: Claude Code survived its pane that
/// way, with nothing left to show it and nothing left to type into it. The
/// job's process group gets SIGHUP, then SIGKILL if it is still there after
/// `JOB_GRACE`.
fn reap_foreground_job(pgid: i32) {
    if !is_foreign_job(pgid, unsafe { libc::getpgrp() }) {
        return;
    }
    let gone = || unsafe { libc::killpg(pgid, 0) } != 0;
    if gone() {
        return;
    }
    unsafe { libc::killpg(pgid, libc::SIGHUP) };
    let deadline = std::time::Instant::now() + JOB_GRACE;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if gone() {
            log::info!("Foreground job {} of a closed pane exited on SIGHUP", pgid);
            return;
        }
    }
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    log::info!("Foreground job {} outlived its pane by {:?}: killed", pgid, JOB_GRACE);
}

/// True if `pgid` names a process group that is safe to signal: a real group,
/// and not Kova's own. `killpg(0)` would hit Kova's group and `killpg(1)` the
/// init process — a stale answer from `tcgetpgrp` must never turn into either.
fn is_foreign_job(pgid: i32, own_pgrp: i32) -> bool {
    pgid > 1 && pgid != own_pgrp
}

/// Count how many PTYs have a foreground process that differs from the shell.
/// This is the global equivalent of `Pane::foreground_process_name().is_some()`.
pub fn foreground_process_count() -> u32 {
    let registry = PTY_REGISTRY.lock();
    registry.iter().filter(|e| foreground_pgid(e.master_fd, e.child_pid).is_some()).count() as u32
}

/// Signal all live PTY reader threads to stop and kill their child processes.
/// Called once from `AppDelegate::will_terminate`.
pub fn shutdown_all() {
    let entries = PTY_REGISTRY.lock().clone();
    log::info!("Shutting down {} PTY(s)", entries.len());
    let handles: Vec<_> = entries
        .into_iter()
        .map(|entry| {
            entry.shutdown.store(true, Ordering::Relaxed);
            let pid = entry.child_pid;
            std::thread::Builder::new()
                .name(format!("pty-reaper-{}", pid))
                .spawn(move || reap_child(pid as i32, 25))
        })
        .collect();
    for h in handles {
        if let Ok(h) = h {
            let _ = h.join();
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.is_dummy {
            return;
        }
        self.shutdown.store(true, Ordering::Relaxed);
        // Read before anything closes: the question needs the master open.
        let job = foreground_pgid(self.master_fd.as_raw_fd(), self.child_pid);
        // Send SIGHUP to the child so it exits, which causes EOF on the reader fd.
        // Without this, the reader thread could block indefinitely on read().
        let kill_rc = unsafe { libc::kill(self.child_pid as i32, libc::SIGHUP) };
        if kill_rc != 0 {
            let err = std::io::Error::last_os_error();
            // ESRCH is expected if the child already exited — don't log noise.
            if err.raw_os_error() != Some(libc::ESRCH) {
                log::warn!("PTY: kill(SIGHUP, {}) failed: {}", self.child_pid, err);
            }
        }
        if let Some(handle) = self.reader_thread.take() {
            // With the polling reader this join is bounded (~100ms + parse
            // time); anything slower means the shutdown path regressed and
            // we're back to freezing the main thread on pane close.
            let t0 = std::time::Instant::now();
            let _ = handle.join();
            let elapsed = t0.elapsed();
            if elapsed.as_millis() > 500 {
                log::warn!("PTY: reader join for child {} took {:?}", self.child_pid, elapsed);
            }
        }
        let pid = self.child_pid;
        PTY_REGISTRY.lock().retain(|e| e.child_pid != pid);
        let reap = move || {
            reap_child(pid as i32, 50);
            if let Some(pgid) = job {
                reap_foreground_job(pgid);
            }
        };
        let result = std::thread::Builder::new()
            .name(format!("pty-reaper-{}", pid))
            .spawn(reap.clone());
        match result {
            Ok(handle) => {
                let mut reapers = REAPERS.lock();
                reapers.retain(|h| !h.is_finished());
                reapers.push(handle);
            }
            Err(e) => {
                log::warn!("Failed to spawn reaper for pid {}: {}, reaping synchronously", pid, e);
                reap();
            }
        }
        log::info!("PTY child {} cleanup delegated to reaper thread", pid);
    }
}

#[cfg(test)]
mod tests {
    /// Bytes already waiting are read in one batch, up to the buffer, and
    /// the end of the stream is reported with the last bytes.
    #[test]
    fn a_batch_takes_everything_already_readable() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        // Written in small pieces, as a program prints: several reads' worth.
        for _ in 0..40 {
            writer.write_all(&[b'x'; 500]).unwrap();
        }
        let mut buf = vec![0u8; super::READ_BATCH];
        let (n, ended) = super::read_batch(&mut reader, fds[0], &mut buf).unwrap();
        assert_eq!((n, ended), (20_000, false));
        // More than the buffer holds: the rest waits for the next batch.
        writer.write_all(&vec![b'y'; 40_000]).unwrap();
        let (n, _) = super::read_batch(&mut reader, fds[0], &mut buf).unwrap();
        assert_eq!(n, super::READ_BATCH);
        drop(writer);
        let (n, ended) = super::read_batch(&mut reader, fds[0], &mut buf).unwrap();
        assert_eq!((n, ended), (40_000 - super::READ_BATCH, true));
    }

    #[test]
    fn a_process_tree_holds_at_least_its_root() {
        let me = std::process::id() as i32;
        let own = super::tree_resident_bytes(me);
        assert!(own > 0, "this test process has resident memory");
        assert_eq!(super::tree_resident_bytes(0), 0);
        assert_eq!(super::tree_resident_bytes(-1), 0);
    }

    #[test]
    fn a_process_tree_counts_its_children() {
        let mut child = std::process::Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let me = std::process::id() as i32;
        let alone = super::resident_bytes(me);
        let tree = super::tree_resident_bytes(me);
        let sleep = super::resident_bytes(child.id() as i32);
        child.kill().ok();
        child.wait().ok();
        assert!(sleep > 0);
        assert!(tree >= alone + sleep - alone / 10, "tree {} alone {} child {}", tree, alone, sleep);
    }

    use super::*;

    /// Build a KERN_PROCARGS2-shaped buffer: argc, exec path, padding, argv.
    fn procargs_buffer(exe_path: &str, argv: &[&str]) -> Vec<u8> {
        let mut buf = (argv.len() as libc::c_int).to_ne_bytes().to_vec();
        buf.extend_from_slice(exe_path.as_bytes());
        buf.extend_from_slice(&[0, 0, 0]); // the kernel pads with NULs
        for arg in argv {
            buf.extend_from_slice(arg.as_bytes());
            buf.push(0);
        }
        buf
    }

    #[test]
    fn only_a_real_foreign_process_group_is_signalled() {
        assert!(is_foreign_job(4242, 100));
        assert!(!is_foreign_job(100, 100), "never Kova's own group");
        assert!(!is_foreign_job(0, 100));
        assert!(!is_foreign_job(1, 100));
        assert!(!is_foreign_job(-1, 100));
    }

    #[test]
    fn a_duplicated_fd_is_close_on_exec() {
        let fd = dup_cloexec(1);
        assert!(fd >= 0);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        unsafe { libc::close(fd) };
        assert!(flags & libc::FD_CLOEXEC != 0);
    }

    #[test]
    fn proc_args_reads_the_exe_path_and_argv0() {
        let buf = procargs_buffer("/usr/bin/vim", &["vim", "notes.md"]);
        assert_eq!(
            parse_proc_args(&buf),
            Some(("/usr/bin/vim".to_string(), "vim".to_string(), false))
        );
    }

    #[test]
    fn proc_args_survives_a_truncated_buffer() {
        // A buffer cut short mid-argv still supplies the program name.
        let buf = procargs_buffer("/usr/bin/vim", &["vim", "notes.md"]);
        let cut = buf.len() - 4;
        assert_eq!(
            parse_proc_args(&buf[..cut]),
            Some(("/usr/bin/vim".to_string(), "vim".to_string(), false))
        );
    }

    #[test]
    fn codex_batch_requires_a_complete_subcommand_in_argv() {
        for arg in ["exec", "e", "review", "resume", "review my patch", "exec-more"] {
            let buf = procargs_buffer("/bin/codex", &["codex", arg, "prompt"]);
            assert_eq!(parse_proc_args(&buf).unwrap().2, matches!(arg, "exec" | "e" | "review"));
        }
        let mut buf = procargs_buffer("/bin/codex", &["codex"]);
        buf.extend_from_slice(b"exec\0");
        assert!(!parse_proc_args(&buf).unwrap().2);
    }

    #[test]
    fn proc_args_rejects_a_buffer_with_nothing_in_it() {
        assert_eq!(parse_proc_args(&[]), None);
        assert_eq!(parse_proc_args(&[1, 2]), None);
    }

    #[test]
    fn program_name_is_the_last_path_component() {
        assert_eq!(program_name("/usr/bin/vim"), "vim");
        assert_eq!(program_name("claude"), "claude");
    }

    #[test]
    fn program_name_drops_the_login_shell_dash() {
        assert_eq!(program_name("-zsh"), "zsh");
    }

    #[test]
    fn version_is_read_from_a_binary_named_after_it() {
        // How Claude Code installs itself — the case that used to surface as
        // the program's name.
        assert_eq!(
            version_from_exe_path("/Users/x/.local/share/claude/versions/2.1.226").as_deref(),
            Some("2.1.226")
        );
        assert_eq!(version_from_exe_path("/opt/tool/v1.0").as_deref(), Some("v1.0"));
    }

    #[test]
    fn a_program_name_is_never_mistaken_for_a_version() {
        assert_eq!(version_from_exe_path("/usr/bin/vim"), None);
        assert_eq!(version_from_exe_path("/usr/bin/python3.12"), None);
        assert_eq!(version_from_exe_path("/usr/bin/2"), None);
        assert_eq!(version_from_exe_path("/usr/bin/1."), None);
    }

    #[test]
    fn an_agent_under_a_launcher_names_the_foreground_group() {
        // deepseek-cc (bash, pid 100) leads the group and runs claude (pid 130).
        assert_eq!(described_pid(100, Some((130, 100))), 130);
    }

    #[test]
    fn the_group_leader_names_it_when_the_agent_is_elsewhere() {
        // claude suspended with ^Z, vim (pid 200) in the foreground.
        assert_eq!(described_pid(200, Some((130, 100))), 200);
        assert_eq!(described_pid(200, None), 200);
    }

    #[test]
    fn label_joins_the_name_and_version() {
        let claude = ProcessInfo { name: "claude".into(), version: Some("2.1.226".into()), codex_batch: false };
        assert_eq!(claude.label(), "claude 2.1.226");
        let vim = ProcessInfo { name: "vim".into(), version: None, codex_batch: false };
        assert_eq!(vim.label(), "vim");
    }

    /// Guards the sysctl call itself, which no synthetic buffer can cover.
    #[test]
    fn process_info_names_the_running_test_binary() {
        let info = process_info(std::process::id());
        assert!(!info.name.is_empty(), "argv[0] and p_comm both unreadable");
        assert!(info.name.starts_with("kova"), "unexpected name: {}", info.name);
    }
}

#[cfg(test)]
mod typed_tests {
    use super::typed_after;

    #[test]
    fn half_typed_count() {
        assert_eq!(typed_after(0, b"ab", false), 2);
        assert_eq!(typed_after(2, b"\x1b[A", false), 2, "arrows do not count");
        assert_eq!(typed_after(2, b"\r", false), 0);
        assert_eq!(typed_after(5, &[0x03], false), 0, "Ctrl-C");
        assert_eq!(typed_after(5, &[0x15], false), 0, "Ctrl-U");
        assert_eq!(typed_after(5, &[0x1b], false), 0, "Escape");
        assert_eq!(typed_after(1, "é".as_bytes(), false), 2);
        assert_eq!(typed_after(0, b"two\nlines", true), 9, "a paste counts");
        assert_eq!(typed_after(3, &[0x7f], false), 3, "backspace: no reset, no count");
    }
}
