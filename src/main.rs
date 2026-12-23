//! Kova.app: the macOS app around the terminal library (`kova`, `src/lib.rs`).
//! Process-wide concerns live here — logging, crash handlers, the fd limit,
//! command-line flags — and everything else is the library's.

use kova::{app, config, session};

use objc2::{AnyThread, runtime::ProtocolObject};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSImage};
use objc2_foundation::{MainThreadMarker, NSData};

use log::LevelFilter;
use simplelog::{CombinedLogger, ConfigBuilder, TermLogger, TerminalMode, WriteLogger};
use std::fs;
use std::path::PathBuf;

/// Pre-opened fd for the crash log file, set once at startup.
/// Used by the signal/panic handler to write without allocation.
static CRASH_LOG_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Write a message directly to the crash log fd + stderr, no allocation.
/// Async-signal-safe in practice (atomic load + libc::write only).
fn crash_write(msg: &[u8]) {
    let fd = CRASH_LOG_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            libc::write(fd, msg.as_ptr() as *const libc::c_void, msg.len());
        }
    }
    unsafe { libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len()); }
}

fn crash_flush() {
    let fd = CRASH_LOG_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::fsync(fd); }
    }
}

/// Install signal handlers for SIGSEGV, SIGBUS, SIGABRT to log before dying.
fn install_crash_signal_handlers() {
    // Pre-open the log file (async-signal-safe requirement)
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let path = format!("{}/Library/Logs/Kova/kova.log\0", home);
    let fd = unsafe {
        libc::open(path.as_ptr() as *const libc::c_char, libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT, 0o644)
    };
    if fd >= 0 {
        CRASH_LOG_FD.store(fd, std::sync::atomic::Ordering::Relaxed);
    }

    extern "C" fn crash_handler(sig: libc::c_int) {
        let msg: &[u8] = match sig {
            libc::SIGSEGV => b"\n=== CRASH: SIGSEGV (segfault) ===\n",
            libc::SIGBUS  => b"\n=== CRASH: SIGBUS ===\n",
            libc::SIGABRT => b"\n=== CRASH: SIGABRT (panic/abort) ===\n",
            _             => b"\n=== CRASH: UNKNOWN SIGNAL ===\n",
        };
        crash_write(msg);
        crash_flush();

        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    unsafe {
        libc::signal(libc::SIGSEGV, crash_handler as libc::sighandler_t);
        libc::signal(libc::SIGBUS, crash_handler as libc::sighandler_t);
        libc::signal(libc::SIGABRT, crash_handler as libc::sighandler_t);
    }
}

static ICON_DATA: &[u8] = include_bytes!("../assets/kova.icns");

const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024; // 2 MB
const LOG_ARCHIVE_COUNT: usize = 3; // keep kova.log.1, .2, .3

fn rotate_log_if_needed(path: &std::path::Path) {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };
    if meta.len() <= LOG_MAX_BYTES {
        return;
    }
    // Rotate archives: .3 is deleted, .2 → .3, .1 → .2, current → .1
    for i in (1..LOG_ARCHIVE_COUNT).rev() {
        let from = path.with_extension(format!("log.{}", i));
        let to = path.with_extension(format!("log.{}", i + 1));
        let _ = fs::rename(&from, &to);
    }
    let archive = path.with_extension("log.1");
    let _ = fs::rename(path, &archive);
    // Current log file will be recreated by the logger (append mode)
}

/// True for PTY capture artifacts: `pty-capture-<pid>-<pane>.raw`, its rotated
/// `.raw.1` chunk, and legacy `pty-capture-<pane>.raw` files.
fn is_capture_file(name: &str) -> bool {
    name.starts_with("pty-capture-") && (name.ends_with(".raw") || name.ends_with(".raw.1"))
}

