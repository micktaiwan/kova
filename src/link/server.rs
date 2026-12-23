//! The listening side: pair a Mac holding the invite, and serve the linked
//! ones. Three requests: `ping`, `ipc` (this Kova's socket, byte for byte) and
//! `run` (a command, its input and outputs, as ssh does).

use super::discovery::{self, Announcement, DEFAULT_PORT};
use super::store::{Key, Peer, Store, clean_name};
use super::wire::{self, MAX_BODY, Mode, Receiver, Sender, kind};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Ipv6Addr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A caller has this long to prove who it is and say what it wants.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Callers not identified yet, at most: past it, new ones are dropped.
const MAX_STRANGERS: usize = 16;

/// Where the Kova socket is, asked at each request: `kova link serve` outlives
/// the app it speaks for.
pub type SocketPath = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

struct Shared {
    store: Store,
    socket: SocketPath,
    strangers: AtomicUsize,
}

pub struct Listening {
    pub port: u16,
    _announcement: Option<Announcement>,
}

/// Bind, announce, and accept on a background thread.
pub fn listen(store: Store, socket: SocketPath, announce: bool) -> Result<Listening, String> {
    let me = store.identity()?;
    let any = Ipv6Addr::UNSPECIFIED; // also takes IPv4
    let listener = if announce {
        TcpListener::bind((any, DEFAULT_PORT)).or_else(|_| TcpListener::bind((any, 0)))
    } else {
        TcpListener::bind((Ipv6Addr::LOCALHOST, 0))
    }
    .map_err(|e| format!("cannot listen: {}", e))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let announcement = if announce { Some(discovery::announce(&me.public, port)?) } else { None };
    let shared = Arc::new(Shared { store, socket, strangers: AtomicUsize::new(0) });
    std::thread::Builder::new()
        .name("link-listener".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("link: accept error: {}", e);
                        // Out of descriptors, accept fails at once, again and again.
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                };
                if shared.strangers.load(Ordering::Relaxed) >= MAX_STRANGERS {
                    continue;
                }
                let conn = shared.clone();
                conn.strangers.fetch_add(1, Ordering::Relaxed);
                let spawned = std::thread::Builder::new().name("link-conn".into()).spawn(move || {
                    let from = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    if let Err(e) = serve(stream, &conn) {
                        log::info!("link: connection from {} ended: {}", from, e);
                    }
                });
                if spawned.is_err() {
                    shared.strangers.fetch_sub(1, Ordering::Relaxed);
                }
            }
        })
        .map_err(|e| e.to_string())?;
    log::info!("link: listening on port {}", port);
    Ok(Listening { port, _announcement: announcement })
}

/// Kova.app's listener. `None` inside until the app allowed it (`start_app`):
/// a host linking the library never listens.
static APP: Mutex<Option<AppLink>> = Mutex::new(None);

struct AppLink {
    listening: Option<Listening>,
}

/// Called once by Kova.app at launch: listen if this Mac has links.
pub fn start_app() {
    *APP.lock().unwrap_or_else(|e| e.into_inner()) = Some(AppLink { listening: None });
    if let Err(e) = reload_app() {
        log::error!("link: {}", e);
    }
}

/// Start listening if an invite or a link now calls for it. Answers with the port.
pub fn reload_app() -> Result<Value, String> {
    let mut app = APP.lock().unwrap_or_else(|e| e.into_inner());
    let app = app.as_mut().ok_or("this Kova does not take links")?;
    let store = Store::default_dir();
    if app.listening.is_none() && store.wants_listener() {
        app.listening = Some(listen(store, Arc::new(|| Some(crate::ipc::socket_path())), true)?);
    }
    Ok(json!({ "port": app.listening.as_ref().map(|l| l.port) }))
}

fn serve(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    let hello = greet(stream, shared);
    shared.strangers.fetch_sub(1, Ordering::Relaxed);
    let (peer, request, tx, rx) = match hello? {
        Some(h) => h,
        None => return Ok(()),
    };
    let op = request.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "ipc" => {
            log::info!("link: {} opened the socket", peer.name);
            serve_ipc(tx, rx, (shared.socket)())
        }
        "run" => {
            let command = request.get("command").and_then(Value::as_str).unwrap_or("");
            log::info!("link: {} runs: {}", peer.name, command);
            serve_run(tx, rx, command)
        }
        _ => refuse(tx, rx, &format!("this Kova does not know the request '{}': update it", op)),
    }
}

type Hello = (Peer, Value, Sender, Receiver);

/// Handshake and first frame, both under the time limit. `None` when the
/// request was a small one, answered here.
fn greet(stream: TcpStream, shared: &Shared) -> std::io::Result<Option<Hello>> {
    use std::io::{Error, ErrorKind};
    stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    keep_alive(&stream);
    let me = shared.store.identity().map_err(Error::other)?;
    let mut secret = None;
    let (mode, caller, mut tx, mut rx) = wire::answer(stream, &me, |mode, key| match mode {
        Mode::Pair => {
            secret = Some(shared.store.invite().ok_or("no invite is waiting")?);
            Ok(secret.as_ref().map(|i| i.secret))
        }
        Mode::Link => known(&shared.store, key).map(|_| None),
    })?;
    // This frame opens only with the caller's private key (and the invite).
    let request: Value = match rx.recv()? {
        (kind::REQUEST, body) => serde_json::from_slice(body)?,
        _ => return Err(Error::new(ErrorKind::InvalidData, "expected a request")),
    };
    if let (Mode::Pair, Some(invite)) = (mode, secret) {
        if !shared.store.take_invite(&invite.secret) {
            refuse(tx, rx, "this invite was already used")?;
            return Ok(None);
        }
        let announced = request.get("name").and_then(Value::as_str).unwrap_or("mac");
        let name = shared.store.add_peer(invite.name.as_deref().unwrap_or(announced), caller, None).map_err(Error::other)?;
        log::info!("link: paired with {}", name);
        tx.send_json(kind::OK, &json!({ "name": computer_name(), "you": name }))?;
        linger(tx, rx);
        return Ok(None);
    }
    let peer = known(&shared.store, &caller).map_err(Error::other)?;
    if request.get("op").and_then(Value::as_str) == Some("ping") {
        tx.send_json(kind::OK, &json!({ "name": computer_name(), "version": env!("CARGO_PKG_VERSION") }))?;
        linger(tx, rx);
        return Ok(None);
    }
    rx.set_timeout(None)?;
    Ok(Some((peer, request, tx, rx)))
}

