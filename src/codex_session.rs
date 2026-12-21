//! Detect Codex CLI conversations for pause and restore. Older clients hold
//! their own rollout open. With a shared app server, match the pane's terminal
//! title and the client's directory against the server's open conversations.
//! The process and file scans run on the shared agent scan thread.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};


/// How far up the process tree to look for the pane's shell.
const MAX_ANCESTRY_DEPTH: usize = 3;

/// Name `proc_name` reports for the CLI. Codex ships as a single binary, so
/// unlike Claude Code (a version-numbered file) the name is stable.
const PROCESS_NAME: &str = "codex";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    /// Latest persisted name, including `/rename`, absent until Codex names it.
    pub name: Option<String>,
}


/// Codex 0.153.4 appends name changes to `session_index.jsonl`. File order,
/// not `updated_at`, decides which name wins. Empty names clear an older name.
/// Keep only matching entries, discarding a match on a later rename.
fn read_session_names(mut reader: impl BufRead, keep: impl Fn(&str, &str) -> bool) -> HashMap<String, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        id: String,
        thread_name: String,
    }

    let mut names = HashMap::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // A concurrently appended, incomplete line must not hide earlier names.
        let Ok(entry) = serde_json::from_slice::<Entry>(&line) else { continue };
        let name = entry.thread_name.trim();
        if name.is_empty() || !keep(&entry.id, name) {
            names.remove(&entry.id);
        } else {
            names.insert(entry.id, name.to_string());
        }
    }
    names
}

/// `PROC_PIDFDVNODEPATHINFO` — not in the `libc` crate, from `sys/proc_info.h`.
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;


/// `struct proc_fileinfo`, likewise absent from `libc`. Only its size matters
/// here: it is the header `vnode_fdinfowithpath` puts before the path, so
/// getting it wrong would read the path at the wrong offset.
#[repr(C)]
#[derive(Default)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}

/// `struct vnode_fdinfowithpath` — what `PROC_PIDFDVNODEPATHINFO` fills in.
#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    vip: libc::vnode_info_path,
}

/// Parent PID of a live process.
fn parent_of(pid: u32) -> Option<u32> {
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let ret = libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            std::mem::size_of::<libc::proc_bsdinfo>() as i32,
        );
        if ret <= 0 {
            return None;
        }
        Some(info.pbi_ppid)
    }
}

/// Short process name, as `ps -o comm` shows it.
fn process_name(pid: u32) -> Option<String> {
    let mut buf = [0u8; 256];
    let ret = unsafe {
        libc::proc_name(pid as i32, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32)
    };
    if ret <= 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..ret as usize]).to_string())
}

/// Paths of the regular files a process holds open.
fn open_files(pid: u32) -> Vec<String> {
    let bytes = unsafe {
        libc::proc_pidinfo(pid as i32, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
    };
    if bytes <= 0 {
        return Vec::new();
    }
    let count = bytes as usize / std::mem::size_of::<libc::proc_fdinfo>();
    let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { std::mem::zeroed() }; count + 16];
    let size = (fds.len() * std::mem::size_of::<libc::proc_fdinfo>()) as i32;
    let got = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr() as *mut libc::c_void,
            size,
        )
    };
    if got <= 0 {
        return Vec::new();
    }
    let got = got as usize / std::mem::size_of::<libc::proc_fdinfo>();

    let mut paths = Vec::new();
    for fd in fds.iter().take(got) {
        if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
            continue;
        }
        let mut info: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            libc::proc_pidfdinfo(
                pid as i32,
                fd.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                &mut info as *mut _ as *mut libc::c_void,
                std::mem::size_of::<VnodeFdInfoWithPath>() as i32,
            )
        };
        if ret <= 0 {
            continue;
        }
        let raw = &info.vip.vip_path;
        // The path is a flat NUL-terminated buffer that `libc` declares as a
        // 32×32 matrix; flatten it back before reading.
        let bytes: Vec<u8> = raw
            .iter()
            .flat_map(|chunk| chunk.iter())
            .map(|&c| c as u8)
            .take_while(|&c| c != 0)
            .collect();
        if bytes.is_empty() {
            continue;
        }
        paths.push(String::from_utf8_lossy(&bytes).to_string());
    }
    paths
}

/// Pull the session id out of a rollout transcript path.
///
/// `…/sessions/2026/09/06/rollout-2026-09-06T12-43-35-01a07651-015e-78a3-97f2-2eaf0f0cd663.jsonl`
/// → `01a07651-015e-78a3-97f2-2eaf0f0cd663`. The id is a UUID, so it is the
/// last five dash-separated groups of the stem — the timestamp before it is
/// dash-separated too, which is why counting from the end is the only way.
pub fn session_id_from_rollout(path: &str) -> Option<String> {
    if !path.contains("/.codex/sessions/") || !path.ends_with(".jsonl") {
        return None;
    }
    let stem = path.rsplit('/').next()?.strip_suffix(".jsonl")?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    let id = parts[parts.len() - 5..].join("-");
    if is_safe_session_id(&id) && id.len() == 36 {
        Some(id)
    } else {
        None
    }
}

