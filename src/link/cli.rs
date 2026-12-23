//! `kova link …`.

use super::store::{INVITE_TTL_SECS, Store};
use super::{client, server};
use serde_json::json;
use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;

pub const USAGE: &str = "\
usage: kova link invite [--as NAME]           let another Mac link to this one; prints and copies the line to run there
       kova link join <invite> [--as NAME] [--addr HOST[:PORT]]
       kova link list [--json]                the linked Macs, and how each is reached now
       kova link run <mac> <command…>         run a command there: input, outputs and exit code, as ssh
       kova link ipc <mac> ['<json>']         that Mac's Kova socket: the JSON given, or stdin line by line
       kova link forget <mac>
       kova link serve                        listen from this terminal, when Kova.app is not running or is older

Two Macs on the same cable or Wi-Fi find each other by themselves; a cable is preferred. Everything
is encrypted between their two keys. A linked Mac can run any command on the other one.
--as names the other Mac here; --addr is for a Mac Bonjour cannot see (a VPN).
Copy files with rsync:  rsync -a -e 'kova link run' <mac>:Documents/ ~/Documents/";

/// Splits the flags out of the leading words. Only used by the subcommands
/// whose words are ours: a command to run keeps its own flags.
fn flags(args: &[String], allowed: &[&str]) -> Result<(Vec<String>, std::collections::HashMap<String, String>), String> {
    let (mut words, mut found) = (Vec::new(), std::collections::HashMap::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if !a.starts_with("--") {
            words.push(a.clone());
        } else if !allowed.contains(&a.as_str()) {
            return Err(format!("unknown flag {}\n\n{}", a, USAGE));
        } else if a == "--json" {
            found.insert(a.clone(), String::new());
        } else {
            found.insert(a.clone(), it.next().cloned().ok_or_else(|| format!("{} needs a value", a))?);
        }
    }
    Ok((words, found))
}

/// The Mac and the command line of `kova link run`. The words are joined with
/// spaces and read by the shell there, as ssh does: rsync counts on it.
fn run_target(args: &[String]) -> Result<(String, String), String> {
    let (mac, rest) = args.split_first().ok_or("run which command, on which Mac? kova link run <mac> <command…>")?;
    if mac == "-l" || mac.contains('@') {
        return Err("a link has no user name: write <mac>:path, not user@<mac>:path".into());
    }
    if mac.starts_with('-') {
        return Err(format!("unknown flag {}", mac));
    }
    let rest = if rest.first().is_some_and(|w| w == "--") { &rest[1..] } else { rest };
    if rest.is_empty() {
        return Err("no command given: kova link run <mac> <command…>".into());
    }
    Ok((mac.clone(), rest.join(" ")))
}

pub fn run(args: &[String]) -> i32 {
    let help = args.first().is_none_or(|a| a == "-h" || a == "--help" || a == "help");
    if help {
        println!("{}", USAGE);
        return if args.is_empty() { 1 } else { 0 };
    }
    match dispatch(&args[0], &args[1..], &Store::default_dir()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("kova link: {}", e);
            // Out of the range commands use, as ssh does.
            255
        }
    }
}

fn dispatch(sub: &str, args: &[String], store: &Store) -> Result<i32, String> {
    match sub {
        "invite" => {
            let (words, f) = flags(args, &["--as"])?;
            if !words.is_empty() {
                return Err("invite takes no word; to name the other Mac: --as NAME".into());
            }
            let token = store.new_invite(f.get("--as").cloned())?;
            let line = format!("kova link join {}", token);
            println!("On the other Mac, within {} minutes:\n\n  {}\n", INVITE_TTL_SECS / 60, line);
            // Too long to retype: a shared clipboard carries it to the other Mac.
            if to_clipboard(&line) {
                println!("Copied to the clipboard.");
            }
            if let Err(e) = tell_app() {
                eprintln!("The running Kova cannot take the call ({}). Run `kova link serve` here, or restart Kova.", e);
            }
            Ok(0)
        }
        "join" => {
            let (words, f) = flags(args, &["--as", "--addr"])?;
            let [token] = words.as_slice() else { return Err("usage: kova link join <invite> [--as NAME]".into()) };
            let (theirs, mine) = client::join(store, token, f.get("--as").map(String::as_str), f.get("--addr").cloned())?;
            println!("Linked. The other Mac is '{}' here, and this one is '{}' there.", theirs, mine);
            println!("Try: kova link run {} hostname", theirs);
            // So the other Mac can call this one too.
            if tell_app().is_err() {
                eprintln!("'{}' can call this Mac once its Kova is restarted, or while `kova link serve` runs.", theirs);
            }
            Ok(0)
        }
        "list" => {
            let (_, f) = flags(args, &["--json"])?;
            list(store, f.contains_key("--json"))
        }
        "run" => {
            let (mac, command) = run_target(args)?;
            let (call, _) = client::dial(store, &store.peer(&mac)?, &json!({ "op": "run", "command": command }))?;
            stdio(call, Descriptor::new(0))
        }
        "ipc" => {
            let (mac, line) = match args {
                [mac] => (mac, None),
                [mac, line] => (mac, Some(line)),
                _ => return Err("usage: kova link ipc <mac> ['<json>']".into()),
            };
            let (call, _) = client::dial(store, &store.peer(mac)?, &json!({ "op": "ipc" }))?;
            match line {
                Some(l) => stdio(call, Cursor::new(format!("{}\n", l).into_bytes())),
                None => stdio(call, Descriptor::new(0)),
            }
        }
        "forget" => {
            let [mac] = args else { return Err("usage: kova link forget <mac>".into()) };
            store.forget(mac)?;
            println!("'{}' can no longer call this Mac. Run `kova link forget` there too.", mac);
            Ok(0)
        }
        "serve" => {
            let socket = Arc::new(|| crate::ask::discover_socket().map(Into::into));
            let listening = server::listen(store.clone(), socket, true)?;
            eprintln!("Listening on port {} until Ctrl-C.", listening.port);
            loop {
                std::thread::park();
            }
        }
        other => Err(format!("unknown subcommand '{}'\n\n{}", other, USAGE)),
    }
}