fn known(store: &Store, key: &Key) -> Result<Peer, String> {
    store.peers()?.into_iter().find(|p| p.key == *key).ok_or_else(|| "a Mac that is not linked".to_string())
}

fn refuse(mut tx: Sender, rx: Receiver, why: &str) -> std::io::Result<()> {
    tx.send(kind::REFUSED, why.as_bytes())?;
    linger(tx, rx);
    Ok(())
}

/// End a connection without losing the last frame: closing while the other
/// side still sends would reset it.
fn linger(tx: Sender, mut rx: Receiver) {
    tx.finish();
    let _ = rx.set_timeout(Some(HELLO_TIMEOUT));
    while rx.recv().is_ok() {}
}

/// Notice a Mac that vanished (cable pulled, lid closed) while nothing is sent.
fn keep_alive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let set = |level, name, value: libc::c_int| unsafe {
        libc::setsockopt(stream.as_raw_fd(), level, name, &value as *const _ as *const libc::c_void, 4);
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPALIVE, 30);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
}

/// Copy `from` into frames until it ends or the link breaks.
pub fn pump(mut from: impl Read, tx: &Mutex<Sender>, kind: u8) {
    let mut buf = vec![0u8; MAX_BODY];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if tx.lock().unwrap_or_else(|e| e.into_inner()).send(kind, &buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn finish(tx: &Mutex<Sender>, code: i32) {
    let mut tx = tx.lock().unwrap_or_else(|e| e.into_inner());
    let _ = tx.send(kind::EXIT, &code.to_be_bytes());
    tx.finish();
}

fn serve_ipc(tx: Sender, mut rx: Receiver, socket: Option<PathBuf>) -> std::io::Result<()> {
    let stream = match socket.ok_or("no Kova is running".to_string()).and_then(|p| UnixStream::connect(p).map_err(|e| e.to_string())) {
        Ok(s) => s,
        Err(e) => return refuse(tx, rx, &format!("cannot reach the Kova of that Mac: {}", e)),
    };
    let mut to_kova = stream.try_clone()?;
    let from_kova = stream.try_clone()?;
    std::thread::spawn(move || {
        let tx = Mutex::new(tx);
        pump(from_kova, &tx, kind::STDOUT);
        finish(&tx, 0);
    });
    loop {
        match rx.recv() {
            Ok((kind::STDIN, body)) => {
                if to_kova.write_all(body).is_err() {
                    break;
                }
            }
            Ok((kind::STDIN_END, _)) => {
                let _ = to_kova.shutdown(std::net::Shutdown::Write);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    // The caller is gone: end the stream a `subscribe` would keep open.
    let _ = stream.shutdown(std::net::Shutdown::Both);
    Ok(())
}

fn serve_run(tx: Sender, mut rx: Receiver, command: &str) -> std::io::Result<()> {
    if command.trim().is_empty() {
        return refuse(tx, rx, "no command to run");
    }
    let shell = std::env::var("SHELL").ok().filter(|s| s.starts_with('/')).unwrap_or_else(|| "/bin/zsh".into());
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let mut cmd = Command::new(shell);
    cmd.arg("-c").arg(command).current_dir(home).process_group(0);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // `kova link serve` may itself run in an agent's pane.
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n == "CLAUDECODE" || n.starts_with("CLAUDE_CODE_") || n.starts_with("KOVA_") {
            cmd.env_remove(&name);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return refuse(tx, rx, &format!("cannot run the command: {}", e)),
    };
    let (mut stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    // The process group to stop if the caller leaves; `None` once it ended.
    let group = Arc::new(Mutex::new(Some(child.id() as i32)));
    let ended = group.clone();
    std::thread::spawn(move || {
        let tx = Arc::new(Mutex::new(tx));
        let err_tx = tx.clone();
        let errors = std::thread::spawn(move || pump(stderr, &err_tx, kind::STDERR));
        pump(stdout, &tx, kind::STDOUT);
        let _ = errors.join();
        let code = match child.wait() {
            Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
            Err(_) => 1,
        };
        *ended.lock().unwrap_or_else(|e| e.into_inner()) = None;
        finish(&tx, code);
    });
    loop {
        match rx.recv() {
            Ok((kind::STDIN, body)) => {
                // A command that stopped reading (`head`) is not an error.
                if stdin.as_mut().is_some_and(|s| s.write_all(body).is_err()) {
                    stdin = None;
                }
            }
            Ok((kind::STDIN_END, _)) => stdin = None,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    drop(stdin);
    if let Some(pid) = *group.lock().unwrap_or_else(|e| e.into_inner()) {
        log::info!("link: the caller left, stopping its command");
        unsafe { libc::kill(-pid, libc::SIGTERM) };
    }
    Ok(())
}

/// The name this Mac announces when pairing.
pub fn computer_name() -> String {
    let out = Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output();
    clean_name(&out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default())
}