/// The managed app server can hold many conversations, including subagents.
/// Only its interactive rollouts are candidates for the terminal client.
fn rollout_cwd(path: &Path, id: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Header {
        #[serde(rename = "type")]
        kind: String,
        payload: Metadata,
    }
    #[derive(serde::Deserialize)]
    struct Metadata {
        id: String,
        cwd: String,
        originator: String,
        thread_source: String,
    }

    if !crate::ask::is_safe_question_id(id)
        || !path.file_name()?.to_str()?.starts_with("rollout-")
        || !path.is_file()
    {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    // The first record includes instructions. Bound the read and deserialize
    // only the fields needed to identify the conversation.
    let mut line = Vec::new();
    BufReader::new(file).take(512 * 1024).read_until(b'\n', &mut line).ok()?;
    let header: Header = serde_json::from_slice(&line).ok()?;
    let meta = header.payload;
    (header.kind == "session_meta"
        && meta.id == id
        && meta.originator == "codex-tui"
        && meta.thread_source == "user")
        .then_some(meta.cwd)
}

/// Codex writes "<name> | <project>" to the terminal, sometimes with a
/// leading status field. Never match just the tail of a conversation name.
fn title_name<'a>(cwd: &str, title: &'a str) -> Option<&'a str> {
    let (name, project) = title.rsplit_once(" | ")?;
    if project != Path::new(cwd).file_name()?.to_str()? {
        return None;
    }
    let name = name.strip_prefix("[ ! ] Action Required | ").unwrap_or(name);
    (!name.is_empty()).then_some(name)
}

#[derive(Clone)]
enum Client {
    Direct(String),
    Shared { cwd: String, resume: Option<String> },
}

#[derive(Default)]
pub(crate) struct Scan {
    clients: HashMap<u32, Client>,
    // Only the server holds these files. Its own ancestors are never clients.
    shared: HashMap<String, String>, // id → working directory
    names: HashMap<String, String>,
}

impl Scan {
    pub(crate) fn for_shell(&self, pid: u32, title: impl FnOnce() -> Option<String>) -> Option<Session> {
        let id = match self.clients.get(&pid)? {
            Client::Direct(id) => id,
            Client::Shared { cwd, resume } => {
                let title = title();
                let name = title.as_deref().and_then(|t| title_name(cwd, t));
                // A named conversation may have changed since launch (/resume).
                // Never choose by file order, recency or directory alone.
                if let Some(name) = name {
                    let mut matches = self.shared.iter().filter(|(id, dir)| {
                        *dir == cwd && self.names.get(*id).is_some_and(|n| n == name)
                    });
                    let (id, _) = matches.next()?;
                    if matches.next().is_some() {
                        return None;
                    }
                    id
                } else {
                    resume.as_ref().filter(|id| self.shared.contains_key(*id))?
                }
            }
        };
        Some(Session { id: id.clone(), name: self.names.get(id).cloned() })
    }
}

/// Collect clients and daemon rollouts separately, regardless of process order.
pub(crate) fn scan_pids(pids: &[u32]) -> Scan {
    let mut scan = Scan::default();
    let own_pid = std::process::id();
    for &pid in pids {
        if process_name(pid).as_deref() != Some(PROCESS_NAME) {
            continue;
        }
        let argv = crate::pi_session::args_and_env_of(pid)
            .map(|blob| crate::tazu_session::argv_in_blob(&blob))
            .unwrap_or_default();
        let paths = open_files(pid);
        if argv.get(1).is_some_and(|arg| arg == "app-server") {
            for path in &paths {
                let Some(id) = session_id_from_rollout(path) else { continue };
                if let Some(cwd) = rollout_cwd(Path::new(path), &id) {
                    scan.shared.insert(id, cwd);
                }
            }
            continue;
        }
        let client = if let Some(id) = paths.iter().find_map(|p| session_id_from_rollout(p)) {
            Client::Direct(id)
        } else {
            let Some(cwd) = crate::pi_session::cwd_of(pid) else { continue };
            let resume = match argv.as_slice() {
                [_, command, id, ..] if command == "resume" && crate::ask::is_safe_question_id(id) => Some(id.clone()),
                _ => None,
            };
            Client::Shared { cwd, resume }
        };
        let mut current = pid;
        for _ in 0..MAX_ANCESTRY_DEPTH {
            let Some(parent) = parent_of(current) else { break };
            if parent <= 1 || parent == own_pid {
                break;
            }
            scan.clients.insert(parent, client.clone());
            current = parent;
        }
    }
    let direct = scan.clients.values().filter_map(|client| match client {
        Client::Direct(id) => Some(id),
        Client::Shared { .. } => None,
    });
    let ids: HashSet<_> = scan.shared.keys().chain(direct).map(String::as_str).collect();
    if !ids.is_empty() {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        if let Ok(file) = std::fs::File::open(home.join(".codex/session_index.jsonl")) {
            scan.names = read_session_names(BufReader::new(file), |id, _| ids.contains(id));
        }
    }
    scan
}