/// Delete raw PTY capture files older than 24h to bound disk usage. Capture is
/// on by default (see pty.rs); without pruning the files would accumulate
/// across sessions forever.
fn prune_old_captures() {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let log_dir = PathBuf::from(home).join("Library/Logs/Kova");
    let Ok(entries) = fs::read_dir(&log_dir) else { return };
    let max_age = std::time::Duration::from_secs(24 * 60 * 60);
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_capture_file(&name) {
            continue;
        }
        let too_old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .map(|age| age > max_age)
            .unwrap_or(false);
        if too_old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn setup_logging() {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let log_dir = PathBuf::from(home).join("Library/Logs/Kova");
    fs::create_dir_all(&log_dir).expect("cannot create log dir");
    let log_path = log_dir.join("kova.log");
    rotate_log_if_needed(&log_path);
    let log_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .expect("cannot open log file");

    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(LevelFilter::Debug);

    // Timestamps in local time (simplelog defaults to UTC). Falls back to
    // UTC if the local offset can't be determined (the `time` crate refuses
    // once other threads exist; setup_logging runs before any are spawned).
    let mut config_builder = ConfigBuilder::new();
    if config_builder.set_time_offset_to_local().is_err() {
        eprintln!("kova: could not determine local UTC offset, logging in UTC");
    }
    let log_config = config_builder.build();

    let mut loggers: Vec<Box<dyn simplelog::SharedLogger>> =
        vec![WriteLogger::new(level, log_config.clone(), log_file)];

    // Stderr logger only when RUST_LOG is set (dev in terminal)
    if std::env::var("RUST_LOG").is_ok() {
        loggers.push(TermLogger::new(
            level,
            log_config,
            TerminalMode::Stderr,
            simplelog::ColorChoice::Auto,
        ));
    }

    CombinedLogger::init(loggers).expect("cannot init logger");
}

/// Raise the soft `RLIMIT_NOFILE` so a session with many panes (each pane uses
/// ~5 fds for PTY master + dups) can restore without hitting EMFILE during the
/// per-tab spawn burst. macOS GUI apps inherit a 256 soft limit from launchd;
/// the hard limit is `kern.maxfilesperproc` (typically 24576+).
fn raise_fd_limit() {
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) };
    if rc != 0 {
        log::warn!("getrlimit(RLIMIT_NOFILE) failed: {}", std::io::Error::last_os_error());
        return;
    }
    let target = rl.rlim_max.min(8192);
    if target > rl.rlim_cur {
        let new = libc::rlimit { rlim_cur: target, rlim_max: rl.rlim_max };
        let rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new) };
        if rc != 0 {
            log::warn!("setrlimit(RLIMIT_NOFILE, {}) failed: {}", target, std::io::Error::last_os_error());
        } else {
            log::info!("Raised RLIMIT_NOFILE soft limit: {} -> {} (hard {})", rl.rlim_cur, target, rl.rlim_max);
        }
    }
}

