//! The encrypted stream between two Macs: a Noise handshake, then frames of
//! one type byte and up to `MAX_BODY` bytes.
//!
//! The caller already knows the key of the Mac it dials (from the invite, then
//! from its peer list), so the `IK` pattern authenticates both ends in one
//! round trip. Pairing adds the invite's secret (`psk2`): without it, nobody
//! can be added.

use super::store::{Identity, Key};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;

const MAGIC: &[u8; 4] = b"KVL1";
const LINK_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const PAIR_PATTERN: &str = "Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";

/// Largest Noise message, its 16-byte tag included.
const MAX_MESSAGE: usize = 65535;
/// Largest frame body.
pub const MAX_BODY: usize = MAX_MESSAGE - 16 - 1;

/// What the first bytes announce. Bound into the handshake (`prologue`), so it
/// cannot be changed on the way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Pair,
    Link,
}

/// Frame types. The caller sends a `REQUEST`, then its input; the other side
/// answers `OK` or `REFUSED`, or streams output and ends on `EXIT`.
pub mod kind {
    pub const REQUEST: u8 = 1;
    pub const STDIN: u8 = 2;
    pub const STDIN_END: u8 = 3;
    pub const STDOUT: u8 = 4;
    pub const STDERR: u8 = 5;
    /// The exit code, 4 bytes big-endian.
    pub const EXIT: u8 = 6;
    pub const REFUSED: u8 = 7;
    pub const OK: u8 = 8;
}

fn noise(e: snow::Error) -> Error {
    Error::new(ErrorKind::InvalidData, format!("link: {}", e))
}

fn builder(pattern: &'static str, preamble: &[u8]) -> Result<Builder<'static>> {
    let params = pattern.parse().map_err(noise)?;
    // The preamble is one of two constants: give the builder its static copy.
    let prologue: &'static [u8] = if preamble[4] == b'P' { b"KVL1P" } else { b"KVL1L" };
    Builder::new(params).prologue(prologue).map_err(noise)
}

pub fn generate_keypair() -> std::result::Result<Identity, String> {
    let params = LINK_PATTERN.parse().map_err(|e: snow::Error| e.to_string())?;
    let pair = Builder::new(params).generate_keypair().map_err(|e| e.to_string())?;
    let key = |v: Vec<u8>| v.try_into().map_err(|_| "unexpected key length".to_string());
    Ok(Identity { private: key(pair.private)?, public: key(pair.public)? })
}

pub fn random_key() -> std::result::Result<Key, String> {
    let mut key = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut key)).map_err(|e| e.to_string())?;
    Ok(key)
}

fn write_message(stream: &mut impl Write, bytes: &[u8]) -> Result<()> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    stream.write_all(&out)
}

fn read_message(stream: &mut impl Read, buf: &mut Vec<u8>) -> Result<()> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len)?;
    buf.resize(u16::from_be_bytes(len) as usize, 0);
    stream.read_exact(buf)
}

pub struct Sender {
    stream: TcpStream,
    state: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    sealed: Vec<u8>,
}

pub struct Receiver {
    stream: std::io::BufReader<TcpStream>,
    state: Arc<StatelessTransportState>,
    nonce: u64,
    sealed: Vec<u8>,
    plain: Vec<u8>,
}

impl Sender {
    /// Send one frame; `body` holds at most `MAX_BODY` bytes.
    pub fn send(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        self.plain.clear();
        self.plain.push(kind);
        self.plain.extend_from_slice(body);
        self.sealed.resize(2 + self.plain.len() + 16, 0);
        let n = self.state.write_message(self.nonce, &self.plain, &mut self.sealed[2..]).map_err(noise)?;
        self.nonce += 1;
        self.sealed[..2].copy_from_slice(&(n as u16).to_be_bytes());
        self.stream.write_all(&self.sealed[..2 + n])
    }

    pub fn send_json(&mut self, kind: u8, value: &serde_json::Value) -> Result<()> {
        let bytes = value.to_string().into_bytes();
        if bytes.len() > MAX_BODY {
            return Err(Error::new(ErrorKind::InvalidInput, "the command line is too long for a link"));
        }
        self.send(kind, &bytes)
    }

    /// Nothing more will be sent; what was sent still arrives.
    pub fn finish(&self) {
        let _ = self.stream.shutdown(Shutdown::Write);
    }
}

impl Receiver {
    /// The next frame. An error of kind `UnexpectedEof` is the other side gone.
    pub fn recv(&mut self) -> Result<(u8, &[u8])> {
        read_message(&mut self.stream, &mut self.sealed)?;
        self.plain.resize(self.sealed.len(), 0);
        let n = self.state.read_message(self.nonce, &self.sealed, &mut self.plain).map_err(noise)?;
        self.nonce += 1;
        if n == 0 {
            return Err(Error::new(ErrorKind::InvalidData, "link: empty frame"));
        }
        Ok((self.plain[0], &self.plain[1..n]))
    }

    pub fn set_timeout(&self, t: Option<std::time::Duration>) -> Result<()> {
        self.stream.get_ref().set_read_timeout(t)
    }
}

fn split(stream: TcpStream, hs: HandshakeState) -> Result<(Sender, Receiver)> {
    let state = Arc::new(hs.into_stateless_transport_mode().map_err(noise)?);
    let read_half = stream.try_clone()?;
    Ok((
        Sender { stream, state: state.clone(), nonce: 0, plain: Vec::new(), sealed: Vec::new() },
        Receiver {
            stream: std::io::BufReader::with_capacity(MAX_MESSAGE + 2, read_half),
            state,
            nonce: 0,
            sealed: Vec::new(),
            plain: Vec::new(),
        },
    ))
}