fn list(store: &Store, as_json: bool) -> Result<i32, String> {
    // All at once: an absent Mac takes seconds to give up on.
    let calls: Vec<_> = store
        .peers()?
        .into_iter()
        .map(|p| {
            let store = store.clone();
            std::thread::spawn(move || {
                let state = client::ping(&store, &p);
                (p, state)
            })
        })
        .collect();
    let results: Vec<_> = calls.into_iter().filter_map(|c| c.join().ok()).collect();
    if as_json {
        let rows: Vec<_> = results
            .iter()
            .map(|(p, s)| match s {
                Ok((info, route)) => json!({ "name": p.name, "reachable": true, "version": info["version"],
                    "interface": route.interface, "wifi": route.wifi, "address": route.remote.to_string() }),
                Err(e) => json!({ "name": p.name, "reachable": false, "error": e }),
            })
            .collect();
        println!("{}", json!(rows));
        return Ok(0);
    }
    if results.is_empty() {
        println!("No linked Mac. Run `kova link invite` on one of the two.");
    }
    for (p, s) in &results {
        match s {
            Ok((info, route)) => println!("{}\treachable through {}, kova {}", p.name, route, info["version"].as_str().unwrap_or("?")),
            Err(e) => println!("{}\tabsent: {}", p.name, e),
        }
    }
    Ok(0)
}

fn to_clipboard(text: &str) -> bool {
    let child = std::process::Command::new("/usr/bin/pbcopy").stdin(std::process::Stdio::piped()).spawn();
    let Ok(mut child) = child else { return false };
    let written = child.stdin.take().is_some_and(|mut pipe| pipe.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

/// Have the running Kova start listening.
fn tell_app() -> Result<(), String> {
    let socket = crate::ask::discover_socket().ok_or("no Kova is running")?;
    crate::ask::one_shot(Some(socket), None, json!({ "cmd": "link-reload" }))
        .map(|_| ())
        .map_err(|e| e.trim_start_matches("kova ask: ").to_string())
}

/// One of our standard descriptors, unbuffered (`Stdout` holds back what
/// follows the last newline). rsync hands its transport non-blocking ones, and
/// shares them: the flag is not ours to clear, so wait instead.
struct Descriptor(ManuallyDrop<File>);

impl Descriptor {
    fn new(fd: i32) -> Descriptor {
        Descriptor(ManuallyDrop::new(unsafe { File::from_raw_fd(fd) }))
    }

    fn retry<T>(&mut self, events: i16, mut op: impl FnMut(&mut File) -> std::io::Result<T>) -> std::io::Result<T> {
        loop {
            match op(&mut self.0) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let mut fd = libc::pollfd { fd: self.0.as_raw_fd(), events, revents: 0 };
                    unsafe { libc::poll(&mut fd, 1, -1) };
                }
                done => return done,
            }
        }
    }
}

impl Read for Descriptor {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.retry(libc::POLLIN, |f| f.read(buf))
    }
}

impl Write for Descriptor {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.retry(libc::POLLOUT, |f| f.write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn stdio(call: client::Call, input: impl Read + Send + 'static) -> Result<i32, String> {
    call.stream(input, &mut Descriptor::new(1), &mut Descriptor::new(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn run_keeps_the_commands_own_flags() {
        let t = run_target(&words(&["old", "rsync", "--server", "-a", ".", "x"])).unwrap();
        assert_eq!(t, ("old".into(), "rsync --server -a . x".into()));
        assert_eq!(run_target(&words(&["old", "--", "ls", "-l"])).unwrap().1, "ls -l");
        assert!(run_target(&words(&["-l", "me", "old", "rsync"])).unwrap_err().contains("no user name"));
        assert!(run_target(&words(&["old"])).is_err());
        assert!(run_target(&[]).is_err());
    }

    #[test]
    fn flags_are_told_from_words() {
        let (w, f) = flags(&words(&["tok", "--as", "old"]), &["--as"]).unwrap();
        assert_eq!((w, f["--as"].as_str()), (words(&["tok"]), "old"));
        assert!(flags(&words(&["--as"]), &["--as"]).is_err());
        assert!(flags(&words(&["--nope"]), &["--as"]).is_err());
    }

    #[test]
    fn non_blocking_descriptors_are_waited_for() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let sent: Vec<u8> = (0..2_000_000u32).map(|i| (i % 251) as u8).collect();
        let expected = sent.clone();
        let other = std::thread::spawn(move || {
            let mut theirs = theirs;
            // Late on purpose: the writer finds the buffer full, the reader finds it empty.
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut got = vec![0; expected.len()];
            theirs.read_exact(&mut got).unwrap();
            assert!(got == expected);
            std::thread::sleep(std::time::Duration::from_millis(50));
            theirs.write_all(b"done").unwrap();
        });
        let mut d = Descriptor::new(ours.as_raw_fd());
        d.write_all(&sent).unwrap();
        let mut answer = [0; 4];
        d.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"done");
        other.join().unwrap();
    }
}