/// First positional word on the command line (not a flag, not the value of
/// `--session`). The app takes no subcommand, so any such word is a mistake.
/// Flags such as macOS's `-psn_…` start with a dash and pass through.
fn stray_subcommand(args: &[String]) -> Option<&str> {
    let mut prev: Option<&str> = None;
    for a in args.iter().skip(1) {
        if !a.starts_with('-') && prev != Some("--session") {
            return Some(a.as_str());
        }
        prev = Some(a.as_str());
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // `kova ask "<question>"`: the one subcommand. A client of a running Kova
    // (it asks the user something through the question card), never the app.
    if args.get(1).map(String::as_str) == Some("ask") {
        std::process::exit(kova::ask_cli(&args[2..]));
    }
    // `kova ui …`: an agent shows a native view in its pane (docs/pane-ui-spec.md).
    if args.get(1).map(String::as_str) == Some("ui") {
        std::process::exit(kova::ui_cli(&args[2..]));
    }

    // `kova link …`: reach another Mac's Kova (docs/link.md).
    if args.get(1).map(String::as_str) == Some("link") {
        std::process::exit(kova::link_cli(&args[2..]));
    }

    // Informational flags must exit BEFORE any app machinery runs: launching
    // the full app here restores (and deletes) session.json and truncates the
    // PTY capture files of a concurrently running instance.
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("kova {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("kova {} — macOS terminal (Rust + Metal)", env!("CARGO_PKG_VERSION"));
        println!();
        println!("USAGE: kova [OPTIONS]");
        println!("  --version, -V      print version and exit");
        println!("  --help, -h         print this help and exit");
        println!("  --list-sessions    list session backups and exit");
        println!("  --session N        restore session.N.json instead of session.json");
        println!();
        println!("  kova ask \"<question>\"  ask the user through the running Kova (kova ask --help)");
        println!("  kova ui show|update|card|wait|close   a native view in this pane (kova ui --help)");
        println!("  kova link invite|join|list|run|ipc    another Mac, over a cable or Wi-Fi (kova link --help)");
        return;
    }

    // `kova list-panes`, `kova rename-pane …`: agents keep mistaking this binary
    // for an IPC CLI, and each call opened a second Kova window over the user's
    // work. Refuse any positional word instead of launching the app.
    if let Some(word) = stray_subcommand(&args) {
        eprintln!("kova: '{}' is not a command. This binary is the Kova app; its only subcommands are `kova ask`, `kova ui` and `kova link`.", word);
        eprintln!("Talk to a running Kova through its socket:");
        eprintln!("  printf '%s' '{{\"cmd\":\"list-panes\"}}' | nc -U \"$KOVA_SOCKET\"");
        eprintln!("$KOVA_SOCKET is only set inside a Kova pane; from anywhere else the socket is");
        eprintln!("/tmp/kova-<pid of Kova>.sock — `ls /tmp/kova-*.sock` finds it");
        eprintln!("Reading a pane (\"read-pane\"): a Claude Code pane is a conversation, not its screen; see the kova skill, section \"Read pane N\".");
        std::process::exit(2);
    }

    if args.iter().any(|a| a == "--list-sessions") {
        session::list_session_backups();
        return;
    }

    // --session N → restore session.N.json instead of session.json
    let session_backup = args.windows(2)
        .find(|w| w[0] == "--session")
        .and_then(|w| w[1].parse::<usize>().ok());

    setup_logging();
    log::info!("========== Kova starting ==========");
    prune_old_captures();
    install_crash_signal_handlers();
    raise_fd_limit();

    // Log panics: write directly to crash fd (guaranteed), then try logger (best effort)
    std::panic::set_hook(Box::new(|info| {
        // Step 1: write to fd immediately — no allocation, can't fail
        crash_write(b"\n=== RUST PANIC ===\n");

        // Step 2: format the panic info (allocates, but should work in most cases)
        // If this itself panics, step 1 already wrote something useful.
        if let Ok(msg) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            format!("{}\n", info)
        })) {
            crash_write(msg.as_bytes());
        }

        // Step 3: try backtrace (can fail if allocator is broken — that's OK)
        if let Ok(bt) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::backtrace::Backtrace::force_capture()
        })) {
            if let Ok(bt_str) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                format!("{}\n", bt)
            })) {
                crash_write(bt_str.as_bytes());
            }
        }

        crash_write(b"=== END PANIC ===\n");
        crash_flush();
    }));

    let config = config::Config::load();

    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    // Set app icon
    let data = NSData::with_bytes(ICON_DATA);
    if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data) {
        unsafe { app.setApplicationIconImage(Some(&icon)) };
    }

    let delegate = app::AppDelegate::new(mtm, config, session_backup);
    let delegate_proto = ProtocolObject::from_ref(&*delegate);
    app.setDelegate(Some(delegate_proto));

    app.run();
}

#[cfg(test)]
mod tests {
    use super::{is_capture_file, stray_subcommand};

    #[test]
    fn capture_file_matching() {
        assert!(is_capture_file("pty-capture-12345-7.raw"));
        assert!(is_capture_file("pty-capture-12345-7.raw.1"));
        assert!(is_capture_file("pty-capture-7.raw")); // legacy naming
        assert!(!is_capture_file("kova.log"));
        assert!(!is_capture_file("kova.log.1"));
        assert!(!is_capture_file("pty-capture-7.txt"));
        assert!(!is_capture_file("capture-7.raw"));
    }

    fn argv(words: &[&str]) -> Vec<String> {
        std::iter::once("kova").chain(words.iter().copied()).map(String::from).collect()
    }

    #[test]
    fn stray_subcommand_catches_cli_style_calls() {
        assert_eq!(stray_subcommand(&argv(&["list-panes"])), Some("list-panes"));
        assert_eq!(stray_subcommand(&argv(&["rename-pane", "Quoi"])), Some("rename-pane"));
        assert_eq!(stray_subcommand(&argv(&["help"])), Some("help"));
    }

    #[test]
    fn stray_subcommand_lets_app_launches_through() {
        assert_eq!(stray_subcommand(&argv(&[])), None);
        assert_eq!(stray_subcommand(&argv(&["--session", "2"])), None);
        assert_eq!(stray_subcommand(&argv(&["-psn_0_12345"])), None);
        assert_eq!(stray_subcommand(&argv(&["--session", "2", "oops"])), Some("oops"));
    }
}