/// Older snapshots kept only the command and OSC title. The index supplies
/// possible ids, never a command. Confirm the full cwd against a local rollout
/// in the date directory encoded by the UUIDv7 before accepting a unique hit.
pub(crate) fn session_by_title(home: &Path, cwd: &str, title: &str) -> Option<String> {
    let wanted = title_name(cwd, title)?;
    let index = std::fs::File::open(home.join(".codex/session_index.jsonl")).ok()?;
    let names = read_session_names(BufReader::new(index), |_, name| name == wanted);
    let mut matched = None;
    for id in names.into_keys() {
        let Some(dir) = rollout_dir(home, &id) else { continue };
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        if entries.flatten().any(|entry| {
            let path = entry.path();
            session_id_from_rollout(&path.to_string_lossy()).as_ref() == Some(&id)
                && rollout_cwd(&path, &id).as_deref() == Some(cwd)
        }) {
            if matched.is_some() {
                return None;
            }
            matched = Some(id);
        }
    }
    matched
}

pub(crate) fn rollout_dir(home: &Path, id: &str) -> Option<PathBuf> {
    if !crate::ask::is_safe_question_id(id) || id.as_bytes()[14] != b'7' {
        return None;
    }
    let timestamp = id.replace('-', "");
    let secs = (u64::from_str_radix(timestamp.get(..12)?, 16).ok()? / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return None;
    }
    Some(home.join(format!(
        ".codex/sessions/{:04}/{:02}/{:02}",
        tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday
    )))
}

