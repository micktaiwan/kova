//! The calling side: join with an invite, then reach a linked Mac.

use super::discovery::{self, Route};
use super::server::{computer_name, pump};
use super::store::{Peer, Store, decode_token};
use super::wire::{self, Receiver, Sender, kind};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// An open, authenticated connection whose request was sent.
pub struct Call {
    tx: Sender,
    rx: Receiver,
}

/// Dial a linked Mac and say what is wanted.
pub fn dial(store: &Store, peer: &Peer, request: &Value) -> Result<(Call, Route), String> {
    let (stream, route) = discovery::connect(peer)?;
    Ok((open(store, peer, stream, request)?, route))
}

fn open(store: &Store, peer: &Peer, stream: TcpStream, request: &Value) -> Result<Call, String> {
    let me = store.identity()?;
    prepare(&stream)?;
    let (mut tx, rx) = wire::call(stream, &me, &peer.key, None)
        .map_err(|e| format!("'{}' does not recognize this Mac: link them again with `kova link invite` ({})", peer.name, e))?;
    tx.send_json(kind::REQUEST, request).map_err(|e| e.to_string())?;
    Ok(Call { tx, rx })
}

fn prepare(stream: &TcpStream) -> Result<(), String> {
    stream.set_nodelay(true).and_then(|_| stream.set_read_timeout(Some(HELLO_TIMEOUT))).map_err(|e| e.to_string())
}

/// Use an invite: each Mac ends up knowing the other. Returns the name given
/// to the other Mac here, and the one it gave to this Mac.
pub fn join(store: &Store, token: &str, name: Option<&str>, addr: Option<String>) -> Result<(String, String), String> {
    let (key, secret) = decode_token(token)?;
    if key == store.identity()?.public {
        return Err("this invite was made on this Mac: use it on the other one".into());
    }
    let target = Peer { name: "the inviting Mac".into(), key, addr };
    let (stream, _) = discovery::connect(&target)?;
    pair(store, stream, target, &secret, name)
}

fn pair(store: &Store, stream: TcpStream, target: Peer, secret: &super::store::Key, name: Option<&str>) -> Result<(String, String), String> {
    prepare(&stream)?;
    let refused = "the invite was refused: it is used once and lasts 15 minutes, make a new one";
    let (mut tx, mut rx) = wire::call(stream, &store.identity()?, &target.key, Some(secret)).map_err(|e| format!("{} ({})", refused, e))?;
    tx.send_json(kind::REQUEST, &json!({ "op": "pair", "name": computer_name() })).map_err(|e| e.to_string())?;
    let reply = reply(&mut rx)?;
    let text = |k: &str| reply.get(k).and_then(Value::as_str).unwrap_or("mac").to_string();
    let theirs = store.add_peer(name.unwrap_or(&text("name")), target.key, target.addr)?;
    Ok((theirs, text("you")))
}

fn reply(rx: &mut Receiver) -> Result<Value, String> {
    match rx.recv() {
        Ok((kind::OK, body)) => serde_json::from_slice(body).map_err(|e| e.to_string()),
        Ok((kind::REFUSED, why)) => Err(String::from_utf8_lossy(why).into_owned()),
        Ok(_) => Err("unexpected answer from the other Mac".into()),
        Err(e) => Err(format!("the other Mac hung up ({})", e)),
    }
}

/// Is it there, and which way did we reach it?
pub fn ping(store: &Store, peer: &Peer) -> Result<(Value, Route), String> {
    let (mut call, route) = dial(store, peer, &json!({ "op": "ping" }))?;
    Ok((reply(&mut call.rx)?, route))
}

