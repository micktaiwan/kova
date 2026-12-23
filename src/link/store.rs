//! What a Mac remembers of its links: its own key pair, the Macs it is linked
//! to, and the invite waiting to be used. All of it in `~/.config/kova/link`,
//! owner-only, and read again at each connection, so the app and the command
//! line never hold two versions.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How long an invite can be used.
pub const INVITE_TTL_SECS: u64 = 15 * 60;

const TOKEN_PREFIX: &str = "kova1.";

/// Serializes the read-modify-write of the files within this process.
static WRITE: Mutex<()> = Mutex::new(());

pub type Key = [u8; 32];

#[derive(Clone, Serialize, Deserialize)]
pub struct Identity {
    #[serde(with = "key_text")]
    pub private: Key,
    #[serde(with = "key_text")]
    pub public: Key,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Peer {
    pub name: String,
    #[serde(with = "key_text")]
    pub key: Key,
    /// A fixed `host:port`, for a Mac Bonjour cannot see (a VPN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Invite {
    #[serde(with = "key_text")]
    pub secret: Key,
    pub expires: u64,
    /// The name to give the Mac that uses it, instead of the one it announces.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// `~/.config/kova/link`, or `KOVA_LINK_DIR` (a test instance).
    pub fn default_dir() -> Store {
        let dir = std::env::var_os("KOVA_LINK_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".config/kova/link")
        });
        Store { dir }
    }

    #[cfg(test)]
    pub fn at(dir: PathBuf) -> Store {
        Store { dir }
    }

    /// This Mac's key pair, made on first use.
    pub fn identity(&self) -> Result<Identity, String> {
        let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = self.read::<Identity>("identity.json")? {
            return Ok(id);
        }
        let pair = super::wire::generate_keypair()?;
        self.write("identity.json", &pair)?;
        Ok(pair)
    }

    pub fn peers(&self) -> Result<Vec<Peer>, String> {
        Ok(self.read("peers.json")?.unwrap_or_default())
    }

    pub fn peer(&self, name: &str) -> Result<Peer, String> {
        let peers = self.peers()?;
        if let Some(p) = peers.iter().find(|p| p.name == name) {
            return Ok(p.clone());
        }
        let known: Vec<&str> = peers.iter().map(|p| p.name.as_str()).collect();
        Err(if known.is_empty() {
            "no linked Mac yet: run `kova link invite` on the other one".to_string()
        } else {
            format!("no linked Mac named '{}' (linked: {})", name, known.join(", "))
        })
    }

    /// Remember a Mac and return the name it got. A key already known keeps a
    /// single entry; a name taken by another key gets a number.
    pub fn add_peer(&self, name: &str, key: Key, addr: Option<String>) -> Result<String, String> {
        let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
        let mut peers = self.peers()?;
        peers.retain(|p| p.key != key);
        let base = clean_name(name);
        let mut name = base.clone();
        let mut n = 2;
        while peers.iter().any(|p| p.name == name) {
            name = format!("{}-{}", base, n);
            n += 1;
        }
        peers.push(Peer { name: name.clone(), key, addr });
        self.write("peers.json", &peers)?;
        Ok(name)
    }

    pub fn forget(&self, name: &str) -> Result<(), String> {
        self.peer(name)?;
        let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
        let mut peers = self.peers()?;
        peers.retain(|p| p.name != name);
        self.write("peers.json", &peers)
    }

    /// Make an invite, replacing the one before, and return its token.
    pub fn new_invite(&self, name: Option<String>) -> Result<String, String> {
        let public = self.identity()?.public;
        let secret = super::wire::random_key()?;
        let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
        self.write("invite.json", &Invite { secret, expires: now() + INVITE_TTL_SECS, name })?;
        Ok(encode_token(&public, &secret))
    }

    /// The invite waiting, unless it expired.
    pub fn invite(&self) -> Option<Invite> {
        self.read::<Invite>("invite.json").ok().flatten().filter(|i| i.expires > now())
    }

    /// Use up the invite holding `secret`. False when another Mac used it first.
    pub fn take_invite(&self, secret: &Key) -> bool {
        let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
        match self.invite() {
            Some(i) if i.secret == *secret => std::fs::remove_file(self.dir.join("invite.json")).is_ok(),
            _ => false,
        }
    }

    /// Listening makes sense only with someone to answer.
    pub fn wants_listener(&self) -> bool {
        self.invite().is_some() || self.peers().is_ok_and(|p| !p.is_empty())
    }

    fn read<T: for<'a> Deserialize<'a>>(&self, file: &str) -> Result<Option<T>, String> {
        let path = self.dir.join(file);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{}: {}", path.display(), e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {}", path.display(), e)),
        }
    }

    fn write<T: Serialize>(&self, file: &str, value: &T) -> Result<(), String> {
        let path = self.dir.join(file);
        write_private(&self.dir, &path, &serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{}: {}", path.display(), e))
    }
}