/// Dial side of the handshake: `secret` is the invite's, when pairing.
pub fn call(mut stream: TcpStream, me: &Identity, them: &Key, secret: Option<&Key>) -> Result<(Sender, Receiver)> {
    let mut preamble = [0u8; 5];
    preamble[..4].copy_from_slice(MAGIC);
    preamble[4] = if secret.is_some() { b'P' } else { b'L' };
    let pattern = if secret.is_some() { PAIR_PATTERN } else { LINK_PATTERN };
    let mut b = builder(pattern, &preamble)?.local_private_key(&me.private).map_err(noise)?.remote_public_key(them).map_err(noise)?;
    if let Some(s) = secret {
        b = b.psk(2, s).map_err(noise)?;
    }
    let mut hs = b.build_initiator().map_err(noise)?;
    let mut buf = vec![0u8; MAX_MESSAGE];
    let n = hs.write_message(&[], &mut buf).map_err(noise)?;
    stream.write_all(&preamble)?;
    write_message(&mut stream, &buf[..n])?;
    let mut reply = Vec::new();
    read_message(&mut stream, &mut reply)?;
    hs.read_message(&reply, &mut buf).map_err(noise)?;
    split(stream, hs)
}

/// Listening side: read what the caller announces and who it is. `admit` gets
/// both and says whether to go on, with the invite's secret when pairing. A
/// caller not admitted gets no answer at all.
///
/// The caller is proven to hold its key only once a frame of its own opens:
/// act on nothing before the first `recv`.
pub fn answer(
    mut stream: TcpStream,
    me: &Identity,
    admit: impl FnOnce(Mode, &Key) -> std::result::Result<Option<Key>, String>,
) -> Result<(Mode, Key, Sender, Receiver)> {
    let refuse = |why: String| Error::new(ErrorKind::PermissionDenied, why);
    let mut preamble = [0u8; 5];
    stream.read_exact(&mut preamble)?;
    let mode = match (&preamble[..4] == MAGIC, preamble[4]) {
        (true, b'P') => Mode::Pair,
        (true, b'L') => Mode::Link,
        _ => return Err(refuse("not a Kova link".into())),
    };
    let pattern = if mode == Mode::Pair { PAIR_PATTERN } else { LINK_PATTERN };
    let mut b = builder(pattern, &preamble)?.local_private_key(&me.private).map_err(noise)?;
    if mode == Mode::Pair {
        // The real secret is set below, once the caller is admitted.
        b = b.psk(2, &[0u8; 32]).map_err(noise)?;
    }
    let mut hs = b.build_responder().map_err(noise)?;
    let mut message = Vec::new();
    read_message(&mut stream, &mut message)?;
    let mut buf = vec![0u8; MAX_MESSAGE];
    hs.read_message(&message, &mut buf).map_err(noise)?;
    let caller: Key = hs
        .get_remote_static()
        .and_then(|k| k.try_into().ok())
        .ok_or_else(|| refuse("the caller gave no key".into()))?;
    if let Some(secret) = admit(mode, &caller).map_err(refuse)? {
        hs.set_psk(2, &secret).map_err(noise)?;
    }
    let n = hs.write_message(&[], &mut buf).map_err(noise)?;
    write_message(&mut stream, &buf[..n])?;
    let (tx, rx) = split(stream, hs)?;
    Ok((mode, caller, tx, rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair_of_streams() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    #[test]
    fn both_ends_learn_who_the_other_is_and_large_frames_pass() {
        let (alice, bob) = (generate_keypair().unwrap(), generate_keypair().unwrap());
        let (a, b) = pair_of_streams();
        let (alice_key, bob_key) = (alice.public, bob.public);
        let server = std::thread::spawn(move || {
            let (mode, caller, mut tx, mut rx) = answer(b, &bob, |_, _| Ok(None)).unwrap();
            assert_eq!((mode, caller), (Mode::Link, alice_key));
            let (kind, body) = rx.recv().unwrap();
            assert_eq!((kind, body.len()), (kind::STDIN, MAX_BODY));
            let echo = body.to_vec();
            tx.send(kind::STDOUT, &echo).unwrap();
        });
        let (mut tx, mut rx) = call(a, &alice, &bob_key, None).unwrap();
        let body: Vec<u8> = (0..MAX_BODY).map(|i| i as u8).collect();
        tx.send(kind::STDIN, &body).unwrap();
        assert_eq!(rx.recv().unwrap(), (kind::STDOUT, &body[..]));
        server.join().unwrap();
    }

    #[test]
    fn a_wrong_secret_or_another_macs_key_does_not_open() {
        let (alice, bob, eve) = (generate_keypair().unwrap(), generate_keypair().unwrap(), generate_keypair().unwrap());
        let (a, b) = pair_of_streams();
        let bob2 = bob.clone();
        let server = std::thread::spawn(move || answer(b, &bob2, |_, _| Ok(Some([9; 32]))).map(|_| ()));
        assert!(call(a, &alice, &bob.public, Some(&[8; 32])).is_err());
        let _ = server.join().unwrap();

        let (a, b) = pair_of_streams();
        let server = std::thread::spawn(move || answer(b, &eve, |_, _| Ok(None)).map(|_| ()));
        assert!(call(a, &alice, &bob.public, None).is_err());
        assert!(server.join().unwrap().is_err());
    }
}