impl Call {
    /// Send `input`, write what comes back, until the other side ends. Returns
    /// the exit code. The thread reading `input` may outlive this call: a
    /// terminal's stdin cannot be interrupted.
    pub fn stream(self, input: impl Read + Send + 'static, out: &mut impl Write, err: &mut impl Write) -> Result<i32, String> {
        let Call { tx, mut rx } = self;
        rx.set_timeout(None).map_err(|e| e.to_string())?;
        let tx = Arc::new(Mutex::new(tx));
        std::thread::spawn(move || {
            pump(input, &tx, kind::STDIN);
            let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(kind::STDIN_END, &[]);
        });
        loop {
            let (kind, body) = rx.recv().map_err(|e| format!("the link broke ({})", e))?;
            // A reader that left (`| head`) ends the command, as with ssh.
            let written = match kind {
                kind::STDOUT => out.write_all(body).and_then(|_| out.flush()),
                kind::STDERR => err.write_all(body).and_then(|_| err.flush()),
                kind::EXIT => return Ok(body.try_into().map(i32::from_be_bytes).unwrap_or(1)),
                kind::REFUSED => return Err(String::from_utf8_lossy(body).into_owned()),
                _ => Ok(()),
            };
            written.map_err(|e| e.to_string())?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::server::{Listening, SocketPath, listen};
    use super::super::store::temp_store;
    use super::*;
    use std::io::{BufRead, BufReader, Cursor};
    use std::os::unix::net::UnixListener;

    fn local(store: &Store, socket: SocketPath) -> Listening {
        listen(store.clone(), socket, false).unwrap()
    }

    fn to(port: u16) -> TcpStream {
        TcpStream::connect(("::1", port)).unwrap()
    }

    /// Two paired Macs, the first one listening.
    fn linked(socket: SocketPath) -> (Store, Store, Peer, Listening) {
        let (there, here) = (temp_store("there"), temp_store("here"));
        let token = there.new_invite(Some("Laptop".into())).unwrap();
        let l = local(&there, socket);
        let (key, secret) = decode_token(&token).unwrap();
        let target = Peer { name: "x".into(), key, addr: None };
        let names = pair(&here, to(l.port), target, &secret, Some("old")).unwrap();
        assert_eq!(names, ("old".into(), "laptop".into()));
        let peer = here.peer("old").unwrap();
        (there, here, peer, l)
    }

    fn run(here: &Store, peer: &Peer, port: u16, command: &str, input: Vec<u8>) -> (i32, Vec<u8>, Vec<u8>) {
        let call = open(here, peer, to(port), &json!({ "op": "run", "command": command })).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = call.stream(Cursor::new(input), &mut out, &mut err).unwrap();
        (code, out, err)
    }

    #[test]
    fn a_command_runs_there_with_its_input_outputs_and_exit_code() {
        let (_there, here, peer, l) = linked(Arc::new(|| None));
        let (code, out, err) = run(&here, &peer, l.port, "cat; echo oops >&2; exit 3", b"hello".to_vec());
        assert_eq!((code, &out[..], &err[..]), (3, &b"hello"[..], &b"oops\n"[..]));
        // Binary, both ways at once, far past a frame and the pipes' buffers.
        let big: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        let (code, out, _) = run(&here, &peer, l.port, "cat", big.clone());
        assert!(code == 0 && out == big);
        // A command that does not read its input still ends.
        assert_eq!(run(&here, &peer, l.port, "exit 0", big).0, 0);
    }

    #[test]
    fn the_command_stops_when_the_caller_leaves() {
        let (_there, here, peer, l) = linked(Arc::new(|| None));
        let mark = std::env::temp_dir().join(format!("kova-link-left-{}", std::process::id()));
        let command = format!("trap 'echo stopped > {}; exit' TERM; echo ready; while :; do sleep 0.1; done", mark.display());
        let mut call = open(&here, &peer, to(l.port), &json!({ "op": "run", "command": command })).unwrap();
        assert_eq!(call.rx.recv().unwrap(), (kind::STDOUT, &b"ready\n"[..]));
        drop(call);
        let stopped = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            mark.exists()
        });
        let _ = std::fs::remove_file(&mark);
        assert!(stopped);
    }

    #[test]
    fn the_socket_answers_through_the_link() {
        let path = std::env::temp_dir().join(format!("kova-link-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let kova = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (s, _) = kova.accept().unwrap();
            for line in BufReader::new(&s).lines() {
                writeln!(&s, "{{\"ok\":true,\"echo\":{}}}", line.unwrap()).unwrap();
            }
        });
        let served = path.clone();
        let (_there, here, peer, l) = linked(Arc::new(move || Some(served.clone())));
        let call = open(&here, &peer, to(l.port), &json!({ "op": "ipc" })).unwrap();
        let mut out = Vec::new();
        let code = call.stream(Cursor::new(b"{\"cmd\":\"a\"}\n{\"cmd\":\"b\"}\n".to_vec()), &mut out, &mut Vec::new()).unwrap();
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).unwrap(), "{\"ok\":true,\"echo\":{\"cmd\":\"a\"}}\n{\"ok\":true,\"echo\":{\"cmd\":\"b\"}}\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn no_running_kova_is_said() {
        let (_there, here, peer, l) = linked(Arc::new(|| None));
        let call = open(&here, &peer, to(l.port), &json!({ "op": "ipc" })).unwrap();
        let e = call.stream(Cursor::new(Vec::new()), &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert!(e.contains("no Kova is running"), "{}", e);
    }

    #[test]
    fn strangers_and_forgotten_macs_are_refused_and_an_invite_works_once() {
        let (there, here, peer, l) = linked(Arc::new(|| None));
        let ping = json!({ "op": "ping" });
        let mut call = open(&here, &peer, to(l.port), &ping).unwrap();
        assert!(reply(&mut call.rx).unwrap()["version"].is_string());

        let stranger = temp_store("stranger");
        assert!(open(&stranger, &peer, to(l.port), &ping).is_err());
        let used = pair(&stranger, to(l.port), peer.clone(), &[7; 32], None);
        assert!(used.unwrap_err().contains("make a new one"));

        there.new_invite(None).unwrap();
        assert!(pair(&stranger, to(l.port), peer.clone(), &[7; 32], None).is_err());
        assert_eq!(there.peers().unwrap().len(), 1);

        there.forget("laptop").unwrap();
        assert!(open(&here, &peer, to(l.port), &ping).is_err());
    }
}