/// True if `id` is safe to splice into a command line — same guard, and same
/// reason, as on the Claude side: this string is typed into a PTY.
fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Build the command line that reopens `session_id`.
///
/// Unlike `claude --resume`, `codex resume <id>` does not need to run from the
/// directory the session started in, but the pane is restored there anyway.
pub fn resume_command(session_id: &str) -> Option<String> {
    if !is_safe_session_id(session_id) {
        log::warn!("Refusing to build a Codex resume line from a non-plain session id");
        return None;
    }
    Some(format!("codex resume {}", session_id))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_index_entry_wins_even_when_its_timestamp_is_older() {
        let data = concat!(
            "{\"id\":\"a\",\"thread_name\":\"before\",\"updated_at\":\"2026-09-06\"}\n",
            "{\"id\":\"b\",\"thread_name\":\"other pane\"}\n",
            "{\"id\":\"a\",\"thread_name\":\"  renommé 🦀 ─  \",\"updated_at\":\"2026-09-05\"}\n",
            "{\"id\":\"closed\",\"thread_name\":\"do not retain\"}\n",
        );
        let names = read_session_names(data.as_bytes(), |id, _| matches!(id, "a" | "b" | "unnamed"));
        assert_eq!(names.len(), 2);
        assert_eq!(names.get("a").map(String::as_str), Some("renommé 🦀 ─"));
        assert_eq!(names.get("b").map(String::as_str), Some("other pane"));
        assert!(!names.contains_key("unnamed"));
    }

    #[test]
    fn blank_name_clears_previous_name_and_a_later_rename_restores_it() {
        let data = concat!(
            "{\"id\":\"a\",\"thread_name\":\"old\"}\n",
            "{\"id\":\"a\",\"thread_name\":\"  \\t\"}\n",
        );
        let keep = |id: &str, _: &str| id == "a";
        assert!(read_session_names(data.as_bytes(), keep).is_empty());
        let renamed = format!("{data}{{\"id\":\"a\",\"thread_name\":\"new\"}}\n");
        assert_eq!(read_session_names(renamed.as_bytes(), keep).get("a").unwrap(), "new");
    }

    #[test]
    fn broken_index_entries_do_not_hide_the_last_valid_name() {
        let data = concat!(
            "garbage\n\n",
            "{\"id\":\"a\",\"thread_name\":\"valid\"}\n",
            "{\"id\":\"a\"}\n",
            "{\"id\":\"a\",\"thread_name\":null}\n",
            "{\"id\":\"a\",\"thread_name\":\"unfinished",
        );
        let keep = |id: &str, _: &str| id == "a";
        assert_eq!(read_session_names(data.as_bytes(), keep).get("a").unwrap(), "valid");
        assert!(read_session_names(&b""[..], keep).is_empty());
        let mut invalid_utf8 = b"\xff\n".to_vec();
        invalid_utf8.extend_from_slice(data.as_bytes());
        assert_eq!(read_session_names(invalid_utf8.as_slice(), keep).get("a").unwrap(), "valid");
    }

    #[test]
    fn direct_clients_need_no_title_and_shared_clients_require_a_unique_match() {
        let mut scan = Scan::default();
        scan.clients.insert(1, Client::Direct("first".into()));
        scan.clients.insert(2, Client::Shared { cwd: "/work/app".into(), resume: None });
        scan.clients.insert(3, Client::Shared { cwd: "/work/app".into(), resume: Some("first".into()) });
        for (id, cwd, name) in [
            ("first", "/work/app", "Parser"),
            ("second", "/work/app", "Rendu 🦀"),
            ("other", "/other/app", "Rendu 🦀"),
        ] {
            scan.shared.insert(id.into(), cwd.into());
            scan.names.insert(id.into(), name.into());
        }
        assert_eq!(scan.for_shell(1, || panic!()).unwrap().id, "first");
        assert!(scan.for_shell(2, || None).is_none());
        assert!(scan.for_shell(2, || Some("Parser | other".into())).is_none());
        assert!(scan.for_shell(2, || Some("Old Parser | app".into())).is_none());
        assert_eq!(scan.for_shell(3, || None).unwrap().id, "first");
        for pid in [2, 3] {
            let session = scan.for_shell(pid, || Some("[ ! ] Action Required | Rendu 🦀 | app".into())).unwrap();
            assert_eq!(session.id, "second");
        }
        scan.shared.insert("other".into(), "/work/app".into());
        assert!(scan.for_shell(2, || Some("Rendu 🦀 | app".into())).is_none());
        scan.shared.remove("first");
        assert!(scan.for_shell(3, || None).is_none(), "a stale resume argument is insufficient");
    }

    #[test]
    fn a_rollout_path_yields_its_uuid() {
        let path = "/Users/x/.codex/sessions/2026/09/06/rollout-2026-09-06T12-43-35-01a07651-015e-78a3-97f2-2eaf0f0cd663.jsonl";
        assert_eq!(
            session_id_from_rollout(path).as_deref(),
            Some("01a07651-015e-78a3-97f2-2eaf0f0cd663")
        );
    }

    #[test]
    fn other_files_a_codex_process_holds_open_are_not_sessions() {
        assert!(session_id_from_rollout("/Users/x/.codex/logs_2.sqlite").is_none());
        assert!(session_id_from_rollout(
            "/Users/x/.codex/thread-writer-locks/01a07651-015e-78a3-97f2-2eaf0f0cd663.lock"
        )
        .is_none());
        // Right directory, but not a transcript name.
        assert!(session_id_from_rollout("/Users/x/.codex/sessions/2026/09/06/notes.jsonl").is_none());
    }

    #[test]
    fn a_resume_line_refuses_anything_but_a_plain_id() {
        assert_eq!(
            resume_command("01a07651-015e-78a3-97f2-2eaf0f0cd663").as_deref(),
            Some("codex resume 01a07651-015e-78a3-97f2-2eaf0f0cd663")
        );
        // A newline would end the line and run the rest with no Enter pressed.
        assert!(resume_command("id\nrm -rf ~").is_none());
        assert!(resume_command("").is_none());
    }

    /// Not part of the suite: it reads the real process table of this machine.
    /// Run it by hand with
    /// `cargo test codex_session -- --ignored --nocapture` while a Codex session
    /// is open in a terminal.
    #[test]
    #[ignore]
    fn finds_the_codex_sessions_running_right_now() {
        let t0 = std::time::Instant::now();
        let map = scan_pids(&crate::pi_session::live_pids());
        println!("scan took {:?}, {} client ancestors, {} shared sessions", t0.elapsed(), map.clients.len(), map.shared.len());
        for (pid, client) in &map.clients {
            if let Some(session) = map.for_shell(*pid, || None) {
                println!("  pid {} → {}, named: {}", pid, session.id, session.name.is_some());
            } else if let Client::Shared { cwd, .. } = client {
                println!("  pid {} → {} named candidates in cwd", pid,
                    map.shared.iter().filter(|(id, dir)| *dir == cwd && map.names.contains_key(*id)).count());
            }
        }
    }
}