/// Replace `path` in one step; the file is owner-only from its creation.
fn write_private(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The Bonjour instance name of a key: public, and unchanged when the Mac is
/// renamed.
pub fn instance_name(public: &Key) -> String {
    Sha256::digest(public).iter().take(8).map(|b| format!("{:02x}", b)).collect()
}

/// A name that can be typed in a shell and used as an rsync host: lowercase
/// ASCII letters, digits and dashes.
pub fn clean_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars().take(200) {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(40);
    let out = out.trim_end_matches('-');
    if out.is_empty() { "mac".to_string() } else { out.to_string() }
}

pub fn encode_token(public: &Key, secret: &Key) -> String {
    let mut bytes = public.to_vec();
    bytes.extend_from_slice(secret);
    format!("{}{}", TOKEN_PREFIX, encode64(&bytes))
}

/// The inviting Mac's public key and the invite's secret.
pub fn decode_token(token: &str) -> Result<(Key, Key), String> {
    let bad = || "this is not a whole invite: copy the `kova1.…` word printed by `kova link invite`".to_string();
    let bytes = token.trim().strip_prefix(TOKEN_PREFIX).and_then(decode64).ok_or_else(bad)?;
    if bytes.len() != 64 {
        return Err(bad());
    }
    let (mut public, mut secret) = ([0u8; 32], [0u8; 32]);
    public.copy_from_slice(&bytes[..32]);
    secret.copy_from_slice(&bytes[32..]);
    Ok((public, secret))
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Unpadded base64url: one word for a double-click and for the shell.
fn encode64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

fn decode64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for chunk in text.as_bytes().chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= (ALPHABET.iter().position(|a| a == c)? as u32) << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..chunk.len()]);
    }
    Some(out)
}

mod key_text {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(key: &super::Key, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::encode64(key))
    }

    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<super::Key, D::Error> {
        let text = String::deserialize(d)?;
        super::decode64(&text).and_then(|b| b.try_into().ok()).ok_or_else(|| D::Error::custom("not a 32-byte key"))
    }
}

#[cfg(test)]
pub fn temp_store(tag: &str) -> Store {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("kova-link-test-{}-{}-{}", std::process::id(), tag, n));
    let _ = std::fs::remove_dir_all(&dir);
    Store::at(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_survives_the_trip_and_a_cut_one_is_refused() {
        let public: Key = std::array::from_fn(|i| i as u8 * 7);
        let secret: Key = std::array::from_fn(|i| 255 - i as u8);
        let token = encode_token(&public, &secret);
        assert_eq!(decode_token(&format!(" {}\n", token)).unwrap(), (public, secret));
        assert!(decode_token(&token[..token.len() - 3]).is_err());
        assert!(decode_token("hello").is_err());
    }

    #[test]
    fn base64_of_every_tail_length() {
        for len in 0..9 {
            let bytes: Vec<u8> = (0..len).map(|i| 200 + i as u8).collect();
            assert_eq!(decode64(&encode64(&bytes)).unwrap(), bytes);
        }
        assert_eq!(encode64(b"any?>"), "YW55Pz4");
        assert!(decode64("a").is_none());
        assert!(decode64("ab+d").is_none());
    }

    #[test]
    fn names_are_shell_words() {
        assert_eq!(clean_name("Alex’s MacBook Pro"), "alex-s-macbook-pro");
        assert_eq!(clean_name("--rm -rf; $(x)"), "rm-rf-x");
        assert_eq!(clean_name("日本"), "mac");
    }

    #[test]
    fn peers_keep_one_entry_per_key_and_distinct_names() {
        let s = temp_store("peers");
        assert_eq!(s.add_peer("Studio", [1; 32], None).unwrap(), "studio");
        assert_eq!(s.add_peer("Studio", [2; 32], None).unwrap(), "studio-2");
        assert_eq!(s.add_peer("Old", [1; 32], None).unwrap(), "old");
        assert_eq!(s.peers().unwrap().len(), 2);
        s.forget("old").unwrap();
        assert!(s.peer("old").unwrap_err().contains("studio-2"));
    }

    #[test]
    fn an_invite_is_used_once_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let s = temp_store("invite");
        assert!(!s.wants_listener());
        let (public, secret) = decode_token(&s.new_invite(None).unwrap()).unwrap();
        assert_eq!(public, s.identity().unwrap().public);
        assert!(s.wants_listener());
        for f in ["identity.json", "invite.json"] {
            assert_eq!(std::fs::metadata(s.dir.join(f)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!s.take_invite(&[0; 32]));
        assert!(s.take_invite(&secret));
        assert!(!s.take_invite(&secret));
        assert!(s.invite().is_none());
    }

    #[test]
    fn an_expired_invite_is_no_invite() {
        let s = temp_store("expired");
        s.write("invite.json", &Invite { secret: [1; 32], expires: now() - 1, name: None }).unwrap();
        assert!(s.invite().is_none());
        assert!(!s.take_invite(&[1; 32]));
    }
}
