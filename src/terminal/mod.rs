pub mod parser;
pub mod paste_block;
pub mod program_status;
pub mod pty;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::terminal::parser::AnsiColor;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CursorShape {
    Block,
    Underline,
    Bar,
}

pub const DEFAULT_FG: [u8; 3] = [255, 255, 255];
pub const DEFAULT_BG: [u8; 3] = [26, 26, 31];

/// What part of a pane's buffer to include in a text dump.
#[derive(Clone, Copy, Debug)]
pub enum DumpMode {
    /// Current visible grid only.
    Visible,
    /// Scrollback only (no grid).
    Scrollback,
    /// Scrollback followed by the current grid.
    All,
}

/// Result of a text dump: the rendered text plus pane geometry / cursor at dump time.
pub struct DumpResult {
    pub text: String,
    pub cols: u16,
    pub rows: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
}

/// Convert [u8; 3] color to [f32; 3] for GPU rendering.
/// Only called at render time — cells store compact [u8; 3] to save RAM.
/// (Cell is 48→32 bytes, saving ~300MB+ with 10k scrollback × multiple panes)
#[inline]
pub fn color_to_f32(c: [u8; 3]) -> [f32; 3] {
    [
        c[0] as f32 / 255.0,
        c[1] as f32 / 255.0,
        c[2] as f32 / 255.0,
    ]
}

/// Convert [f32; 3] color (from config/renderer) to compact [u8; 3] for cell storage.
#[inline]
pub fn color_to_u8(c: [f32; 3]) -> [u8; 3] {
    [
        (c[0] * 255.0) as u8,
        (c[1] * 255.0) as u8,
        (c[2] * 255.0) as u8,
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridPos {
    /// Absolute line: 0 = first scrollback line, scrollback.len() = first grid line
    pub line: usize,
    pub col: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionMode {
    Normal,
    Word,
    Line,
}

#[derive(Clone, Debug)]
pub struct Selection {
    pub anchor: GridPos,
    pub end: GridPos,
    pub mode: SelectionMode,
}

/// DECSC/DECRC state. Per xterm, save/restore covers more than the position:
/// SGR attributes, autowrap, origin mode and the deferred-wrap flag. Apps
/// (zsh prompts, TUIs) rely on DECRC bringing their attributes back.
#[derive(Clone, Copy, Debug)]
struct SavedCursor {
    x: u16,
    y: u16,
    fg: [u8; 3],
    bg: [u8; 3],
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    reversed: bool,
    pending_wrap: bool,
    origin_mode: bool,
    auto_wrap: bool,
    // Per xterm, DECSC also saves the charset designations and shift state
    g0_dec_graphics: bool,
    g1_dec_graphics: bool,
    active_charset_g1: bool,
}

bitflags::bitflags! {
    /// Per-cell text attributes that affect rendering geometry (as opposed to
    /// color, which is baked into fg/bg at write time). Packed into a single
    /// byte so it fits in the struct's existing padding — no extra RAM/cell.
    ///
    /// - BOLD: synthetic faux-bold (glyph drawn a second time offset +1px in x)
    /// - ITALIC: synthetic slant (glyph quad sheared ~12° around the baseline)
    /// - UNDERLINE / STRIKETHROUGH: a horizontal rule under / through the cell
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CellAttrs: u8 {
        const BOLD          = 1 << 0;
        const ITALIC        = 1 << 1;
        const UNDERLINE     = 1 << 2;
        const STRIKETHROUGH = 1 << 3;
    }
}

/// Terminal cell — kept compact to minimize scrollback RAM usage.
/// Each field is chosen for size: [u8; 3] colors instead of [f32; 3] saves
/// 18 bytes/cell (48→32 bytes), which is ~300MB+ across 10k scrollback × multiple panes.
/// Colors are converted to [f32; 3] only at render time via color_to_f32().
/// DO NOT change fg/bg back to [f32; 3] without measuring RAM impact.
#[derive(Clone, Debug)]
pub struct Cell {
    pub c: char,
    /// Multi-codepoint grapheme cluster (e.g. flags, ZWJ sequences, skin tones).
    /// None for single-codepoint characters (the common case).
    pub cluster: Option<Box<str>>,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    /// OSC 8 hyperlink index into TerminalState::hyperlinks (0 = no link).
    pub hyperlink_id: u16,
    /// SGR text attributes (bold/italic/underline/strikethrough). Fits in the
    /// struct's existing padding, so it costs no extra bytes per cell — keep it
    /// that way (see size_of test).
    pub attrs: CellAttrs,
}

impl Cell {
    pub fn is_blank(&self) -> bool {
        self.c == ' ' || self.c == '\0'
    }
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            c: ' ',
            cluster: None,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            hyperlink_id: 0,
            attrs: CellAttrs::empty(),
        }
    }
}

/// What a frame needs to know of a terminal before deciding to draw it,
/// readable without the terminal's lock: shared with `TerminalState`, which
/// keeps writing them under its write lock.
#[derive(Clone)]
pub struct TermSignals {
    pub dirty: Arc<AtomicBool>,
    pub cursor_move_epoch: Arc<AtomicU32>,
    pub sync: Arc<SyncState>,
}

/// How long a synchronized-output burst may hold a pane on its previous
/// frame: a lost `?2026l` must not freeze it.
pub const SYNC_WINDOW_MS: u128 = 150;

/// DEC 2026 synchronized output as two atomics: whether a burst is open, and
/// when it started (nanoseconds since the first use, `u64::MAX` for none).
/// The start is written before the flag goes up and cleared after it goes
/// down, so a reader that sees the flag also sees its start.
pub struct SyncState {
    active: AtomicBool,
    since_ns: AtomicU64,
}

impl Default for SyncState {
    fn default() -> Self {
        SyncState { active: AtomicBool::new(false), since_ns: AtomicU64::new(u64::MAX) }
    }
}

fn sync_clock_ns() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

impl SyncState {
    fn elapsed_ms(&self) -> Option<u128> {
        let since = self.since_ns.load(Ordering::Acquire);
        (since != u64::MAX).then(|| (sync_clock_ns().saturating_sub(since) / 1_000_000) as u128)
    }

    /// `?2026h`. A repeated one inside a live window keeps its start, or the
    /// fallback timeout would never fire; one after the window expired (its
    /// `?2026l` was lost) starts a new burst.
    pub fn begin(&self) {
        if self.elapsed_ms().is_none_or(|ms| ms >= SYNC_WINDOW_MS) {
            self.since_ns.store(sync_clock_ns(), Ordering::Release);
        }
        self.active.store(true, Ordering::Release);
    }

    /// `?2026l`, or a reset.
    pub fn end(&self) {
        self.active.store(false, Ordering::Release);
        self.since_ns.store(u64::MAX, Ordering::Release);
    }

    /// The mode is set (what DECRQM reports), expired window or not.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Inside a burst the renderer holds the pane on its previous frame.
    pub fn in_window(&self) -> bool {
        self.is_active() && self.elapsed_ms().is_some_and(|ms| ms < SYNC_WINDOW_MS)
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub wrapped: bool,
}

impl Row {
    pub fn new(cols: usize, blank: &Cell) -> Self {
        Row {
            cells: vec![blank.clone(); cols],
            wrapped: false,
        }
    }

    fn trim_trailing_blanks(&mut self, default_fg: [u8; 3], default_bg: [u8; 3]) {
        // '\0' wide-char continuations count as content: trimming one would
        // orphan its base (a wide glyph with no second column).
        let last = self.cells.iter().rposition(|c| {
            c.c != ' ' || c.cluster.is_some() || c.fg != default_fg || c.bg != default_bg
        });
        match last {
            Some(idx) => {
                self.cells.truncate(idx + 1);
                self.cells.shrink_to_fit();
            }
            None => {
                self.cells.clear();
                self.cells.shrink_to_fit();
            }
        }
    }
}

static TERMINAL_ID_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

pub struct TerminalState {
    pub terminal_id: u32,
    pub cols: u16,
    pub rows: u16,
    grid: Vec<Row>,
    scrollback: VecDeque<Row>,
    pub scrollback_limit: usize,
    pub cursor_x: u16,
    pub cursor_y: u16,
    /// Deferred autowrap (xterm "last column flag"): set when a printed char
    /// fills the last column. The cursor visually stays on the last column;
    /// the wrap happens just before the NEXT printable char. Cleared by any
    /// explicit cursor movement (CR, LF, BS, CUP, CUU/CUD/CUF/CUB, …).
    /// Without this, cursor_x would sit at `cols` (out of grid) and cursor
    /// movements would wrap text one row below where the app drew it —
    /// shifting the whole screen on TUI diff-renderers (persistent glitches).
    pending_wrap: bool,
    scroll_offset: i32,
    user_scrolled: bool,
    // Config colors used as defaults
    pub default_fg: [u8; 3],
    pub default_bg: [u8; 3],
    blank: Cell,
    // SGR state
    current_fg: [u8; 3],
    current_bg: [u8; 3],
    reversed: bool,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    // Saved cursor
    saved_cursor: Option<SavedCursor>,
    // Scroll region
    scroll_top: u16,
    scroll_bottom: u16,
    // Origin mode
    origin_mode: bool,
    // Cursor visibility (DECTCEM)
    pub cursor_visible: bool,
    // Cursor shape (DECSCUSR)
    pub cursor_shape: CursorShape,
    // Incremented on every cursor move to reset blink phase. Shared
    // (`signals`): the renderer reads it without the terminal lock.
    pub cursor_move_epoch: Arc<AtomicU32>,
    // Dirty flag for render optimization, shared like the epoch.
    pub dirty: Arc<AtomicBool>,
    /// Inside a parser batch (`begin_batch`): the cursor epoch is bumped and
    /// the dirty flag set once for the whole batch, not once per character.
    in_batch: AtomicBool,
    batch_moved: AtomicBool,
    // Alternate screen buffer
    alt_grid: Option<Vec<Row>>,
    alt_cursor: Option<(u16, u16)>,
    pub in_alt_screen: bool,
    // Focus reporting (DEC mode 1004)
    pub focus_reporting: bool,
    // Current working directory (set via OSC 7)
    pub cwd: Option<String>,
    // Git branch (resolved when CWD changes)
    pub git_branch: Option<String>,
    // Window title (set via OSC 0/2)
    pub title: Option<String>,
    // Sticky title (set via OSC 1) — propagated to pane.custom_title
    pub osc1_title: Option<String>,
    // Text selection
    pub selection: Option<Selection>,
    // Synchronized output (DEC mode 2026)
    /// DEC 2026 synchronized output, in a form the renderer reads without
    /// the terminal lock (`SyncState`).
    pub sync: Arc<SyncState>,
    // Bracketed paste mode (DEC mode 2004)
    pub bracketed_paste: bool,
    // Cursor keys mode (DECCKM, mode 1) — true = application mode (ESC O), false = normal (CSI)
    pub cursor_keys_application: bool,
    // Auto-wrap mode (DECAWM, mode 7) — true = wrap at margin
    pub auto_wrap: bool,
    // Insert mode (SM 4) — true = insert, false = replace
    pub insert_mode: bool,
    // Bell received (BEL 0x07) — used for tab attention indicator
    pub bell: AtomicBool,
    // Command completed (OSC 133;D) — sticky until the next OSC 133;C, because
    // the IPC `wait-for-completion` contract reads it. Never clear it for UI
    // purposes: acknowledge with `completion_seen` instead.
    pub command_completed: AtomicBool,
    // The user has looked at this pane since the completion fired. Reset on
    // every OSC 133;D, set on every frame the pane is focused. Gates the
    // attention dot without disturbing `command_completed`.
    pub completion_seen: AtomicBool,
    // Command running (between OSC 133;C and 133;D) — tab running indicator
    pub command_running: AtomicBool,
    // The first OSC 133;D after spawn comes from the shell's startup precmd
    // (no command ran yet) and must not light the completion indicator.
    // Set on the first 133;C or 133;D seen.
    pub osc133_primed: bool,
    // Last command executed (set via OSC 7777 from shell integration)
    pub last_command: Option<String>,
    // What the program in this pane says it is doing (OSC 7501). `None` at a
    // bare shell prompt, or after the program clears its record. Never scraped
    // from the screen: the program that knows its state reports it.
    pub program_status: Option<program_status::ProgramStatus>,
    // True between the shell announcing a command (OSC 133;C) and the one OSC
    // 7777 it sends right after to name that command. Any program can print an
    // OSC 7777 — it is just bytes on the tty — and `last_command` is replayed at
    // the prompt on the next launch, so only the shell's own report is taken:
    // one per started command, and none at all from a command's output.
    pub last_command_slot_open: bool,
    // Mouse reporting modes
    // 0 = off, 1000 = button events, 1002 = button+motion, 1003 = all motion
    pub mouse_mode: u16,
    // SGR extended mouse format (mode 1006) — uses CSI < ... M/m instead of raw bytes
    pub sgr_mouse: bool,
    // Kitty keyboard protocol — stack of pushed flag sets
    pub kitty_keyboard_flags: Vec<u8>,
    // Printable character counter (displayed in status bars)
    pub printable_chars: AtomicU64,
    // Unix timestamp (seconds) of the last input or output activity on this pane.
    // Shared with Pty so writes update it without locking the terminal.
    pub last_activity_secs: std::sync::Arc<AtomicU64>,
    // Last printed graphic char (for REP, CSI Ps b)
    last_printed: Option<char>,
    // Charset designation (ESC ( 0 / ESC ) 0): true = DEC Special Graphics.
    // ncurses apps draw their borders through this (terminfo acsc/smacs).
    g0_dec_graphics: bool,
    g1_dec_graphics: bool,
    // Active charset slot (SI -> G0, SO -> G1)
    active_charset_g1: bool,
    // Tab stops, one per column (HTS/TBC; default every 8)
    tab_stops: Vec<bool>,
    // OSC 8 hyperlink state
    current_hyperlink: u16,
    /// Hyperlink URL table, indexed by hyperlink_id (slot 0 unused).
    hyperlinks: Vec<String>,
    /// Rows the app explicitly addressed (print/erase-line/ICH/DCH/ECH/IL/DL)
    /// since the last winsize change. Bulk clears (ED) do NOT count: a
    /// differential renderer that clears the screen then skips rows leaves
    /// them blank — exactly the desync this tracks. Used to decide whether
    /// the post-resize settle nudge is needed (see window.rs).
    rows_touched: Vec<bool>,
    /// Bumped whenever the text content may have changed: every batch of PTY
    /// output (`VteHandler::apply_ops`), every line pushed to the scrollback
    /// (which can drop the oldest one and shift every absolute line index),
    /// every resize (reflow rebuilds the lines) and every clear. Consumers that
    /// cache results keyed by absolute line indices (the Ctrl+F filter matches)
    /// compare it to the value they saw to know when to recompute. Coarse on
    /// purpose: a false positive costs one recompute, a miss a wrong jump.
    content_generation: u64,
    /// A line to band for a moment, and when the band started: what a filter
    /// jump leaves behind so the eye finds the row it landed on. Purely
    /// visual, never read by the PTY side.
    pub highlight_line: Option<(usize, Instant)>,
}

/// A single line matching a filter query.
#[derive(Clone, Debug)]
pub struct FilterMatch {
    pub abs_line: usize,
    pub text: String,
}

/// How long the band a filter jump leaves on its line stays at full strength,
/// and then fades out. A duration, not a frame count: the window and a library
/// pane tick at their own rates, and a frame count ran out in half the time on
/// the faster one. Long enough to find the line in a screen the eye was not
/// reading, short enough not to pass for a text selection.
pub const HIGHLIGHT_LINE_HOLD: Duration = Duration::from_millis(600);
pub const HIGHLIGHT_LINE_FADE: Duration = Duration::from_millis(600);

/// How strong the band is `elapsed` after the jump: full through the hold, then
/// straight down to nothing. `None` once it is over, so the pane can stop
/// repainting. One function for the drawing and for the tick that ends it, so
/// the two cannot disagree about when it is gone.
pub fn highlight_alpha(elapsed: Duration) -> Option<f32> {
    if elapsed < HIGHLIGHT_LINE_HOLD {
        return Some(1.0);
    }
    let faded = elapsed - HIGHLIGHT_LINE_HOLD;
    if faded >= HIGHLIGHT_LINE_FADE {
        return None;
    }
    Some(1.0 - faded.as_secs_f32() / HIGHLIGHT_LINE_FADE.as_secs_f32())
}

impl TerminalState {
    pub fn new(cols: u16, rows: u16, scrollback_limit: usize, fg: [u8; 3], bg: [u8; 3]) -> Self {
        let blank = Cell {
            c: ' ',
            cluster: None,
            fg,
            bg,
            hyperlink_id: 0,
            attrs: CellAttrs::empty(),
        };
        let grid = (0..rows as usize)
            .map(|_| Row::new(cols as usize, &blank))
            .collect();
        let terminal_id = TERMINAL_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        log::info!(
            "TerminalState::new id={} cols={} rows={}",
            terminal_id,
            cols,
            rows
        );
        TerminalState {
            terminal_id,
            cols,
            rows,
            grid,
            scrollback: VecDeque::new(),
            scrollback_limit,
            cursor_x: 0,
            cursor_y: 0,
            pending_wrap: false,
            scroll_offset: 0,
            user_scrolled: false,
            default_fg: fg,
            default_bg: bg,
            blank,
            current_fg: fg,
            current_bg: bg,
            reversed: false,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            strikethrough: false,
            saved_cursor: None,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            origin_mode: false,
            cursor_visible: true,
            cursor_shape: CursorShape::Block,
            cursor_move_epoch: Arc::new(AtomicU32::new(0)),
            dirty: Arc::new(AtomicBool::new(true)),
            in_batch: AtomicBool::new(false),
            batch_moved: AtomicBool::new(false),
            alt_grid: None,
            alt_cursor: None,
            in_alt_screen: false,
            focus_reporting: false,
            cwd: None,
            git_branch: None,
            title: None,
            osc1_title: None,
            selection: None,
            sync: Arc::new(SyncState::default()),
            bracketed_paste: false,
            cursor_keys_application: false,
            auto_wrap: true,
            insert_mode: false,
            bell: AtomicBool::new(false),
            command_completed: AtomicBool::new(false),
            completion_seen: AtomicBool::new(false),
            command_running: AtomicBool::new(false),
            osc133_primed: false,
            last_command: None,
            last_command_slot_open: false,
            program_status: None,
            last_printed: None,
            g0_dec_graphics: false,
            g1_dec_graphics: false,
            active_charset_g1: false,
            tab_stops: (0..cols as usize).map(|i| i % 8 == 0).collect(),
            mouse_mode: 0,
            sgr_mouse: false,
            kitty_keyboard_flags: Vec::new(),
            printable_chars: AtomicU64::new(0),
            last_activity_secs: std::sync::Arc::new(AtomicU64::new(0)),
            current_hyperlink: 0,
            hyperlinks: vec![String::new()], // slot 0 = no hyperlink
            rows_touched: vec![false; rows as usize],
            content_generation: 0,
            highlight_line: None,
        }
    }

    /// Band `abs_line` for a moment: a filter jump landed there and the eye
    /// has to find it in a screen it did not have in focus.
    pub fn flash_line(&mut self, abs_line: usize) {
        self.highlight_line = Some((abs_line, Instant::now()));
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Drop the band a filter jump left. Called wherever the lines it indexed
    /// are rebuilt or wiped — the absolute index no longer names the same
    /// content, so keeping it would band an unrelated row for the rest of its
    /// life. The same reason the selection is dropped at those sites.
    fn clear_highlight_line(&mut self) {
        self.highlight_line = None;
    }

    /// One tick of the band's life: it is gone once `highlight_alpha` says so.
    /// Keeps the pane marked dirty while it shows, so the fade is drawn frame
    /// after frame and then painted away.
    pub fn tick_highlight_line(&mut self) {
        let Some((line, since)) = self.highlight_line else {
            return;
        };
        self.highlight_line = highlight_alpha(since.elapsed()).map(|_| (line, since));
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// See the `content_generation` field: changes whenever cached absolute
    /// line indices into this terminal may have gone stale.
    pub fn content_generation(&self) -> u64 {
        self.content_generation
    }

    /// Mark the content as changed (see `content_generation`).
    pub fn bump_content_generation(&mut self) {
        self.content_generation = self.content_generation.wrapping_add(1);
    }

    pub fn kitty_flags(&self) -> u8 {
        self.kitty_keyboard_flags.last().copied().unwrap_or(0)
    }

    /// Turn off the input encodings a full-screen program asks for (mouse
    /// reporting, SGR mouse, focus reports, kitty keyboard). Called once the
    /// shell owns the terminal again: a program stopped by `kill -STOP` or
    /// killed with SIGKILL never sends its own reset, and the shell would then
    /// receive every mouse move as `35;67;1M` text at its prompt. A program
    /// brought back with `fg` re-sends these modes itself. Returns whether
    /// anything was on.
    pub fn reset_program_input_modes(&mut self) -> bool {
        let was_on = self.mouse_mode != 0
            || self.sgr_mouse
            || self.focus_reporting
            || !self.kitty_keyboard_flags.is_empty();
        self.mouse_mode = 0;
        self.sgr_mouse = false;
        self.focus_reporting = false;
        self.kitty_keyboard_flags.clear();
        was_on
    }

    /// True if a command completed here and the user hasn't looked at the pane
    /// since. This — not `command_completed` — drives every completion dot.
    pub fn unread_completion(&self) -> bool {
        self.command_completed
            .load(std::sync::atomic::Ordering::Relaxed)
            && !self
                .completion_seen
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Mark the completion as seen (call while the pane is focused). Leaves
    /// `command_completed` alone so IPC `wait-for-completion` still sees it.
    pub fn ack_completion(&self) {
        self.completion_seen
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set or clear the active OSC 8 hyperlink.
    pub fn set_hyperlink(&mut self, url: Option<String>) {
        match url {
            None => self.current_hyperlink = 0,
            Some(u) => {
                // Reuse existing slot if URL already known
                if let Some(id) = self.hyperlinks.iter().position(|s| s == &u) {
                    self.current_hyperlink = id as u16;
                } else if self.hyperlinks.len() < u16::MAX as usize {
                    self.current_hyperlink = self.hyperlinks.len() as u16;
                    self.hyperlinks.push(u);
                } else {
                    // Table full — degrade to "no link" rather than silently
                    // attaching the previous link's URL to this text.
                    self.current_hyperlink = 0;
                }
            }
        }
    }

    /// Look up a hyperlink URL by ID.
    pub fn hyperlink_url(&self, id: u16) -> Option<&str> {
        if id == 0 {
            return None;
        }
        self.hyperlinks.get(id as usize).map(|s| s.as_str())
    }

    /// Render `row` as text into `out`. Wide-char continuations (`c == '\0'`)
    /// are skipped; multi-codepoint clusters are emitted via their cluster string.
    /// Trailing spaces on the line are trimmed unless the row is wrapped (in which
    /// case the next row is the logical continuation, so we don't trim or break).
    fn render_row(row: &Row, out: &mut String) {
        let line_start = out.len();
        for cell in &row.cells {
            if cell.c == '\0' {
                continue; // wide-char continuation column
            }
            if let Some(cluster) = &cell.cluster {
                out.push_str(cluster);
            } else {
                out.push(cell.c);
            }
        }
        if !row.wrapped {
            // Trim grid-padding spaces, then break the line.
            let trimmed_len = out[line_start..].trim_end().len();
            out.truncate(line_start + trimmed_len);
            out.push('\n');
        }
    }

    /// Build the rendered text representation of the requested rows.
    ///
    /// Per-line trailing spaces are always trimmed (grid is always padded to `cols`).
    /// `trim_trailing_blank_lines` controls whether fully-empty trailing lines at the
    /// end of the output are dropped.
    fn build_text(&self, mode: DumpMode, trim_trailing_blank_lines: bool) -> String {
        let mut text = String::new();
        let push_rows = |rows: &mut dyn Iterator<Item = &Row>, out: &mut String| {
            for row in rows {
                Self::render_row(row, out);
            }
        };

        match mode {
            DumpMode::Visible => push_rows(&mut self.grid.iter(), &mut text),
            DumpMode::Scrollback => push_rows(&mut self.scrollback.iter(), &mut text),
            DumpMode::All => {
                push_rows(&mut self.scrollback.iter(), &mut text);
                push_rows(&mut self.grid.iter(), &mut text);
            }
        }

        if trim_trailing_blank_lines {
            let trimmed_len = text.trim_end().len();
            text.truncate(trimmed_len);
            if !text.is_empty() {
                text.push('\n');
            }
        }

        text
    }

    /// Build a text dump of this pane's content. See `build_text` for trim semantics.
    pub fn dump_text(&self, mode: DumpMode, trim_trailing_blank_lines: bool) -> DumpResult {
        let text = self.build_text(mode, trim_trailing_blank_lines);
        DumpResult {
            text,
            cols: self.cols,
            rows: self.rows,
            cursor_row: self.cursor_y,
            cursor_col: self.cursor_x,
        }
    }

    /// Return `(chars, bytes)` that `dump_text` would produce with the same args.
    /// Builds the text and measures it — same code path as `dump_text` to keep the
    /// totals exact. The temporary string is dropped immediately.
    pub fn measure_text(&self, mode: DumpMode, trim_trailing_blank_lines: bool) -> (usize, usize) {
        let text = self.build_text(mode, trim_trailing_blank_lines);
        (text.chars().count(), text.len())
    }

    pub fn visible_lines(&self) -> Vec<Cow<'_, [Cell]>> {
        if self.scroll_offset == 0 {
            self.grid
                .iter()
                .map(|r| Cow::Borrowed(r.cells.as_slice()))
                .collect()
        } else {
            let sb_len = self.scrollback.len() as i32;
            let offset = self.scroll_offset.min(sb_len);
            let sb_start = (sb_len - offset) as usize;
            let grid_end = (self.rows as i32 - offset).max(0) as usize;

            let mut lines: Vec<Cow<'_, [Cell]>> = Vec::with_capacity(self.rows as usize);
            for i in sb_start..self.scrollback.len() {
                lines.push(Cow::Borrowed(self.scrollback[i].cells.as_slice()));
            }
            for i in 0..grid_end.min(self.grid.len()) {
                lines.push(Cow::Borrowed(self.grid[i].cells.as_slice()));
            }
            lines.truncate(self.rows as usize);
            lines
        }
    }

    pub fn scroll(&mut self, lines: i32) {
        if self.in_alt_screen {
            return; // No scrollback in alt screen
        }
        let max_offset = self.scrollback.len() as i32;
        let old_offset = self.scroll_offset;
        self.scroll_offset = (self.scroll_offset + lines).clamp(0, max_offset);
        if self.scroll_offset == max_offset && old_offset == max_offset {
            log::debug!(
                "scroll: at max offset {}/{}, scrollback_limit={}",
                self.scroll_offset,
                max_offset,
                self.scrollback_limit
            );
        }
        // Log scroll state for cross-terminal debugging
        if self.scroll_offset > 0 && old_offset == 0 {
            // Just started scrolling — log terminal identity + first scrollback line
            let first_sb_text: String = self
                .scrollback
                .front()
                .map(|r| r.cells.iter().take(60).map(|c| c.c).collect())
                .unwrap_or_default();
            log::info!(
                "SCROLL-START term_id={} sb_len={} offset={} cwd={:?} first_sb=\"{}\"",
                self.terminal_id,
                self.scrollback.len(),
                self.scroll_offset,
                self.cwd,
                first_sb_text
            );
        }
        // One line per page scrolled, with the text actually at the top of the
        // view: tells whether foreign content seen while scrolled is in this
        // terminal's own scrollback or only on screen.
        if scroll_crossed_page(old_offset, self.scroll_offset, self.rows) {
            let top = (self.scrollback.len() as i32 - self.scroll_offset).max(0) as usize;
            let top_text: String = self
                .scrollback
                .get(top)
                .map(|r| {
                    r.cells
                        .iter()
                        .take(60)
                        .map(|c| c.c)
                        .filter(|&c| c != '\0')
                        .collect()
                })
                .unwrap_or_default();
            log::info!(
                "SCROLL-AT term_id={} sb_len={} offset={} top=\"{}\"",
                self.terminal_id,
                self.scrollback.len(),
                self.scroll_offset,
                top_text
            );
        }
        self.user_scrolled = self.scroll_offset > 0;
        self.cursor_moved();
    }

    /// Designate G0/G1 (ESC ( 0, ESC ( B, ESC ) 0, ESC ) B).
    pub fn set_charset(&mut self, g1: bool, dec_graphics: bool) {
        if g1 {
            self.g1_dec_graphics = dec_graphics;
        } else {
            self.g0_dec_graphics = dec_graphics;
        }
    }

    /// SO (0x0E) shifts to G1, SI (0x0F) back to G0.
    pub fn shift_charset(&mut self, g1: bool) {
        self.active_charset_g1 = g1;
    }

    /// Map a char through the DEC Special Graphics set when active.
    /// This is how ncurses draws box borders (terminfo acsc): without the
    /// mapping they render as letters (qqq/xxx) instead of lines.
    fn map_charset(&self, c: char) -> char {
        let dec = if self.active_charset_g1 {
            self.g1_dec_graphics
        } else {
            self.g0_dec_graphics
        };
        if !dec {
            return c;
        }
        match c {
            '`' => '◆',
            'a' => '▒',
            'b' => '␉',
            'c' => '␌',
            'd' => '␍',
            'e' => '␊',
            'f' => '°',
            'g' => '±',
            'h' => '␤',
            'i' => '␋',
            'j' => '┘',
            'k' => '┐',
            'l' => '┌',
            'm' => '└',
            'n' => '┼',
            'o' => '⎺',
            'p' => '⎻',
            'q' => '─',
            'r' => '⎼',
            's' => '⎽',
            't' => '├',
            'u' => '┤',
            'v' => '┴',
            'w' => '┬',
            'x' => '│',
            'y' => '≤',
            'z' => '≥',
            '{' => 'π',
            '|' => '≠',
            '}' => '£',
            '~' => '·',
            _ => c,
        }
    }

    /// Colors actually written into cells: bold/dim applied to the logical
    /// foreground, then fg/bg swapped if reverse video (SGR 7) is active.
    fn effective_colors(&self) -> ([u8; 3], [u8; 3]) {
        let mut fg = self.current_fg;
        if self.dim {
            fg = [fg[0] / 2, fg[1] / 2, fg[2] / 2];
        }
        if self.bold {
            fg = [
                (fg[0] as u16 * 13 / 10).min(255) as u8,
                (fg[1] as u16 * 13 / 10).min(255) as u8,
                (fg[2] as u16 * 13 / 10).min(255) as u8,
            ];
        }
        if self.reversed {
            (self.current_bg, fg)
        } else {
            (fg, self.current_bg)
        }
    }

    /// Geometry-affecting text attributes currently active, to stamp onto cells
    /// as they are written. Color effects (dim/bold-brighten/reverse) live in
    /// effective_colors instead — those are baked into fg/bg.
    fn current_attrs(&self) -> CellAttrs {
        let mut a = CellAttrs::empty();
        a.set(CellAttrs::BOLD, self.bold);
        a.set(CellAttrs::ITALIC, self.italic);
        a.set(CellAttrs::UNDERLINE, self.underline);
        a.set(CellAttrs::STRIKETHROUGH, self.strikethrough);
        a
    }

    pub fn put_char(&mut self, c: char) {
        let c = self.map_charset(c);
        if c >= '\u{2500}' && c <= '\u{257F}' {
            log::trace!(
                "put_char box-drawing: '{}' U+{:04X} at ({}, {})",
                c,
                c as u32,
                self.cursor_x,
                self.cursor_y
            );
        }
        self.cursor_moved();

        let char_width = UnicodeWidthChar::width(c).unwrap_or(1) as u16;

        // Standalone zero-width char (combining mark split from its base by a
        // PTY chunk boundary): attach to the previously written cell instead
        // of overwriting the cell under the cursor.
        if char_width == 0 {
            self.merge_zero_width(&c.to_string());
            return;
        }

        // Deferred autowrap from a previous char that filled the last column
        if self.pending_wrap {
            self.pending_wrap = false;
            if self.auto_wrap {
                let row = self.cursor_y as usize;
                if row < self.grid.len() {
                    self.grid[row].wrapped = true;
                }
                self.cursor_x = 0;
                self.advance_line();
            }
            // DECAWM off: stay on last column, overwrite
        }

        // Wide char at last column: wrap before writing
        if char_width == 2 && self.cursor_x == self.cols - 1 && self.auto_wrap {
            // Fill last column with a BCE blank, then wrap
            let row = self.cursor_y as usize;
            if row < self.grid.len() {
                let col = self.cursor_x as usize;
                if col < self.grid[row].cells.len() {
                    self.grid[row].cells[col] = self.bce_blank();
                }
                self.grid[row].wrapped = true;
            }
            self.cursor_x = 0;
            self.advance_line();
        }

        self.touch_row();
        let row = self.cursor_y as usize;
        let col = self.cursor_x as usize;
        if row < self.grid.len() && col < self.grid[row].cells.len() {
            // Insert mode: shift characters right before writing
            if self.insert_mode {
                let cells = &mut self.grid[row].cells;
                cells.pop(); // remove last to keep row length
                cells.insert(col, self.blank.clone());
            }
            let (fg, bg) = self.effective_colors();
            let attrs = self.current_attrs();
            self.grid[row].cells[col] = Cell {
                c,
                cluster: None,
                fg,
                bg,
                hyperlink_id: self.current_hyperlink,
                attrs,
            };

            // Wide char: write placeholder '\0' in the next column
            if char_width == 2 && col + 1 < self.grid[row].cells.len() {
                self.grid[row].cells[col + 1] = Cell {
                    c: '\0',
                    cluster: None,
                    fg,
                    bg,
                    hyperlink_id: self.current_hyperlink,
                    attrs,
                };
            }
        }
        let end_x = self.cursor_x + char_width;
        if end_x >= self.cols {
            // Char filled the last column: cursor stays on it, wrap is deferred
            self.cursor_x = self.cols - 1;
            self.pending_wrap = true;
        } else {
            self.cursor_x = end_x;
        }
        self.last_printed = Some(c);
    }

    /// REP (CSI Ps b): repeat the last printed graphic character n times.
    /// xterm-256color terminfo advertises `rep`, so terminfo-driven apps
    /// emit it to compress runs — dropping it loses characters.
    pub fn repeat_last_char(&mut self, n: u16) {
        if let Some(c) = self.last_printed {
            for _ in 0..n {
                self.put_char(c);
            }
        }
    }

    /// Write a grapheme cluster (possibly multi-codepoint) at the cursor position.
    pub fn put_cluster(&mut self, cluster: &str) {
        use unicode_width::UnicodeWidthStr;

        let mut chars = cluster.chars();
        let first = match chars.next() {
            Some(c) => c,
            None => return,
        };

        // Single-char cluster: delegate to put_char (fast path)
        if chars.next().is_none() {
            self.put_char(first);
            return;
        }

        // Multi-codepoint cluster
        let raw_width = UnicodeWidthStr::width(cluster) as u16;

        self.cursor_moved();

        // Zero-width cluster (combining sequence split from its base by a
        // PTY chunk boundary): attach to the previously written cell.
        if raw_width == 0 {
            self.merge_zero_width(cluster);
            return;
        }
        let display_width = raw_width.max(1);

        // Deferred autowrap from a previous char that filled the last column
        if self.pending_wrap {
            self.pending_wrap = false;
            if self.auto_wrap {
                let row = self.cursor_y as usize;
                if row < self.grid.len() {
                    self.grid[row].wrapped = true;
                }
                self.cursor_x = 0;
                self.advance_line();
            }
        }

        // Wide cluster at last column: wrap before writing
        if display_width >= 2 && self.cursor_x + display_width > self.cols && self.auto_wrap {
            let row = self.cursor_y as usize;
            if row < self.grid.len() {
                self.grid[row].wrapped = true;
            }
            self.cursor_x = 0;
            self.advance_line();
        }

        let row = self.cursor_y as usize;
        let col = self.cursor_x as usize;
        if row < self.grid.len() && col < self.grid[row].cells.len() {
            let (fg, bg) = self.effective_colors();
            let attrs = self.current_attrs();

            self.grid[row].cells[col] = Cell {
                c: first,
                cluster: Some(cluster.into()),
                fg,
                bg,
                hyperlink_id: self.current_hyperlink,
                attrs,
            };

            // Write '\0' sentinel for remaining columns
            for i in 1..display_width as usize {
                if col + i < self.grid[row].cells.len() {
                    self.grid[row].cells[col + i] = Cell {
                        c: '\0',
                        cluster: None,
                        fg,
                        bg,
                        hyperlink_id: self.current_hyperlink,
                        attrs,
                    };
                }
            }
        }
        let end_x = self.cursor_x + display_width;
        if end_x >= self.cols {
            // Cluster filled the last column: cursor stays on it, wrap is deferred
            self.cursor_x = self.cols - 1;
            self.pending_wrap = true;
        } else {
            self.cursor_x = end_x;
        }
        // REP after a multi-codepoint cluster must not repeat a stale char
        self.last_printed = None;
    }

    /// Append a zero-width sequence (combining marks, ZWJ tail) to the last
    /// written cell. The target is the cell just left of the cursor — or the
    /// cursor cell itself when a deferred wrap is pending (the cursor is then
    /// still ON the last written column). Walks back over wide-char '\0'
    /// continuation cells to reach the base.
    fn merge_zero_width(&mut self, seq: &str) {
        let row = self.cursor_y as usize;
        if row >= self.grid.len() {
            return;
        }
        let mut col = if self.pending_wrap {
            self.cursor_x as usize
        } else {
            match (self.cursor_x as usize).checked_sub(1) {
                Some(c) => c,
                None => return,
            }
        };
        while col > 0
            && self.grid[row]
                .cells
                .get(col)
                .map_or(false, |cell| cell.c == '\0')
        {
            col -= 1;
        }
        let (old_w, merged) = {
            let cell = match self.grid[row].cells.get_mut(col) {
                Some(c) => c,
                None => return,
            };
            if cell.c == ' ' || cell.c == '\0' {
                return; // nothing to attach to
            }
            let mut s: String = match &cell.cluster {
                Some(cl) => cl.to_string(),
                None => cell.c.to_string(),
            };
            let old_w = {
                use unicode_width::UnicodeWidthStr;
                UnicodeWidthStr::width(s.as_str()).max(1)
            };
            s.push_str(seq);
            cell.cluster = Some(s.clone().into());
            (old_w, s)
        };
        // A variation selector can promote the grapheme to wide (e.g. text
        // presentation -> emoji presentation): claim the next column with a
        // '\0' continuation so the footprint matches the app's wcwidth.
        let new_w = {
            use unicode_width::UnicodeWidthStr;
            UnicodeWidthStr::width(merged.as_str()).max(1)
        };
        if new_w > old_w && col + 1 < self.grid[row].cells.len() {
            let (fg, bg, link, attrs) = {
                let c = &self.grid[row].cells[col];
                (c.fg, c.bg, c.hyperlink_id, c.attrs)
            };
            self.grid[row].cells[col + 1] = Cell {
                c: '\0',
                cluster: None,
                fg,
                bg,
                hyperlink_id: link,
                attrs,
            };
            if !self.pending_wrap {
                let end = (col as u16) + new_w as u16;
                if end >= self.cols {
                    self.cursor_x = self.cols - 1;
                    self.pending_wrap = true;
                } else {
                    self.cursor_x = end;
                }
            }
        }
    }

    pub fn newline(&mut self) {
        self.pending_wrap = false;
        self.advance_line();
    }

    pub fn carriage_return(&mut self) {
        self.cursor_x = 0;
        self.pending_wrap = false;
        self.cursor_moved();
    }

    pub fn backspace(&mut self) {
        self.pending_wrap = false;
        if self.cursor_x > 0 {
            self.cursor_x -= 1;
            self.cursor_moved();
        }
    }

    pub fn tab(&mut self) {
        let next = ((self.cursor_x as usize + 1)..self.cols as usize)
            .find(|&i| self.tab_stops.get(i).copied().unwrap_or(i % 8 == 0));
        self.cursor_x = next.map_or(self.cols.saturating_sub(1), |i| i as u16);
        // Per DEC STD 070 / xterm, HT does NOT reset the Last Column Flag
        self.cursor_moved();
    }

    /// CBT (CSI Z) — move back n tab stops.
    pub fn back_tab(&mut self, n: u16) {
        for _ in 0..n {
            let prev = (0..self.cursor_x as usize)
                .rev()
                .find(|&i| self.tab_stops.get(i).copied().unwrap_or(i % 8 == 0));
            self.cursor_x = prev.map_or(0, |i| i as u16);
        }
        self.cursor_moved();
    }

    /// HTS (ESC H) — set a tab stop at the cursor column.
    pub fn set_tab_stop(&mut self) {
        let col = self.cursor_x as usize;
        if col < self.tab_stops.len() {
            self.tab_stops[col] = true;
        }
    }

    /// TBC (CSI g) — clear the tab stop at the cursor (0) or all (3).
    pub fn clear_tab_stops(&mut self, mode: u16) {
        match mode {
            0 => {
                let col = self.cursor_x as usize;
                if col < self.tab_stops.len() {
                    self.tab_stops[col] = false;
                }
            }
            3 => self.tab_stops.iter_mut().for_each(|s| *s = false),
            _ => {}
        }
    }

    fn advance_line(&mut self) {
        if self.cursor_y == self.scroll_bottom {
            self.scroll_up(1);
        } else if self.cursor_y < self.rows - 1 {
            self.cursor_y += 1;
        }
    }

    fn push_to_scrollback(&mut self, mut row: Row) {
        row.trim_trailing_blanks(self.default_fg, self.default_bg);
        self.scrollback.push_back(row);
        self.bump_content_generation();
        if self.scrollback.len() > self.scrollback_limit {
            // Buffer at its limit: drop the oldest line. All absolute line
            // indices shift up by one — move the selection with its content,
            // or drop it once it reaches the trimmed edge.
            self.scrollback.pop_front();
            if let Some(sel) = &mut self.selection {
                if sel.anchor.line == 0 || sel.end.line == 0 {
                    self.selection = None;
                } else {
                    sel.anchor.line -= 1;
                    sel.end.line -= 1;
                }
            }
            // The band a filter jump leaves is an absolute index like the
            // selection, so it shifts with it: without this it would slide one
            // line per output line and band the row below the one it landed on,
            // which is exactly the line the eye is trying to find. A band on the
            // line that just fell out of the buffer has nothing left to mark.
            if let Some((line, since)) = self.highlight_line {
                // `then_some` would compute `line - 1` before the test and
                // underflow on a band sitting on row 0.
                self.highlight_line = if line > 0 { Some((line - 1, since)) } else { None };
            }
        }
        // Keep a scrolled-up viewport anchored to the SAME content as new lines
        // arrive. The bottom advances by one line on every push (whether the
        // buffer grew or did 1-in/1-out), which would otherwise slide the view
        // one line toward the bottom; bumping the offset cancels that drift.
        // Clamp to the (possibly trimmed) buffer length: once the viewed line
        // reaches the discarded front it can no longer be pinned, and the view
        // settles at the top. scroll_offset == 0 (following the bottom) is left
        // untouched so live output still streams normally.
        if self.scroll_offset > 0 {
            self.scroll_offset = (self.scroll_offset + 1).min(self.scrollback.len() as i32);
        }
    }

    fn scroll_up(&mut self, n: u16) {
        let top = self.scroll_top as usize;
        let bottom = self.scroll_bottom as usize;
        let fill = self.bce_blank();

        for _ in 0..n {
            if top < self.grid.len() {
                let line = self.grid.remove(top);
                if top == 0 && !self.in_alt_screen {
                    self.push_to_scrollback(line);
                }
            }
            let new_line = Row::new(self.cols as usize, &fill);
            let insert_pos = bottom.min(self.grid.len());
            self.grid.insert(insert_pos, new_line);
        }

        // Ensure grid has correct number of rows
        // The blank row is built only when the grid is actually short.
        let (cols, blank) = (self.cols as usize, &self.blank);
        self.grid.resize_with(self.rows as usize, || Row::new(cols, blank));
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn scroll_down(&mut self, n: u16) {
        let top = self.scroll_top as usize;
        let bottom = self.scroll_bottom as usize;
        let fill = self.bce_blank();

        for _ in 0..n {
            if bottom < self.grid.len() {
                self.grid.remove(bottom);
            }
            let new_line = Row::new(self.cols as usize, &fill);
            self.grid.insert(top, new_line);
        }

        // The blank row is built only when the grid is actually short.
        let (cols, blank) = (self.cols as usize, &self.blank);
        self.grid.resize_with(self.rows as usize, || Row::new(cols, blank));
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn set_sgr(&mut self, params: &[u16]) {
        let mut i = 0;
        while i < params.len() {
            match params[i] {
                0 => {
                    self.current_fg = self.default_fg;
                    self.current_bg = self.default_bg;
                    self.reversed = false;
                    self.bold = false;
                    self.dim = false;
                    self.italic = false;
                    self.underline = false;
                    self.strikethrough = false;
                }
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                9 => self.strikethrough = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                29 => self.strikethrough = false,
                // Reverse video is a flag applied at write time (effective_colors),
                // not a physical swap — a swap corrupts colors set while reversed.
                7 => self.reversed = true,
                27 => self.reversed = false,
                30..=37 => {
                    self.current_fg = AnsiColor::from_index((params[i] - 30) as u8).to_rgb();
                }
                38 => {
                    if i + 2 < params.len() && params[i + 1] == 5 {
                        self.current_fg = AnsiColor::from_256(params[i + 2].min(255) as u8);
                        i += 2;
                    } else if i + 4 < params.len() && params[i + 1] == 2 {
                        self.current_fg = [
                            params[i + 2].min(255) as u8,
                            params[i + 3].min(255) as u8,
                            params[i + 4].min(255) as u8,
                        ];
                        i += 4;
                    }
                }
                39 => self.current_fg = self.default_fg,
                40..=47 => {
                    self.current_bg = AnsiColor::from_index((params[i] - 40) as u8).to_rgb();
                }
                48 => {
                    if i + 2 < params.len() && params[i + 1] == 5 {
                        self.current_bg = AnsiColor::from_256(params[i + 2].min(255) as u8);
                        i += 2;
                    } else if i + 4 < params.len() && params[i + 1] == 2 {
                        self.current_bg = [
                            params[i + 2].min(255) as u8,
                            params[i + 3].min(255) as u8,
                            params[i + 4].min(255) as u8,
                        ];
                        i += 4;
                    }
                }
                49 => self.current_bg = self.default_bg,
                90..=97 => {
                    self.current_fg = AnsiColor::from_index((params[i] - 90 + 8) as u8).to_rgb();
                }
                100..=107 => {
                    self.current_bg = AnsiColor::from_index((params[i] - 100 + 8) as u8).to_rgb();
                }
                _ => {}
            }
            i += 1;
        }
    }

    pub fn erase_in_display(&mut self, mode: u16) {
        self.pending_wrap = false;
        self.dirty.store(true, Ordering::Relaxed);
        let fill = self.bce_blank();
        match mode {
            0 => {
                // Erase from cursor to end
                let row = self.cursor_y as usize;
                let col = self.cursor_x as usize;
                if row < self.grid.len() {
                    for c in col..self.grid[row].cells.len() {
                        self.grid[row].cells[c] = fill.clone();
                    }
                    self.grid[row].wrapped = false;
                    for r in (row + 1)..self.grid.len() {
                        for c in 0..self.grid[r].cells.len() {
                            self.grid[r].cells[c] = fill.clone();
                        }
                        self.grid[r].wrapped = false;
                    }
                }
            }
            1 => {
                // Erase from start to cursor
                let row = self.cursor_y as usize;
                let col = self.cursor_x as usize;
                for r in 0..row {
                    if r < self.grid.len() {
                        for c in 0..self.grid[r].cells.len() {
                            self.grid[r].cells[c] = fill.clone();
                        }
                        self.grid[r].wrapped = false;
                    }
                }
                if row < self.grid.len() {
                    for c in 0..=col.min(self.grid[row].cells.len().saturating_sub(1)) {
                        self.grid[row].cells[c] = fill.clone();
                    }
                }
            }
            3 => {
                // ED 3 (xterm): erase the scrollback only — the screen is
                // untouched. Claude Code's /clear emits 2J+3J; aliasing 3J to
                // 2J left stale UI snapshots in the scrollback forever.
                self.scrollback.clear();
                self.reset_scroll();
                self.selection = None;
                self.clear_highlight_line();
            }
            2 => {
                // Erase entire display — push current content to scrollback first
                if !self.in_alt_screen {
                    // Find last row with visible content to avoid trailing blanks
                    // (colored-bg cells are visible content)
                    let default_bg = self.default_bg;
                    let last_content = self.grid.iter().rposition(|row| {
                        row.cells
                            .iter()
                            .any(|c| !c.is_blank() || c.bg != default_bg)
                    });
                    if let Some(last) = last_content {
                        log::debug!(
                            "ED 2/3: pushing {} rows to scrollback (scrollback_len={})",
                            last + 1,
                            self.scrollback.len()
                        );
                        let rows: Vec<Row> = self.grid[..=last].to_vec();
                        for row in rows {
                            self.push_to_scrollback(row);
                        }
                    }
                }
                for row in &mut self.grid {
                    for cell in row.cells.iter_mut() {
                        *cell = fill.clone();
                    }
                    row.wrapped = false;
                }
            }
            _ => {}
        }
    }

    /// Clear the scrollback buffer and the visible screen, cursor back to
    /// top-left. Called when the user hits Ctrl+L: the app answers the key by
    /// clearing its own screen, but the scrollback belongs to Kova and no
    /// escape sequence a shell sends on Ctrl+L (`ESC[H ESC[2J`) touches it.
    /// Blanking the grid here also matters for ordering — the `ED 2` that
    /// follows pushes the visible screen into the scrollback, so it must find
    /// nothing left to push.
    ///
    /// Also drops the title the app set with OSC 0/2: it describes what used to
    /// be on the screen, so leaving it up after a wipe labels an empty pane with
    /// a dead command. The pane falls back to its foreground process or cwd
    /// until something sets a title again. A title the user set by hand
    /// (`custom_title`) is deliberate and survives.
    pub fn clear_scrollback_and_screen(&mut self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.bump_content_generation();
        self.title = None;
        self.scrollback.clear();
        self.reset_scroll();
        self.selection = None;
        self.clear_highlight_line();
        for row in &mut self.grid {
            for cell in row.cells.iter_mut() {
                *cell = self.blank.clone();
            }
            row.wrapped = false;
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.pending_wrap = false;
    }

    pub fn erase_in_line(&mut self, mode: u16) {
        self.pending_wrap = false;
        self.dirty.store(true, Ordering::Relaxed);
        self.touch_row();
        let row = self.cursor_y as usize;
        if row >= self.grid.len() {
            return;
        }
        let fill = self.bce_blank();
        match mode {
            0 => {
                for c in (self.cursor_x as usize)..self.grid[row].cells.len() {
                    self.grid[row].cells[c] = fill.clone();
                }
                self.grid[row].wrapped = false;
            }
            1 => {
                for c in
                    0..=(self.cursor_x as usize).min(self.grid[row].cells.len().saturating_sub(1))
                {
                    self.grid[row].cells[c] = fill.clone();
                }
            }
            2 => {
                for cell in self.grid[row].cells.iter_mut() {
                    *cell = fill.clone();
                }
                self.grid[row].wrapped = false;
            }
            _ => {}
        }
    }

    pub fn cursor_up(&mut self, n: u16) {
        self.pending_wrap = false;
        // Per xterm: a cursor inside the scroll region stops at its top margin
        let limit = if self.cursor_y >= self.scroll_top {
            self.scroll_top
        } else {
            0
        };
        self.cursor_y = self.cursor_y.saturating_sub(n).max(limit);
        self.cursor_moved();
    }

    pub fn cursor_down(&mut self, n: u16) {
        self.pending_wrap = false;
        // Per xterm: a cursor inside the scroll region stops at its bottom margin
        let limit = if self.cursor_y <= self.scroll_bottom {
            self.scroll_bottom
        } else {
            self.rows.saturating_sub(1)
        };
        self.cursor_y = self.cursor_y.saturating_add(n).min(limit);
        self.cursor_moved();
    }

    pub fn cursor_forward(&mut self, n: u16) {
        self.cursor_x = self
            .cursor_x
            .saturating_add(n)
            .min(self.cols.saturating_sub(1));
        self.pending_wrap = false;
        self.cursor_moved();
    }

    pub fn cursor_backward(&mut self, n: u16) {
        self.cursor_x = self.cursor_x.saturating_sub(n);
        self.pending_wrap = false;
        self.cursor_moved();
    }

    pub fn set_cursor_pos(&mut self, row: u16, col: u16) {
        // DECOM: row is relative to the scroll region and clamped inside it
        if self.origin_mode {
            self.cursor_y = (self.scroll_top.saturating_add(row)).min(self.scroll_bottom);
        } else {
            self.cursor_y = row.min(self.rows.saturating_sub(1));
        }
        self.cursor_x = col.min(self.cols.saturating_sub(1));
        self.pending_wrap = false;
        self.cursor_moved();
    }

    /// DECAWM (DEC private mode 7). Disabling autowrap also clears a pending
    /// deferred wrap — there is nothing left to defer.
    pub fn set_auto_wrap(&mut self, on: bool) {
        self.auto_wrap = on;
        if !on {
            self.pending_wrap = false;
        }
    }

    /// CHA/HPA — set the cursor column without touching the row. Routing
    /// this through set_cursor_pos would re-apply the DECOM origin offset to
    /// an already-absolute row.
    pub fn set_cursor_col(&mut self, col: u16) {
        self.cursor_x = col.min(self.cols.saturating_sub(1));
        self.pending_wrap = false;
        self.cursor_moved();
    }

    /// DECOM (DEC private mode 6). Set/reset homes the cursor — to the
    /// region origin when set, to the screen origin when reset.
    pub fn set_origin_mode(&mut self, on: bool) {
        self.origin_mode = on;
        self.cursor_x = 0;
        self.cursor_y = if on { self.scroll_top } else { 0 };
        self.pending_wrap = false;
        self.cursor_moved();
    }

    pub fn save_cursor(&mut self) {
        self.saved_cursor = Some(SavedCursor {
            x: self.cursor_x,
            y: self.cursor_y,
            fg: self.current_fg,
            bg: self.current_bg,
            bold: self.bold,
            dim: self.dim,
            italic: self.italic,
            underline: self.underline,
            strikethrough: self.strikethrough,
            reversed: self.reversed,
            pending_wrap: self.pending_wrap,
            origin_mode: self.origin_mode,
            auto_wrap: self.auto_wrap,
            g0_dec_graphics: self.g0_dec_graphics,
            g1_dec_graphics: self.g1_dec_graphics,
            active_charset_g1: self.active_charset_g1,
        });
    }

    pub fn restore_cursor(&mut self) {
        if let Some(sc) = self.saved_cursor {
            // Clamp: the screen may have shrunk since save_cursor. An
            // out-of-bounds cursor_y makes put_char silently drop all output.
            self.cursor_x = sc.x.min(self.cols.saturating_sub(1));
            self.cursor_y = sc.y.min(self.rows.saturating_sub(1));
            self.current_fg = sc.fg;
            self.current_bg = sc.bg;
            self.bold = sc.bold;
            self.dim = sc.dim;
            self.italic = sc.italic;
            self.underline = sc.underline;
            self.strikethrough = sc.strikethrough;
            self.reversed = sc.reversed;
            self.pending_wrap = sc.pending_wrap && self.cursor_x == self.cols.saturating_sub(1);
            self.origin_mode = sc.origin_mode;
            self.auto_wrap = sc.auto_wrap;
            self.g0_dec_graphics = sc.g0_dec_graphics;
            self.g1_dec_graphics = sc.g1_dec_graphics;
            self.active_charset_g1 = sc.active_charset_g1;
        }
    }

    /// IL — Insert Line(s). Per ECMA-48 / xterm: only effective when the cursor
    /// is within the scroll region. Shifts lines [cursor_y .. scroll_bottom]
    /// downward by `n` (clamped), filling with blanks. Cursor moves to column 0.
    pub fn insert_lines(&mut self, n: u16) {
        let row = self.cursor_y;
        if row < self.scroll_top || row > self.scroll_bottom {
            return;
        }
        self.touch_row();
        let max_n = self.scroll_bottom - row + 1;
        let n = n.min(max_n);
        let row_u = row as usize;
        let bottom_u = self.scroll_bottom as usize;
        let fill = self.bce_blank();
        for _ in 0..n {
            if bottom_u < self.grid.len() {
                self.grid.remove(bottom_u);
            }
            self.grid.insert(row_u, Row::new(self.cols as usize, &fill));
        }
        // The blank row is built only when the grid is actually short.
        let (cols, blank) = (self.cols as usize, &self.blank);
        self.grid.resize_with(self.rows as usize, || Row::new(cols, blank));
        self.cursor_x = 0;
        self.pending_wrap = false;
        self.cursor_moved();
    }

    /// DL — Delete Line(s). Per ECMA-48 / xterm: only effective when the cursor
    /// is within the scroll region. Removes `n` lines starting at cursor_y,
    /// shifting lines below up and appending blanks at scroll_bottom.
    /// Cursor moves to column 0.
    pub fn delete_lines(&mut self, n: u16) {
        let row = self.cursor_y;
        if row < self.scroll_top || row > self.scroll_bottom {
            return;
        }
        self.touch_row();
        let max_n = self.scroll_bottom - row + 1;
        let n = n.min(max_n);
        let row_u = row as usize;
        let bottom_u = self.scroll_bottom as usize;
        let fill = self.bce_blank();
        for _ in 0..n {
            if row_u < self.grid.len() {
                self.grid.remove(row_u);
            }
            let insert_pos = bottom_u.min(self.grid.len());
            self.grid
                .insert(insert_pos, Row::new(self.cols as usize, &fill));
        }
        // The blank row is built only when the grid is actually short.
        let (cols, blank) = (self.cols as usize, &self.blank);
        self.grid.resize_with(self.rows as usize, || Row::new(cols, blank));
        self.cursor_x = 0;
        self.pending_wrap = false;
        self.cursor_moved();
    }

    pub fn delete_chars(&mut self, n: u16) {
        // Per xterm/DEC STD 070, DCH resets the Last Column Flag (pending wrap),
        // like erase_chars. Otherwise a tail edit on an exactly-full row makes
        // the next print wrap spuriously — at the bottom row it scrolls the
        // whole alt grid up by one, unmodeled by the app.
        self.pending_wrap = false;
        self.touch_row();
        let row = self.cursor_y as usize;
        let col = self.cursor_x as usize;
        let fill = self.bce_blank();
        if row < self.grid.len() {
            // Past the cells right of the cursor, another round only removes
            // a fill cell to push it back: `n` from the sequence is bounded
            // there, so a huge count costs one row, not n shifts of it.
            let n = (n as usize).min(self.grid[row].cells.len().saturating_sub(col));
            for _ in 0..n {
                if col < self.grid[row].cells.len() {
                    self.grid[row].cells.remove(col);
                    self.grid[row].cells.push(fill.clone());
                }
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn insert_chars(&mut self, n: u16) {
        // Per xterm/DEC STD 070, ICH resets the Last Column Flag (pending wrap),
        // like erase_chars — see delete_chars for the spurious-scroll failure.
        self.pending_wrap = false;
        self.touch_row();
        let row = self.cursor_y as usize;
        let col = self.cursor_x as usize;
        let fill = self.bce_blank();
        if row < self.grid.len() {
            let cells = &mut self.grid[row].cells;
            // Same bound as `delete_chars`: once every cell from the cursor
            // on is a fill cell, another round changes nothing.
            let n = (n as usize).min(cells.len().saturating_sub(col));
            for _ in 0..n {
                if col < cells.len() {
                    cells.pop();
                    cells.insert(col, fill.clone());
                }
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn erase_chars(&mut self, n: u16) {
        self.pending_wrap = false;
        self.touch_row();
        let row = self.cursor_y as usize;
        let col = self.cursor_x as usize;
        let fill = self.bce_blank();
        if row < self.grid.len() {
            for i in 0..n as usize {
                if col + i < self.grid[row].cells.len() {
                    self.grid[row].cells[col + i] = fill.clone();
                }
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        let max_row = self.rows.saturating_sub(1);
        let bottom_clamped = bottom.min(max_row);
        // Per DEC VT spec: an invalid region (top >= bottom) resets to full screen.
        if top >= bottom_clamped {
            self.scroll_top = 0;
            self.scroll_bottom = max_row;
        } else {
            self.scroll_top = top;
            self.scroll_bottom = bottom_clamped;
        }
        self.cursor_x = 0;
        self.cursor_y = if self.origin_mode { self.scroll_top } else { 0 };
        self.pending_wrap = false;
        self.cursor_moved();
    }

    pub fn scroll_up_region(&mut self, n: u16) {
        self.scroll_up(n);
    }

    pub fn scroll_down_region(&mut self, n: u16) {
        self.scroll_down(n);
    }

    pub fn enter_alt_screen(&mut self) {
        if self.in_alt_screen {
            return;
        }
        self.in_alt_screen = true;
        self.alt_cursor = Some((self.cursor_x, self.cursor_y));
        let alt_grid = std::mem::replace(
            &mut self.grid,
            (0..self.rows as usize)
                .map(|_| Row::new(self.cols as usize, &self.blank))
                .collect(),
        );
        self.alt_grid = Some(alt_grid);
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.pending_wrap = false;
        self.reset_scroll();
        self.selection = None;
        self.clear_highlight_line();
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn leave_alt_screen(&mut self) {
        if !self.in_alt_screen {
            return;
        }
        self.in_alt_screen = false;
        if let Some(grid) = self.alt_grid.take() {
            self.grid = grid;
        }
        if let Some((x, y)) = self.alt_cursor.take() {
            // Clamp: the screen may have been resized while in alt screen
            self.cursor_x = x.min(self.cols.saturating_sub(1));
            self.cursor_y = y.min(self.rows.saturating_sub(1));
        }
        self.pending_wrap = false;
        self.reset_scroll();
        self.selection = None;
        self.clear_highlight_line();
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn cursor_moved(&self) {
        // In a parser batch, once is enough: nobody reads the epoch or the
        // flag before the batch releases the write lock, and readers only
        // compare the epoch with the last value they saw.
        if self.in_batch.load(Ordering::Relaxed) {
            if self.batch_moved.load(Ordering::Relaxed) {
                return;
            }
            self.batch_moved.store(true, Ordering::Relaxed);
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.cursor_move_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// The parser is about to replay a batch of operations under the write
    /// lock (`VteHandler::apply_ops`): cursor moves are counted once.
    pub(crate) fn begin_batch(&self) {
        self.in_batch.store(true, Ordering::Relaxed);
        self.batch_moved.store(false, Ordering::Relaxed);
    }

    pub(crate) fn end_batch(&self) {
        self.in_batch.store(false, Ordering::Relaxed);
        self.batch_moved.store(false, Ordering::Relaxed);
    }

    /// The flags the renderer reads without taking this terminal's lock.
    pub fn signals(&self) -> TermSignals {
        TermSignals {
            dirty: self.dirty.clone(),
            cursor_move_epoch: self.cursor_move_epoch.clone(),
            sync: self.sync.clone(),
        }
    }

    pub fn scroll_offset(&self) -> i32 {
        self.scroll_offset
    }

    pub fn reset_scroll(&mut self) {
        self.scroll_offset = 0;
        self.user_scrolled = false;
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Blank cell used by erase ops and scrolled-in lines. Per xterm BCE
    /// (back-color erase), erased cells take the CURRENT SGR background,
    /// not the default. Identical to `blank` when no background is set.
    fn bce_blank(&self) -> Cell {
        // Same background printed cells get (bold/dim applied to the logical
        // fg before a reverse swap) — erased and printed cells must match.
        let (_, bg) = self.effective_colors();
        if bg == self.blank.bg {
            self.blank.clone()
        } else {
            Cell {
                c: ' ',
                cluster: None,
                fg: self.blank.fg,
                bg,
                hyperlink_id: 0,
                attrs: CellAttrs::empty(),
            }
        }
    }

    /// Raise the pane's bell flag. Reached by a BEL in the byte stream and by
    /// the IPC `bell` command — the hook-side twin of `mark_command_completed`,
    /// for the same reason: a BEL printed on a tty the app is writing to can
    /// terminate one of the app's OSC sequences (title, hyperlink) early.
    pub fn ring_bell(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.bell.store(true, Relaxed);
        self.dirty.store(true, Relaxed);
    }

    /// Light the "finished command" indicator: unread until the pane is
    /// looked at. Reached by OSC 133;D from the shell and by the IPC
    /// `mark-completed` command, which Claude Code's `Stop` hook uses instead
    /// of printing 133;D on the tty — a byte stream written there interleaves
    /// with the app's own output and can split one of its escape sequences.
    pub fn mark_command_completed(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.command_completed.store(true, Relaxed);
        self.completion_seen.store(false, Relaxed);
        self.command_running.store(false, Relaxed);
        self.dirty.store(true, Relaxed);
    }

    /// A new command or turn began: the previous "finished" no longer answers
    /// `wait-for-completion`. What OSC 133;C does to the flag, reached by the
    /// IPC `mark-started` command.
    pub fn mark_command_started(&self) {
        self.command_completed
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Soft reset: restore rendering-critical state to sane defaults without
    /// clearing grid content or scrollback. Fixes persistent display corruption
    /// (wrong scroll region, hidden cursor, stuck SGR attributes).
    pub fn soft_reset(&mut self) {
        self.pending_wrap = false;
        self.g0_dec_graphics = false;
        self.g1_dec_graphics = false;
        self.active_charset_g1 = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.cursor_visible = true;
        self.origin_mode = false;
        self.auto_wrap = true;
        self.insert_mode = false;
        self.current_fg = self.default_fg;
        self.current_bg = self.default_bg;
        self.reversed = false;
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.strikethrough = false;
        self.sync.end();
        self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Mark the cursor row as addressed by the app (see `rows_touched`).
    #[inline]
    fn touch_row(&mut self) {
        if let Some(t) = self.rows_touched.get_mut(self.cursor_y as usize) {
            *t = true;
        }
    }

    /// Restart row-coverage tracking. Called whenever the PTY winsize changes
    /// (real resize, repaint nudge, nudge restore) so `row_coverage` measures
    /// how much of the screen the app repainted since that event.
    pub fn reset_rows_touched(&mut self) {
        self.rows_touched.iter_mut().for_each(|t| *t = false);
    }

    /// Fraction of screen rows the app addressed since the last winsize change.
    pub fn row_coverage(&self) -> f32 {
        if self.rows_touched.is_empty() {
            return 0.0;
        }
        let touched = self.rows_touched.iter().filter(|&&t| t).count();
        touched as f32 / self.rows_touched.len() as f32
    }

    /// Largest run of fully-blank rows strictly between the first and last
    /// rows with content, if it spans at least `min_rows`. This is the "hole"
    /// signature: a differential TUI cleared the screen then skipped rows it
    /// wrongly believed unchanged. A row counts as content if any cell has a
    /// glyph, a cluster, a non-default background (BCE), or text attributes
    /// (an underlined space renders a rule).
    pub fn interior_blank_band(&self, min_rows: usize) -> Option<(usize, usize)> {
        let blank_row = |row: &Row| {
            row.cells.iter().all(|c| {
                c.c == ' ' && c.cluster.is_none() && c.bg == self.default_bg && c.attrs.is_empty()
            })
        };
        let blanks: Vec<bool> = self.grid.iter().map(|r| blank_row(r)).collect();
        let first = blanks.iter().position(|&b| !b)?;
        let last = blanks.iter().rposition(|&b| !b)?;
        let mut best: Option<(usize, usize)> = None;
        let mut run_start: Option<usize> = None;
        for i in first..=last {
            if blanks[i] {
                run_start.get_or_insert(i);
            } else if let Some(start) = run_start.take() {
                let len = i - start;
                if len >= min_rows && best.map_or(true, |(s, e)| e - s + 1 < len) {
                    best = Some((start, i - 1));
                }
            }
        }
        best
    }

    pub fn resize(&mut self, new_cols: u16, new_rows: u16) {
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        // Reflow rebuilds the scrollback/grid — absolute line indices held by
        // the selection no longer point at the same content.
        self.selection = None;
        self.clear_highlight_line();
        self.bump_content_generation();
        self.rows_touched = vec![false; new_rows as usize];

        let old_cols = self.cols;
        self.cols = new_cols;
        self.rows = new_rows;

        // Tab stops follow the width (default stops for new columns)
        if (new_cols as usize) < self.tab_stops.len() {
            self.tab_stops.truncate(new_cols as usize);
        } else {
            let from = self.tab_stops.len();
            self.tab_stops
                .extend((from..new_cols as usize).map(|i| i % 8 == 0));
        }

        // Alt screen: the visible (alt) grid is truncated/padded — TUIs fully
        // repaint on SIGWINCH. The scrollback is still reflowed so it doesn't
        // sit at a stale width when the primary screen returns.
        if self.in_alt_screen {
            if new_cols != old_cols && !self.scrollback.is_empty() {
                let sb: Vec<Row> = self.scrollback.drain(..).collect();
                let mut reflowed =
                    Self::reflow_rows(sb, old_cols as usize, new_cols as usize, &self.blank);
                for row in reflowed.iter_mut() {
                    row.trim_trailing_blanks(self.default_fg, self.default_bg);
                }
                self.scrollback = reflowed.into();
            }
            for row in &mut self.grid {
                row.cells.resize(new_cols as usize, self.blank.clone());
            }
            let nr = new_rows as usize;
            self.grid
                .resize(nr, Row::new(new_cols as usize, &self.blank));

            // alt_grid holds the SAVED PRIMARY screen here. When shrinking,
            // drop rows from the TOP into scrollback (the bottom holds the
            // shell prompt the user returns to) and shift the saved cursor.
            if let Some(ref mut alt_grid) = self.alt_grid {
                for row in alt_grid.iter_mut() {
                    row.cells.resize(new_cols as usize, self.blank.clone());
                }
                // Drop blank rows from the bottom first (below the saved
                // cursor) — pushing them from the top would bury the prompt
                // in the scrollback under empty lines.
                let default_bg = self.default_bg;
                while alt_grid.len() > nr {
                    let saved_y = self.alt_cursor.map_or(0, |(_, y)| y as usize);
                    let is_blank_row = alt_grid
                        .last()
                        .map(|row| row.cells.iter().all(|c| c.is_blank() && c.bg == default_bg))
                        .unwrap_or(true);
                    if is_blank_row && alt_grid.len() > saved_y + 1 {
                        alt_grid.pop();
                    } else {
                        break;
                    }
                }
                while alt_grid.len() > nr {
                    let mut line = alt_grid.remove(0);
                    line.trim_trailing_blanks(self.default_fg, self.default_bg);
                    self.scrollback.push_back(line);
                    if let Some((_, ref mut y)) = self.alt_cursor {
                        *y = y.saturating_sub(1);
                    }
                }
                while self.scrollback.len() > self.scrollback_limit {
                    self.scrollback.pop_front();
                }
                // Growing: pull rows back from the scrollback into the top of
                // the saved primary grid (mirror of the shrink path)
                let mut pulled: Vec<Row> = Vec::new();
                while alt_grid.len() + pulled.len() < nr {
                    if let Some(mut row) = self.scrollback.pop_back() {
                        row.cells.resize(new_cols as usize, self.blank.clone());
                        pulled.push(row);
                    } else {
                        break;
                    }
                }
                if !pulled.is_empty() {
                    let count = pulled.len() as u16;
                    pulled.reverse();
                    alt_grid.splice(0..0, pulled);
                    if let Some((_, ref mut y)) = self.alt_cursor {
                        *y = (*y + count).min(new_rows.saturating_sub(1));
                    }
                }
                alt_grid.resize(nr, Row::new(new_cols as usize, &self.blank));
            }

            self.cursor_x = self.cursor_x.min(new_cols.saturating_sub(1));
            self.cursor_y = self.cursor_y.min(new_rows.saturating_sub(1));
            self.pending_wrap = false;
            self.scroll_top = 0;
            self.scroll_bottom = new_rows.saturating_sub(1);
            self.reset_scroll();
            self.dirty.store(true, Ordering::Relaxed);
            return;
        }

        let nr = new_rows as usize;
        if new_cols != old_cols {
            // --- Reflow: scrollback + grid as ONE logical stream, so lines
            // that wrap across the scrollback/grid boundary stay joined.
            // Reflowing them separately severed those lines permanently. ---
            let cursor_row = self.cursor_y as usize;
            let cursor_col = self.cursor_x as usize;

            let sb: Vec<Row> = self.scrollback.drain(..).collect();
            let sb_len = sb.len();
            let mut stream: Vec<Row> = sb;
            stream.extend(std::mem::take(&mut self.grid));
            let cursor_stream_row = sb_len + cursor_row;

            // Cursor as (logical line index, offset within that line) over
            // the unified stream. Trimmed wrapped rows count as old_cols —
            // rows_to_logical_lines pads them back before joining.
            let mut logical_line_idx: usize = 0;
            let mut offset_in_logical: usize = 0;
            let mut line_start_row: usize = 0;
            {
                let mut cells_in_current_logical: usize = 0;
                for (i, row) in stream.iter().enumerate() {
                    if i == cursor_stream_row {
                        offset_in_logical = cells_in_current_logical + cursor_col;
                        break;
                    }
                    let effective_len = if row.wrapped && row.cells.len() < old_cols as usize {
                        old_cols as usize
                    } else {
                        row.cells.len()
                    };
                    cells_in_current_logical += effective_len;
                    if !row.wrapped {
                        logical_line_idx += 1;
                        cells_in_current_logical = 0;
                        line_start_row = i + 1;
                    }
                }
            }

            // Snapshot the cursor's logical line (same per-row padding as
            // rows_to_logical_lines) to replay the chunking for relocation
            let cursor_line_cells: Vec<Cell> = {
                let mut cells: Vec<Cell> = Vec::new();
                let mut j = line_start_row;
                while j < stream.len() {
                    let row = &stream[j];
                    let mut rc: Vec<Cell> = row.cells.clone();
                    if row.wrapped && rc.len() < old_cols as usize {
                        rc.resize(old_cols as usize, self.blank.clone());
                    }
                    cells.extend(rc);
                    if !row.wrapped {
                        break;
                    }
                    j += 1;
                }
                cells
            };

            let mut reflowed =
                Self::reflow_rows(stream, old_cols as usize, new_cols as usize, &self.blank);

            // Locate the cursor: first row of its logical line in the
            // reflowed stream + pad-aware offset within the line
            let (row_within, col_within) = Self::locate_in_wrapped_line(
                &cursor_line_cells,
                new_cols as usize,
                offset_in_logical,
                &self.blank,
            );
            let line_first_row = {
                let mut ll = 0;
                let mut i = 0;
                while i < reflowed.len() && ll < logical_line_idx {
                    if !reflowed[i].wrapped {
                        ll += 1;
                    }
                    i += 1;
                }
                i
            };
            let cursor_new_row =
                (line_first_row + row_within).min(reflowed.len().saturating_sub(1));
            let new_cx: u16 = (col_within as u16).min(new_cols.saturating_sub(1));

            // Drop trailing blank rows before splitting — otherwise they
            // count against new_rows and push visible content into the
            // scrollback while blank rows stay on screen.
            let default_bg = self.default_bg;
            while reflowed.len() > nr {
                let is_blank = reflowed
                    .last()
                    .map(|row| row.cells.iter().all(|c| c.is_blank() && c.bg == default_bg))
                    .unwrap_or(true);
                if is_blank && reflowed.len() > cursor_new_row + 1 {
                    reflowed.pop();
                } else {
                    break;
                }
            }

            // Split: the grid takes the bottom new_rows rows of the stream,
            // but never starts below the cursor (it must stay on screen).
            let mut grid_start = reflowed.len().saturating_sub(nr);
            if cursor_new_row < grid_start {
                grid_start = cursor_new_row;
            }
            let mut grid: Vec<Row> = reflowed.split_off(grid_start);
            // Cursor pinned above the natural bottom: drop blank bottom rows,
            // then truncate, to fit new_rows
            let cursor_in_grid = cursor_new_row - grid_start;
            while grid.len() > nr {
                let is_blank = grid
                    .last()
                    .map(|row| row.cells.iter().all(|c| c.is_blank() && c.bg == default_bg))
                    .unwrap_or(true);
                if !is_blank && grid.len() <= cursor_in_grid + 1 {
                    break;
                }
                grid.pop();
            }
            grid.truncate(nr);
            Self::pad_grid_rows(&mut grid, new_cols as usize, &self.blank);
            while grid.len() < nr {
                grid.push(Row::new(new_cols as usize, &self.blank));
            }

            // Rows above the split become the scrollback (trimmed for RAM)
            for row in reflowed.iter_mut() {
                row.trim_trailing_blanks(self.default_fg, self.default_bg);
            }
            self.scrollback = reflowed.into();
            self.grid = grid;
            self.cursor_y = (cursor_in_grid.min(nr.saturating_sub(1))) as u16;
            self.cursor_x = new_cx;
        } else {
            // --- Rows-only resize ---
            // Remove blank rows from bottom first (colored-bg rows are content)
            let default_bg = self.default_bg;
            while self.grid.len() > nr {
                let is_blank = self
                    .grid
                    .last()
                    .map(|row| row.cells.iter().all(|c| c.is_blank() && c.bg == default_bg))
                    .unwrap_or(true);
                if is_blank && self.grid.len() > self.cursor_y as usize + 1 {
                    self.grid.pop();
                } else {
                    break;
                }
            }
            // Push excess top rows into scrollback
            while self.grid.len() > nr {
                let mut line = self.grid.remove(0);
                line.trim_trailing_blanks(self.default_fg, self.default_bg);
                self.scrollback.push_back(line);
                self.cursor_y = self.cursor_y.saturating_sub(1);
            }
            // Pull rows back from scrollback (O(n) via collect + splice)
            let mut pulled: Vec<Row> = Vec::new();
            while self.grid.len() + pulled.len() < nr {
                if let Some(mut row) = self.scrollback.pop_back() {
                    row.cells.resize(new_cols as usize, self.blank.clone());
                    pulled.push(row);
                } else {
                    break;
                }
            }
            if !pulled.is_empty() {
                let count = pulled.len();
                pulled.reverse();
                self.grid.splice(0..0, pulled);
                self.cursor_y =
                    ((self.cursor_y as usize + count).min(new_rows as usize - 1)) as u16;
            }
            // Add blank rows if still needed
            while self.grid.len() < nr {
                self.grid.push(Row::new(new_cols as usize, &self.blank));
            }
        }

        // Clamp cursor
        self.cursor_x = self.cursor_x.min(new_cols.saturating_sub(1));
        self.cursor_y = self.cursor_y.min(new_rows.saturating_sub(1));
        self.pending_wrap = false;

        // Reset scroll region
        self.scroll_top = 0;
        self.scroll_bottom = new_rows.saturating_sub(1);
        self.reset_scroll();

        // Resize alt grid (no reflow)
        if let Some(ref mut alt_grid) = self.alt_grid {
            for row in alt_grid.iter_mut() {
                row.cells.resize(new_cols as usize, self.blank.clone());
            }
            alt_grid.resize(nr, Row::new(new_cols as usize, &self.blank));
        }

        // Trim scrollback
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }

        self.dirty.store(true, Ordering::Relaxed);
    }

    // --- Reflow helpers ---

    /// Concatenate consecutive wrapped rows into logical lines.
    /// `old_cols` is used to pad trimmed wrapped rows back to full width
    /// so that column positions stay aligned across concatenated rows.
    fn rows_to_logical_lines(rows: Vec<Row>, old_cols: usize, blank: &Cell) -> Vec<Vec<Cell>> {
        let mut lines: Vec<Vec<Cell>> = Vec::new();
        let mut current: Vec<Cell> = Vec::new();
        for row in rows {
            if row.wrapped && row.cells.len() < old_cols {
                // Row was trimmed (shrink_to_fit) — pad back to old_cols
                // so the next row's content starts at the right column offset.
                let mut cells = row.cells;
                cells.resize(old_cols, blank.clone());
                current.extend(cells);
            } else {
                current.extend(row.cells);
            }
            if !row.wrapped {
                lines.push(current);
                current = Vec::new();
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        lines
    }

    /// Wrap a logical line to new_cols, trimming trailing blanks.
    /// A cell only counts as blank when it is visually indistinguishable from
    /// the default blank — colored-bg spaces (BCE fills, painted bands) are
    /// content and must survive reflow.
    ///
    /// Rows come out unpadded, each allocated to its exact length: most of
    /// them go to the scrollback, where padding to `new_cols` was only trimmed
    /// off again (and the vector shrunk, a second allocation). The caller pads
    /// the rows that land in the grid (`pad_grid_rows`). Padding adds `blank`
    /// cells, which trimming removes, so the scrollback rows are the same.
    fn wrap_logical_line(cells: Vec<Cell>, new_cols: usize, blank: &Cell) -> Vec<Row> {
        // Trim trailing blank cells. '\0' continuations are content — see
        // trim_trailing_blanks.
        let len = cells
            .iter()
            .rposition(|c| c.c != ' ' || c.cluster.is_some() || c.bg != blank.bg)
            .map_or(0, |i| i + 1);

        if len == 0 {
            // Entirely blank logical line → single blank row (hard newline)
            return vec![Row { cells: Vec::new(), wrapped: false }];
        }

        let trimmed = &cells[..len];
        let mut rows: Vec<Row> = Vec::new();
        // One scratch row for the whole line; each emitted row is a clone of
        // it, which allocates exactly its length.
        let mut current: Vec<Cell> = Vec::with_capacity(new_cols);
        let mut i = 0;
        while i < trimmed.len() {
            // A wide char occupies (base, '\0' continuation) — never split
            // the pair across a row boundary
            let pair = trimmed[i].c != '\0' && i + 1 < trimmed.len() && trimmed[i + 1].c == '\0';
            let needed = if pair { 2 } else { 1 };
            if current.len() + needed > new_cols {
                if needed > new_cols {
                    // Wide char wider than the whole row: drop it
                    i += 2;
                    continue;
                }
                rows.push(Row {
                    cells: current.clone(),
                    wrapped: true,
                });
                current.clear();
            }
            current.push(trimmed[i].clone());
            if pair {
                current.push(trimmed[i + 1].clone());
            }
            i += needed;
        }
        if !current.is_empty() || rows.is_empty() {
            rows.push(Row {
                cells: current.clone(),
                wrapped: true,
            });
        }
        // Last row of a logical line is not wrapped (it ends with a hard newline)
        if let Some(last) = rows.last_mut() {
            last.wrapped = false;
        }
        rows
    }

    /// Bring reflowed rows that land in the grid to the full width, as the
    /// grid always holds them (`wrap_logical_line` leaves them unpadded).
    fn pad_grid_rows(grid: &mut [Row], cols: usize, blank: &Cell) {
        for row in grid {
            if row.cells.len() < cols {
                row.cells.resize(cols, blank.clone());
            }
        }
    }

    /// Locate original cell index `target` of a logical line in the output
    /// of wrap_logical_line, replaying the SAME pair-aware chunking (with
    /// its pad cells at wide-pair row boundaries). Returns
    /// (row_within_line, col). Walking the reflowed rows by raw lengths is
    /// wrong: pads shift every later cell by one.
    fn locate_in_wrapped_line(
        cells: &[Cell],
        new_cols: usize,
        target: usize,
        blank: &Cell,
    ) -> (usize, usize) {
        let len = cells
            .iter()
            .rposition(|c| c.c != ' ' || c.cluster.is_some() || c.bg != blank.bg)
            .map_or(0, |i| i + 1);
        let cols = new_cols.max(1);
        let mut row = 0usize;
        let mut col = 0usize;
        let mut i = 0usize;
        while i < len {
            let pair = cells[i].c != '\0' && i + 1 < len && cells[i + 1].c == '\0';
            let needed = if pair { 2 } else { 1 };
            if col + needed > cols {
                if needed > cols {
                    if target == i || target == i + 1 {
                        return (row, col.min(cols - 1));
                    }
                    i += 2;
                    continue;
                }
                row += 1;
                col = 0;
            }
            if target == i || (pair && target == i + 1) {
                return (row, col);
            }
            col += needed;
            i += needed;
        }
        // Cursor in the trimmed trailing blanks: stay on the line's last row
        let extra = target.saturating_sub(len);
        (row, (col + extra).min(cols - 1))
    }

    /// Reflow a set of rows to new column width.
    /// `old_cols` is the previous column width, used to re-pad trimmed wrapped rows.
    fn reflow_rows(rows: Vec<Row>, old_cols: usize, new_cols: usize, blank: &Cell) -> Vec<Row> {
        let logical = Self::rows_to_logical_lines(rows, old_cols, blank);
        let mut result = Vec::new();
        for line in logical {
            result.extend(Self::wrap_logical_line(line, new_cols, blank));
        }
        result
    }

    // --- Compact reflow helpers ---

    pub fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.cursor_y == self.scroll_top {
            // scroll_down sets dirty internally
            self.scroll_down(1);
        } else if self.cursor_y > 0 {
            self.cursor_y -= 1;
            self.cursor_moved();
        }
    }

    // --- Selection ---

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// Estimated heap bytes used by this terminal (grid + scrollback + alt_grid).
    pub fn mem_bytes(&self) -> usize {
        let cell_size = std::mem::size_of::<Cell>();
        let row_overhead = std::mem::size_of::<Row>();
        let row_bytes = |rows: &[Row]| -> usize {
            rows.iter()
                .map(|r| row_overhead + r.cells.capacity() * cell_size)
                .sum::<usize>()
        };
        let grid = row_bytes(&self.grid);
        let sb: usize = self
            .scrollback
            .iter()
            .map(|r| row_overhead + r.cells.capacity() * cell_size)
            .sum();
        let alt = self.alt_grid.as_ref().map(|g| row_bytes(g)).unwrap_or(0);
        grid + sb + alt
    }

    pub fn row_at(&self, abs_line: usize) -> Option<Cow<'_, Row>> {
        let sb_len = self.scrollback.len();
        if abs_line < sb_len {
            Some(Cow::Borrowed(&self.scrollback[abs_line]))
        } else {
            self.grid.get(abs_line - sb_len).map(Cow::Borrowed)
        }
    }

    /// Returns (start_col, end_col) of the word at the given position.
    /// A "word" is a contiguous run of non-whitespace, non-delimiter characters,
    /// or a single delimiter/whitespace.
    pub fn word_bounds_at(&self, pos: GridPos) -> (u16, u16) {
        let Some(row) = self.row_at(pos.line) else {
            return (pos.col, pos.col);
        };
        let cells = &row.cells;
        let col = pos.col as usize;
        if col >= cells.len() {
            return (pos.col, pos.col);
        }

        let ch = cells[col].c;
        let is_word_char = |c: char| -> bool {
            c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/' || c == '~'
        };

        if is_word_char(ch) {
            let mut start = col;
            while start > 0 && is_word_char(cells[start - 1].c) {
                start -= 1;
            }
            let mut end = col;
            while end + 1 < cells.len() && is_word_char(cells[end + 1].c) {
                end += 1;
            }
            (start as u16, end as u16)
        } else {
            // Single non-word char (space, delimiter) — select just that char
            (pos.col, pos.col)
        }
    }

    fn ordered_selection(&self) -> Option<(GridPos, GridPos)> {
        let sel = self.selection.as_ref()?;
        if (sel.anchor.line, sel.anchor.col) <= (sel.end.line, sel.end.col) {
            Some((sel.anchor, sel.end))
        } else {
            Some((sel.end, sel.anchor))
        }
    }

    /// The columns of `abs_line` the selection covers, inclusive and clipped
    /// to the row: what `is_selected` answers cell by cell, in one call.
    pub fn selected_cols(&self, abs_line: usize) -> Option<(u16, u16)> {
        let (start, end) = self.ordered_selection()?;
        if abs_line < start.line || abs_line > end.line || self.cols == 0 {
            return None;
        }
        let lo = if abs_line == start.line { start.col } else { 0 };
        let hi = if abs_line == end.line { end.col } else { u16::MAX };
        let hi = hi.min(self.cols - 1);
        (lo <= hi).then_some((lo, hi))
    }

    pub fn is_selected(&self, abs_line: usize, col: u16) -> bool {
        let Some((start, end)) = self.ordered_selection() else {
            return false;
        };
        if abs_line < start.line || abs_line > end.line {
            return false;
        }
        if start.line == end.line {
            col >= start.col && col <= end.col
        } else if abs_line == start.line {
            col >= start.col
        } else if abs_line == end.line {
            col <= end.col
        } else {
            true
        }
    }

    pub fn selected_text(&self) -> String {
        let Some((start, end)) = self.ordered_selection() else {
            return String::new();
        };
        let mut result = String::new();
        for line_idx in start.line..=end.line {
            let Some(row) = self.row_at(line_idx) else {
                continue;
            };
            let cells = &row.cells;
            if cells.is_empty() {
                // Blank scrollback row (trimmed) — treat as empty line
                if line_idx < end.line && !row.wrapped {
                    result.push('\n');
                }
                continue;
            }
            // A tag line is punctuation for the renderer, never part of the message it
            // labels: swept over by a selection, it would land in the paste.
            if paste_block::is_marker_line(cells, self.default_fg) {
                continue;
            }
            let col_start = if line_idx == start.line {
                start.col as usize
            } else {
                0
            };
            let col_end = if line_idx == end.line {
                (end.col as usize).min(cells.len() - 1)
            } else {
                cells.len() - 1
            };
            if col_start <= col_end {
                let text: String = cells[col_start..=col_end]
                    .iter()
                    .map(|c| {
                        if let Some(ref cluster) = c.cluster {
                            cluster.to_string()
                        } else if c.c == '\0' {
                            String::new()
                        } else {
                            c.c.to_string()
                        }
                    })
                    .collect();
                result.push_str(text.trim_end());
            }
            // Only insert newline if this row is NOT soft-wrapped
            if line_idx < end.line && !row.wrapped {
                result.push('\n');
            }
        }
        result
    }

    /// Like selected_text() but joins consecutive non-empty lines with a space.
    /// Empty lines (paragraph breaks) are preserved as newlines.
    pub fn selected_text_joined(&self) -> String {
        let raw = self.selected_text();
        if raw.is_empty() {
            return raw;
        }
        let mut result = String::new();
        let mut prev_blank = false;
        for (i, line) in raw.split('\n').enumerate() {
            if i == 0 {
                result.push_str(line);
                prev_blank = line.trim().is_empty();
                continue;
            }
            if line.trim().is_empty() {
                // Empty line = paragraph break (collapse consecutive blanks)
                if !prev_blank {
                    result.push('\n');
                    result.push('\n');
                }
                prev_blank = true;
            } else if prev_blank {
                result.push_str(line);
                prev_blank = false;
            } else {
                // Consecutive non-empty lines → join with space
                result.push(' ');
                result.push_str(line.trim_start());
                prev_blank = false;
            }
        }
        // Collapse runs of multiple spaces into a single space
        let mut prev_space = false;
        result.retain(|c| {
            if c == ' ' {
                if prev_space {
                    return false;
                }
                prev_space = true;
            } else {
                prev_space = false;
            }
            true
        });
        result
    }

    pub fn clear_selection(&mut self) {
        if self.selection.is_some() {
            self.selection = None;
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Grid position under a point, in pixels relative to the pane's text origin
    /// (pane x + horizontal padding, pane y). None above the grid, left of it, or
    /// below the last row; a column past the right edge clamps to the last column.
    pub fn grid_pos_at(&self, rel_x: f32, rel_y: f32, cell_w: f32, cell_h: f32) -> Option<GridPos> {
        let y_offset = self.y_offset_rows();
        let col = (rel_x / cell_w).floor() as i32;
        let visible_row = (rel_y / cell_h).floor() as i32 - y_offset as i32;

        if visible_row < 0 || col < 0 {
            return None;
        }
        let col = (col as u16).min(self.cols.saturating_sub(1));
        let visible_row = visible_row as usize;
        if visible_row >= self.rows as usize {
            return None;
        }

        let abs_line = (self.scrollback_len() as i64 - self.scroll_offset() as i64
            + visible_row as i64) as usize;
        Some(GridPos {
            line: abs_line,
            col,
        })
    }

    /// 1-based (col, row) for SGR mouse reports under the same point as
    /// [`grid_pos_at`](Self::grid_pos_at). Past the right or bottom edge clamps
    /// to the last cell; above or left of the grid is None.
    pub fn sgr_cell_at(
        &self,
        rel_x: f32,
        rel_y: f32,
        cell_w: f32,
        cell_h: f32,
    ) -> Option<(u16, u16)> {
        let y_offset = self.y_offset_rows();
        let col = (rel_x / cell_w).floor() as i32;
        let row = (rel_y / cell_h).floor() as i32 - y_offset as i32;

        if row < 0 || col < 0 {
            return None;
        }
        let col = (col as u16).min(self.cols.saturating_sub(1));
        let row = (row as u16).min(self.rows.saturating_sub(1));
        // SGR uses 1-based coordinates
        Some((col + 1, row + 1))
    }

    /// Mouse down at `pos`: one click starts a character selection, two select the
    /// word, three or more the whole row.
    pub fn start_selection(&mut self, pos: GridPos, click_count: isize) {
        if click_count == 2 {
            // Double-click: select word
            let (wstart, wend) = self.word_bounds_at(pos);
            self.selection = Some(Selection {
                anchor: GridPos {
                    line: pos.line,
                    col: wstart,
                },
                end: GridPos {
                    line: pos.line,
                    col: wend,
                },
                mode: SelectionMode::Word,
            });
        } else if click_count >= 3 {
            // Triple-click: select entire line
            let row_len = self
                .row_at(pos.line)
                .map(|r| r.cells.len().saturating_sub(1) as u16)
                .unwrap_or(0);
            self.selection = Some(Selection {
                anchor: GridPos {
                    line: pos.line,
                    col: 0,
                },
                end: GridPos {
                    line: pos.line,
                    col: row_len,
                },
                mode: SelectionMode::Line,
            });
        } else {
            self.selection = Some(Selection {
                anchor: pos,
                end: pos,
                mode: SelectionMode::Normal,
            });
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Mouse dragged to `pos`: grow the selection in its own unit (character, word
    /// or row). No-op without a selection.
    pub fn extend_selection(&mut self, pos: GridPos) {
        // Read mode and anchor before mutating selection
        let Some((mode, anchor)) = self.selection.as_ref().map(|s| (s.mode, s.anchor)) else {
            return;
        };
        // A drag that stays in the same cell changes nothing on screen: the
        // pane is redrawn only when the selection actually moved.
        let before = self.selection.as_ref().map(|s| (s.anchor, s.end));
        match mode {
            SelectionMode::Word => {
                let (wstart, wend) = self.word_bounds_at(pos);
                let anchor_before = (anchor.line, anchor.col) <= (pos.line, wstart);
                if let Some(sel) = self.selection.as_mut() {
                    if anchor_before {
                        sel.end = GridPos {
                            line: pos.line,
                            col: wend,
                        };
                    } else {
                        sel.end = GridPos {
                            line: pos.line,
                            col: wstart,
                        };
                    }
                }
            }
            SelectionMode::Line => {
                let row_len = self
                    .row_at(pos.line)
                    .map(|r| r.cells.len().saturating_sub(1) as u16)
                    .unwrap_or(0);
                let anchor_row_len = self
                    .row_at(anchor.line)
                    .map(|r| r.cells.len().saturating_sub(1) as u16)
                    .unwrap_or(0);
                if let Some(sel) = self.selection.as_mut() {
                    if pos.line >= anchor.line {
                        sel.anchor.col = 0;
                        sel.end = GridPos {
                            line: pos.line,
                            col: row_len,
                        };
                    } else {
                        sel.anchor.col = anchor_row_len;
                        sel.end = GridPos {
                            line: pos.line,
                            col: 0,
                        };
                    }
                }
            }
            SelectionMode::Normal => {
                if let Some(sel) = self.selection.as_mut() {
                    sel.end = pos;
                }
            }
        }
        if self.selection.as_ref().map(|s| (s.anchor, s.end)) != before {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Mouse up: a click that did not move clears its empty selection and copies
    /// nothing; otherwise the selected text to copy, if any.
    pub fn finish_selection(&mut self) -> Option<String> {
        // Single click (no drag) — clear selection
        if let Some(ref sel) = self.selection {
            if sel.anchor == sel.end && sel.mode == SelectionMode::Normal {
                self.selection = None;
                self.dirty.store(true, Ordering::Relaxed);
                return None;
            }
        }
        let text = self.selected_text();
        (!text.is_empty()).then_some(text)
    }

    /// Auto-scroll speed while a selection is dragged past the pane, in lines per
    /// tick (negative = up, toward older output). `rel_y` is the pointer's y from
    /// the pane's top, in pixels. 0 while the pointer is vertically on the grid.
    pub fn drag_autoscroll_speed(&self, rel_y: f32, cell_h: f32) -> i32 {
        let y_offset = self.y_offset_rows() as f32 * cell_h;
        let bottom = y_offset + (self.rows as f32 * cell_h);

        if rel_y < y_offset {
            // Above viewport — scroll up
            let dist = y_offset - rel_y;
            -((dist / cell_h).ceil() as i32).clamp(1, 10)
        } else if rel_y > bottom {
            // Below viewport — scroll down
            let dist = rel_y - bottom;
            ((dist / cell_h).ceil() as i32).clamp(1, 10)
        } else {
            // Mouse is vertically inside viewport but the grid hit-test returned
            // None (e.g. mouse to the left of the grid) — no scroll
            0
        }
    }

    /// Search all lines (scrollback + grid) for a case-insensitive query.
    /// Returns matching lines as (absolute_line_index, line_text).
    pub fn search_lines(&self, query: &str) -> Vec<FilterMatch> {
        if query.is_empty() {
            return Vec::new();
        }
        let query_lower = query.to_lowercase();
        let mut results = Vec::new();
        // One reusable buffer per search instead of a String per cell: this
        // runs over the whole scrollback, and the filter overlay re-runs it
        // while output streams in.
        let mut buf = String::new();
        let mut lower = String::new();
        let rows = self.scrollback.iter().chain(self.grid.iter());
        for (i, row) in rows.enumerate() {
            buf.clear();
            for c in &row.cells {
                if let Some(ref cluster) = c.cluster {
                    buf.push_str(cluster);
                } else if c.c != '\0' {
                    buf.push(c.c);
                }
            }
            let text = buf.trim_end();
            // ASCII lines (the common case) lowercase in place without the
            // per-line allocation of `to_lowercase`.
            let hit = if text.is_ascii() {
                lower.clear();
                lower.push_str(text);
                lower.make_ascii_lowercase();
                lower.contains(&query_lower)
            } else {
                text.to_lowercase().contains(&query_lower)
            };
            if hit {
                // Scrollback rows come first, then the grid: the chained
                // index is the absolute line (grid row j = sb_len + j).
                results.push(FilterMatch {
                    abs_line: i,
                    text: text.to_string(),
                });
            }
        }

        results
    }

    /// Set scroll_offset to center a given absolute line in the viewport.
    /// If the line is near the edges, it will be as close to center as possible
    /// while staying within valid scroll bounds.
    pub fn scroll_to_abs_line(&mut self, abs_line: usize) {
        let sb_len = self.scrollback.len();
        if abs_line >= sb_len {
            self.reset_scroll();
        } else {
            let half_screen = self.rows as i32 / 2;
            let offset = (sb_len as i32)
                .saturating_sub(abs_line as i32)
                .saturating_add(half_screen);
            self.scroll_offset = offset.clamp(0, sb_len as i32);
        }
        self.cursor_moved();
    }

    /// Find a URL at the given visible row and column.
    /// Returns (col_start, col_end_exclusive, url_string) if found.
    /// Works on char indices (1 cell = 1 char = 1 column).
    /// Returns whether a visible row has the soft-wrap flag set.
    fn visible_row_wrapped(&self, visible_row: usize) -> bool {
        if self.scroll_offset == 0 {
            self.grid.get(visible_row).map_or(false, |r| r.wrapped)
        } else {
            let sb_len = self.scrollback.len() as i32;
            let offset = self.scroll_offset.min(sb_len);
            let sb_start = (sb_len - offset) as usize;
            let sb_visible = self.scrollback.len() - sb_start;
            if visible_row < sb_visible {
                self.scrollback
                    .get(sb_start + visible_row)
                    .map_or(false, |r| r.wrapped)
            } else {
                let grid_idx = visible_row - sb_visible;
                self.grid.get(grid_idx).map_or(false, |r| r.wrapped)
            }
        }
    }

    /// Detect a URL at a given visible row/col position.
    /// Returns per-row highlight segments and the full URL string.
    /// Checks OSC 8 hyperlinks first, then falls back to auto-detection.
    pub fn url_at(&self, visible_row: usize, col: u16) -> Option<(Vec<(usize, u16, u16)>, String)> {
        let display = self.visible_lines();
        let cells = display.get(visible_row)?;
        let col = col as usize;
        if col >= cells.len() {
            return None;
        }

        // --- OSC 8 hyperlink check ---
        let hid = cells[col].hyperlink_id;
        if hid != 0 {
            if let Some(url) = self.hyperlink_url(hid) {
                let url = url.to_string();
                let mut segments = Vec::new();
                // Scan all visible rows for contiguous cells with the same hyperlink_id
                for r in 0..display.len() {
                    let row_cells = &display[r];
                    let mut seg_start: Option<usize> = None;
                    for (c, cell) in row_cells.iter().enumerate() {
                        if cell.hyperlink_id == hid {
                            if seg_start.is_none() {
                                seg_start = Some(c);
                            }
                        } else if let Some(s) = seg_start.take() {
                            segments.push((r, s as u16, c as u16));
                        }
                    }
                    if let Some(s) = seg_start {
                        segments.push((r, s as u16, row_cells.len() as u16));
                    }
                }
                return Some((segments, url));
            }
        }

        // --- Fallback: auto-detect http(s):// URLs ---

        // Find the start of the logical line (go back while previous row was wrapped)
        let mut first_row = visible_row;
        while first_row > 0 && self.visible_row_wrapped(first_row - 1) {
            first_row -= 1;
        }

        // Find the end of the logical line (go forward while current row is wrapped)
        let num_visible = display.len();
        let mut last_row = visible_row;
        while last_row < num_visible - 1 && self.visible_row_wrapped(last_row) {
            last_row += 1;
        }

        // Build a Vec<char> from the logical line
        let cols_per_row = self.cols as usize;
        let mut chars: Vec<char> = Vec::new();
        for r in first_row..=last_row {
            if let Some(row_cells) = display.get(r) {
                chars.extend(row_cells.iter().map(|c| c.c));
                // Pad trimmed scrollback rows to full width
                for _ in row_cells.len()..cols_per_row {
                    chars.push(' ');
                }
            }
        }
        let len = chars.len();

        // Adjusted col position within the logical line
        let logical_col = (visible_row - first_row) * cols_per_row + col;

        let mut i = 0;
        while i < len {
            // Check for "https://" (8 chars) or "http://" (7 chars)
            let prefix_len =
                if i + 8 <= len && chars[i..i + 8] == ['h', 't', 't', 'p', 's', ':', '/', '/'] {
                    8
                } else if i + 7 <= len && chars[i..i + 7] == ['h', 't', 't', 'p', ':', '/', '/'] {
                    7
                } else {
                    i += 1;
                    continue;
                };

            let start = i;
            let mut end = start + prefix_len;

            // Extend to end of URL (stop at whitespace or common delimiters)
            while end < len {
                let ch = chars[end];
                if ch == '\0' {
                    // Wide-char continuation cell — belongs to the previous char
                    end += 1;
                    continue;
                }
                if ch <= ' ' || ch == '"' || ch == '\'' || ch == '<' || ch == '>' || ch == '`' {
                    break;
                }
                end += 1;
            }
            // Strip trailing punctuation
            while end > start {
                let ch = chars[end - 1];
                if ch == '.' || ch == ',' || ch == ';' || ch == ':' || ch == ')' || ch == ']' {
                    end -= 1;
                } else {
                    break;
                }
            }

            if logical_col >= start && logical_col < end && end > start {
                let url: String = chars[start..end].iter().filter(|&&c| c != '\0').collect();

                // Build per-row highlight segments
                let mut segments = Vec::new();
                for r in first_row..=last_row {
                    let row_start_in_logical = (r - first_row) * cols_per_row;
                    let row_end_in_logical = row_start_in_logical + cols_per_row;
                    // Intersect [start..end) with [row_start..row_end)
                    let seg_start = start.max(row_start_in_logical);
                    let seg_end = end.min(row_end_in_logical);
                    if seg_start < seg_end {
                        let col_start = (seg_start - row_start_in_logical) as u16;
                        let col_end = (seg_end - row_start_in_logical) as u16;
                        segments.push((r, col_start, col_end));
                    }
                }

                return Some((segments, url));
            }

            i = if end > start { end } else { start + 1 };
        }
        None
    }

    /// Number of empty rows to push content down when screen isn't full.
    /// Used by both renderer and hit-test to keep visual and logical positions in sync.
    /// Disabled in alt screen (TUI apps) and when the cursor is parked above the
    /// content (explicit cursor positioning via escape sequences). Leading blank
    /// rows are fine — they're the common "clear screen + print a newline" flow.
    pub fn y_offset_rows(&self) -> usize {
        if self.in_alt_screen || self.scroll_offset != 0 {
            return 0;
        }
        // Use self.grid directly (scroll_offset == 0 means visible_lines() == grid)
        // A cell with a non-default background is visible content even when
        // its char is a space (colored bands painted by TUIs).
        let default_bg = self.default_bg;
        let has_content = |row: &Row| {
            row.cells
                .iter()
                .any(|c| !c.is_blank() || c.bg != default_bg)
        };
        // Empty grid: nothing to anchor.
        if self.grid.iter().position(has_content).is_none() {
            return 0;
        }
        // Leading blank rows (content not starting at row 0) are NOT treated as
        // absolute positioning: a program that clears the screen and prints a
        // leading newline before its output (e.g. Vite's startup banner) is
        // still shell flow. Whether to keep gravity is decided solely by where
        // the cursor sits relative to the content — handled by the check below.
        let last_used = self.grid.iter().rposition(has_content).map_or(0, |i| i + 1);
        // Shell-like flow only: the cursor sits on the last content row (the
        // prompt) or below it. A TUI that paints from row 0 but parks its
        // cursor higher up (e.g. Claude Code's input box above its status
        // line) addresses the screen absolutely — shifting its content down
        // would desync the display from the app's model and leave a large
        // blank band where the app drew rows.
        //
        // Exception: content below the cursor that is the soft-wrapped tail of
        // the cursor's OWN logical line (a prompt + input + zsh-autosuggestions
        // suggestion that overflowed a narrow pane) is still shell flow — the
        // gravity must stay on. Such rows form an unbroken `wrapped` chain from
        // the cursor down to last_used-1; a break in that chain means the rows
        // are independent (a real absolute-positioned TUI), so we bail out.
        let cy = self.cursor_y as usize;
        if cy + 1 < last_used {
            let unbroken_wrap_chain = (cy..last_used.saturating_sub(1))
                .all(|r| self.grid.get(r).map_or(false, |row| row.wrapped));
            if !unbroken_wrap_chain {
                return 0;
            }
        }
        if last_used < self.rows as usize {
            self.rows as usize - last_used
        } else {
            0
        }
    }
}

/// True when a scroll from `old` to `new` (offsets in lines) moves into a new
/// page of `rows` lines going up — the cadence of the `SCROLL-AT` log line.
fn scroll_crossed_page(old: i32, new: i32, rows: u16) -> bool {
    let page = (rows as i32).max(1);
    new > old && new / page > old / page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_crossed_page_fires_once_per_page_going_up() {
        assert!(!scroll_crossed_page(0, 3, 24));
        assert!(scroll_crossed_page(20, 24, 24));
        assert!(!scroll_crossed_page(24, 30, 24));
        assert!(scroll_crossed_page(0, 100, 24));
        assert!(
            !scroll_crossed_page(48, 20, 24),
            "scrolling down never logs"
        );
        assert!(
            scroll_crossed_page(0, 1, 0),
            "zero rows counts as one-line pages"
        );
    }

    /// The band a jump leaves is read from the clock, so it lasts the same
    /// wall-clock time in the window and in a library pane whatever their tick
    /// rates. Full strength while the eye has to catch it, then a straight
    /// fade, and nothing left after the two.
    #[test]
    fn the_jump_band_holds_then_fades_by_the_clock() {
        assert_eq!(highlight_alpha(Duration::ZERO), Some(1.0));
        assert_eq!(
            highlight_alpha(HIGHLIGHT_LINE_HOLD - Duration::from_millis(1)),
            Some(1.0),
            "still full just before the hold ends"
        );
        assert_eq!(highlight_alpha(HIGHLIGHT_LINE_HOLD), Some(1.0));
        let half = highlight_alpha(HIGHLIGHT_LINE_HOLD + HIGHLIGHT_LINE_FADE / 2)
            .expect("still showing mid-fade");
        assert!(
            (half - 0.5).abs() < 0.01,
            "halfway through the fade it is half strength, got {half}"
        );
        assert_eq!(
            highlight_alpha(HIGHLIGHT_LINE_HOLD + HIGHLIGHT_LINE_FADE),
            None,
            "gone at the end of the fade"
        );
        assert_eq!(
            highlight_alpha(HIGHLIGHT_LINE_HOLD + HIGHLIGHT_LINE_FADE + Duration::from_secs(5)),
            None
        );
    }

    const FG: [u8; 3] = DEFAULT_FG;
    const BG: [u8; 3] = DEFAULT_BG;

    fn term(cols: u16, rows: u16) -> TerminalState {
        TerminalState::new(cols, rows, 100, FG, BG)
    }

    fn put_str(t: &mut TerminalState, s: &str) {
        for c in s.chars() {
            t.put_char(c);
        }
    }

    fn row_text(t: &TerminalState, row: usize) -> String {
        t.visible_lines()[row]
            .iter()
            .filter(|c| c.c != '\0')
            .map(|c| c.c)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn clear_scrollback_and_screen_drops_the_osc_title() {
        let mut t = term(10, 3);
        put_str(&mut t, "hello");
        t.title = Some("vim notes.md".into());
        t.clear_scrollback_and_screen();
        assert_eq!(
            t.title, None,
            "a wiped pane must not keep the old app's title"
        );
        assert_eq!(row_text(&t, 0), "");
    }

    // --- Row coverage / interior blank band (hole detection) ---

    fn put_line_at(t: &mut TerminalState, row: u16, s: &str) {
        t.cursor_y = row;
        t.cursor_x = 0;
        put_str(t, s);
    }

    #[test]
    fn interior_blank_band_detects_middle_hole() {
        let mut t = term(10, 12);
        for r in 0..3 {
            put_line_at(&mut t, r, "top");
        }
        for r in 9..12 {
            put_line_at(&mut t, r, "bottom");
        }
        // Rows 3..8 blank (6 rows) between content.
        assert_eq!(t.interior_blank_band(3), Some((3, 8)));
        assert_eq!(t.interior_blank_band(6), Some((3, 8)));
        assert_eq!(t.interior_blank_band(7), None);
    }

    #[test]
    fn interior_blank_band_ignores_leading_and_trailing_blanks() {
        let mut t = term(10, 12);
        put_line_at(&mut t, 5, "only");
        put_line_at(&mut t, 6, "content");
        // Blanks above and below are margins, not holes.
        assert_eq!(t.interior_blank_band(3), None);
    }

    #[test]
    fn interior_blank_band_counts_bce_background_as_content() {
        let mut t = term(10, 12);
        put_line_at(&mut t, 0, "top");
        put_line_at(&mut t, 11, "bottom");
        assert!(t.interior_blank_band(3).is_some());
        // A BCE-colored row in the middle splits the 10-row band into
        // rows 1..4 and 6..10 — proof the colored row counts as content.
        t.current_bg = [10, 20, 30];
        t.cursor_y = 5;
        t.cursor_x = 0;
        t.erase_in_line(2);
        t.current_bg = t.default_bg;
        assert_eq!(t.interior_blank_band(5), Some((6, 10)));
        assert_eq!(t.interior_blank_band(6), None);
    }

    #[test]
    fn row_coverage_tracks_addressed_rows_and_resets() {
        let mut t = term(10, 10);
        assert_eq!(t.row_coverage(), 0.0);
        for r in 0..5 {
            put_line_at(&mut t, r, "x");
        }
        assert!((t.row_coverage() - 0.5).abs() < 1e-6);
        // Erase-line addresses a row too (differential renderers clear
        // shortened lines without printing).
        t.cursor_y = 7;
        t.erase_in_line(2);
        assert!((t.row_coverage() - 0.6).abs() < 1e-6);
        t.reset_rows_touched();
        assert_eq!(t.row_coverage(), 0.0);
        // A grid resize restarts tracking at the new height.
        t.resize(10, 20);
        assert_eq!(t.row_coverage(), 0.0);
        put_line_at(&mut t, 0, "x");
        assert!((t.row_coverage() - 0.05).abs() < 1e-6);
    }

    // --- Cell layout / bold ---

    #[test]
    fn cell_stays_32_bytes() {
        // The bold flag must fit in the struct's existing padding. Growing Cell
        // multiplies across scrollback × panes (see the doc comment on Cell).
        assert_eq!(std::mem::size_of::<Cell>(), 32);
    }

    #[test]
    fn sgr_bold_marks_cells_then_resets() {
        let mut t = term(10, 5);
        t.set_sgr(&[1]); // bold on
        put_str(&mut t, "AB");
        t.set_sgr(&[22]); // bold off (SGR 22)
        put_str(&mut t, "C");
        t.set_sgr(&[1]);
        put_str(&mut t, "D");
        t.set_sgr(&[0]); // full reset
        put_str(&mut t, "E");

        let row = &t.visible_lines()[0];
        let bold = |i: usize| row[i].attrs.contains(CellAttrs::BOLD);
        assert!(bold(0), "A must be bold");
        assert!(bold(1), "B must be bold");
        assert!(!bold(2), "C must not be bold (SGR 22)");
        assert!(bold(3), "D must be bold again");
        assert!(!bold(4), "E must not be bold (SGR 0 reset)");
    }

    #[test]
    fn sgr_italic_underline_strike_mark_and_reset() {
        let mut t = term(10, 5);
        t.set_sgr(&[3]); // italic on
        put_str(&mut t, "A");
        t.set_sgr(&[23]); // italic off
        t.set_sgr(&[4]); // underline on
        put_str(&mut t, "B");
        t.set_sgr(&[24]); // underline off
        t.set_sgr(&[9]); // strike on
        put_str(&mut t, "C");
        t.set_sgr(&[0]); // full reset
        put_str(&mut t, "D");

        let row = &t.visible_lines()[0];
        assert_eq!(row[0].attrs, CellAttrs::ITALIC, "A: italic only");
        assert_eq!(row[1].attrs, CellAttrs::UNDERLINE, "B: underline only");
        assert_eq!(row[2].attrs, CellAttrs::STRIKETHROUGH, "C: strike only");
        assert_eq!(row[3].attrs, CellAttrs::empty(), "D: reset clears all");
    }

    #[test]
    fn sgr_attributes_combine() {
        let mut t = term(10, 5);
        t.set_sgr(&[1, 3, 4]); // bold + italic + underline in one SGR
        put_str(&mut t, "X");
        let cell = &t.visible_lines()[0][0];
        assert!(
            cell.attrs
                .contains(CellAttrs::BOLD | CellAttrs::ITALIC | CellAttrs::UNDERLINE)
        );
        assert!(!cell.attrs.contains(CellAttrs::STRIKETHROUGH));
    }

    // --- Deferred autowrap (xterm "last column flag") ---

    #[test]
    fn full_width_line_keeps_cursor_on_last_column() {
        let mut t = term(10, 5);
        put_str(&mut t, "0123456789");
        assert_eq!(
            t.cursor_x, 9,
            "cursor must stay on the last column, not pass it"
        );
        assert_eq!(t.cursor_y, 0);
    }

    #[test]
    fn pending_wrap_wraps_on_next_char() {
        let mut t = term(10, 5);
        put_str(&mut t, "0123456789X");
        assert_eq!(row_text(&t, 0), "0123456789");
        assert_eq!(row_text(&t, 1), "X");
        assert_eq!(t.cursor_x, 1);
        assert_eq!(t.cursor_y, 1);
    }

    #[test]
    fn cursor_up_after_full_width_line_prints_in_place() {
        // The Claude Code glitch: full-width line, CUU, print must NOT wrap
        // to the next row (one-row shift of everything the app draws after).
        let mut t = term(10, 5);
        t.set_cursor_pos(2, 0);
        put_str(&mut t, "0123456789"); // fills row 2, pending wrap
        t.cursor_up(1);
        t.put_char('A');
        assert_eq!(t.cursor_y, 1, "char must land on row 1 (no spurious wrap)");
        assert_eq!(row_text(&t, 1), "         A");
        assert_eq!(row_text(&t, 2), "0123456789", "row 2 must be untouched");
    }

    #[test]
    fn no_spurious_scroll_at_bottom_after_cursor_move() {
        let mut t = term(10, 3);
        t.set_cursor_pos(0, 0);
        put_str(&mut t, "TOP");
        t.set_cursor_pos(2, 0);
        put_str(&mut t, "0123456789"); // fills bottom row, pending wrap
        t.cursor_up(1);
        t.put_char('A'); // must not scroll the screen
        assert_eq!(row_text(&t, 0), "TOP", "screen must not scroll");
        assert_eq!(t.scrollback_len(), 0);
    }

    #[test]
    fn carriage_return_clears_pending_wrap() {
        let mut t = term(10, 5);
        put_str(&mut t, "0123456789");
        t.carriage_return();
        t.put_char('A');
        assert_eq!(t.cursor_y, 0);
        assert_eq!(row_text(&t, 0), "A123456789");
    }

    #[test]
    fn linefeed_after_full_width_keeps_column() {
        // xterm: LF clears the wrap flag, column stays on the last column
        let mut t = term(10, 5);
        put_str(&mut t, "0123456789");
        t.newline();
        t.put_char('A');
        assert_eq!(t.cursor_y, 1);
        assert_eq!(
            row_text(&t, 1),
            "         A",
            "char prints at the preserved column"
        );
    }

    #[test]
    fn erase_in_line_reaches_last_column_with_pending_wrap() {
        let mut t = term(10, 5);
        put_str(&mut t, "0123456789");
        t.erase_in_line(0); // erase from cursor (last column) to end
        assert_eq!(row_text(&t, 0), "012345678", "last column must be erased");
    }

    #[test]
    fn wide_char_filling_last_columns_sets_pending_wrap() {
        let mut t = term(10, 5);
        put_str(&mut t, "01234567");
        t.put_char('日'); // cols 8-9
        assert_eq!(t.cursor_x, 9);
        t.put_char('X');
        assert_eq!(t.cursor_y, 1);
        assert_eq!(row_text(&t, 1), "X");
    }

    // --- Cursor save/restore ---

    #[test]
    fn restore_cursor_clamped_after_shrink() {
        let mut t = term(80, 30);
        t.set_cursor_pos(25, 70);
        t.save_cursor();
        t.resize(40, 10);
        t.restore_cursor();
        assert!(t.cursor_y < 10, "restored cursor_y must be clamped");
        assert!(t.cursor_x < 40, "restored cursor_x must be clamped");
        // Output after restore must not be silently dropped
        t.put_char('A');
        let lines = t.visible_lines();
        let found = lines.iter().any(|l| l.iter().any(|c| c.c == 'A'));
        assert!(found, "output after a clamped restore must be visible");
    }

    // --- BCE (back-color erase) ---

    #[test]
    fn erase_in_line_uses_current_bg() {
        let mut t = term(10, 5);
        t.set_sgr(&[41]); // red background
        t.erase_in_line(2);
        let lines = t.visible_lines();
        let red = AnsiColor::from_index(1).to_rgb();
        assert!(
            lines[0].iter().all(|c| c.bg == red),
            "EL must fill with current bg"
        );
    }

    #[test]
    fn erase_with_default_bg_unchanged() {
        let mut t = term(10, 5);
        t.erase_in_line(2);
        let lines = t.visible_lines();
        assert!(lines[0].iter().all(|c| c.bg == BG));
    }

    // --- SGR reverse video ---

    #[test]
    fn color_set_inside_reverse_lands_in_logical_slot() {
        let mut t = term(10, 5);
        t.set_sgr(&[7]); // reverse on
        t.set_sgr(&[34]); // blue foreground (logical)
        t.put_char('x');
        let blue = AnsiColor::from_index(4).to_rgb();
        {
            let lines = t.visible_lines();
            assert_eq!(
                lines[0][0].bg, blue,
                "logical fg must display as bg under reverse"
            );
            assert_eq!(
                lines[0][0].fg, BG,
                "logical bg must display as fg under reverse"
            );
        }
        // Reverse off: same color now displays as foreground
        t.set_sgr(&[27]);
        t.put_char('y');
        let lines = t.visible_lines();
        assert_eq!(lines[0][1].fg, blue);
        assert_eq!(lines[0][1].bg, BG);
    }

    // --- Zero-width merge (chunk-boundary combining marks) ---

    #[test]
    fn standalone_combining_mark_merges_into_previous_cell() {
        let mut t = term(10, 5);
        t.put_char('e');
        t.put_char('\u{0301}'); // combining acute accent, arrives standalone
        assert_eq!(t.cursor_x, 1, "zero-width char must not advance the cursor");
        let lines = t.visible_lines();
        assert_eq!(lines[0][0].cluster.as_deref(), Some("e\u{0301}"));
        assert_eq!(lines[0][1].c, ' ', "next cell must stay untouched");
    }

    #[test]
    fn combining_mark_after_pending_wrap_targets_last_column() {
        let mut t = term(10, 5);
        put_str(&mut t, "0123456789");
        t.put_char('\u{0301}');
        let lines = t.visible_lines();
        assert_eq!(lines[0][9].cluster.as_deref(), Some("9\u{0301}"));
        assert_eq!(t.cursor_y, 0, "no wrap from a zero-width char");
    }

    // --- Bottom-anchoring gravity ---

    #[test]
    fn gravity_active_for_shell_flow() {
        let mut t = term(10, 10);
        put_str(&mut t, "$ "); // prompt on row 0, cursor on it
        assert!(t.y_offset_rows() > 0, "shell prompt should be pushed down");
    }

    #[test]
    fn gravity_disabled_when_cursor_above_content() {
        // TUI layout: content from row 0 to 4, cursor parked on row 1
        let mut t = term(10, 10);
        for row in 0..5u16 {
            t.set_cursor_pos(row, 0);
            t.put_char('x');
        }
        t.set_cursor_pos(1, 1);
        assert_eq!(
            t.y_offset_rows(),
            0,
            "absolute-positioned TUI must not be shifted"
        );
    }

    #[test]
    fn gravity_active_when_wrapped_suggestion_below_cursor() {
        // Narrow pane: prompt + input fills row 0 and overflows, so the tail
        // (a zsh-autosuggestions suggestion) autowraps onto row 1; row 0 is
        // marked `wrapped`. zsh then restores the cursor to the input position
        // on row 0. The wrapped tail below the cursor must NOT disable gravity.
        let mut t = term(6, 10);
        put_str(&mut t, "ab cde"); // fills row 0 (6 cols) -> pending_wrap
        put_str(&mut t, "fg"); // wraps: row 0 marked wrapped, tail "fg" on row 1
        assert!(t.grid[0].wrapped, "row 0 must be a wrapped continuation");
        t.set_cursor_pos(0, 2); // cursor restored to input position on row 0
        assert!(
            t.y_offset_rows() > 0,
            "wrapped suggestion below the cursor must NOT disable bottom-gravity"
        );
    }

    #[test]
    fn gravity_active_with_leading_blank_rows() {
        // A program clears the screen and prints a leading newline before its
        // output (e.g. Vite's startup banner): row 0 stays blank, content lands
        // on rows 1..=2, and the cursor parks below it on row 3. This is shell
        // flow — the leading blank row must NOT disable bottom-gravity.
        let mut t = term(20, 10);
        t.set_cursor_pos(1, 0);
        put_str(&mut t, "VITE ready");
        t.set_cursor_pos(2, 0);
        put_str(&mut t, "Local: localhost");
        t.set_cursor_pos(3, 0); // cursor below all content
        assert!(
            t.y_offset_rows() > 0,
            "leading blank rows must NOT disable bottom-gravity"
        );
    }

    #[test]
    fn gravity_counts_colored_bg_as_content() {
        let mut t = term(10, 10);
        t.put_char('x'); // row 0 content
        t.set_sgr(&[41]);
        t.set_cursor_pos(9, 0);
        t.erase_in_line(2); // bottom row painted red, chars blank
        t.set_cursor_pos(0, 1);
        assert_eq!(
            t.y_offset_rows(),
            0,
            "colored bottom row is visible content"
        );
    }

    // --- Alt-screen resize ---

    #[test]
    fn alt_screen_shrink_preserves_primary_bottom_rows() {
        let mut t = term(10, 6);
        for i in 0..6u16 {
            t.set_cursor_pos(i, 0);
            put_str(&mut t, &format!("line{}", i));
        }
        t.enter_alt_screen();
        t.resize(10, 3);
        t.leave_alt_screen();
        // The bottom rows (most recent: prompt) must survive, top goes to scrollback
        assert_eq!(row_text(&t, 0), "line3");
        assert_eq!(row_text(&t, 1), "line4");
        assert_eq!(row_text(&t, 2), "line5");
        assert_eq!(t.scrollback_len(), 3);
    }

    // --- Scrolled-up viewport stays anchored while output streams in ---

    #[test]
    fn scrolled_view_stays_put_when_scrollback_full() {
        // Regression: while the user is scrolled up reading old output, new
        // lines streaming in (e.g. Claude Code running) must NOT drag the
        // viewport back toward the bottom. This held while the scrollback was
        // still growing, but broke once it reached its limit (1-in/1-out): the
        // offset was frozen while content slid underneath it, so the view crept
        // line by line back to the bottom.
        let mut t = TerminalState::new(20, 3, 8, FG, BG); // small scrollback limit
        let write_line = |t: &mut TerminalState, s: &str| {
            for c in s.chars() {
                t.put_char(c);
            }
            t.newline();
            t.carriage_return();
        };
        // Overfill the scrollback so we are firmly in the 1-in/1-out regime.
        for i in 0..30 {
            write_line(&mut t, &format!("L{i}"));
        }
        assert_eq!(t.scrollback_len(), 8, "scrollback must be at its limit");

        // Scroll up and note the line now sitting at the top of the viewport.
        t.scroll(3);
        assert_eq!(t.scroll_offset(), 3);
        let top_before = row_text(&t, 0);
        assert!(
            !top_before.is_empty(),
            "viewport top should show real content"
        );

        // More output streams in. The viewed line is still within the buffer,
        // so it must remain exactly where it was — not drift toward the bottom.
        for i in 30..34 {
            write_line(&mut t, &format!("L{i}"));
        }

        assert_eq!(
            row_text(&t, 0),
            top_before,
            "scrolled-up viewport drifted toward the bottom while output streamed in"
        );
        assert!(
            t.scroll_offset() > 0,
            "viewport must still be scrolled up, not snapped back to the bottom"
        );
    }

    // --- Scroll regions (regression net) ---

    #[test]
    fn sync_state_follows_the_rules_the_two_fields_had() {
        let s = SyncState::default();
        assert!(!s.is_active() && !s.in_window());
        s.begin();
        assert!(s.is_active() && s.in_window());
        // A repeated ?2026h inside the window keeps the start.
        let start = s.since_ns.load(Ordering::Relaxed);
        s.begin();
        assert_eq!(s.since_ns.load(Ordering::Relaxed), start);
        // Past the window the pane is drawn again, the mode still reported set.
        std::thread::sleep(std::time::Duration::from_millis(160));
        assert!(s.is_active() && !s.in_window());
        // A ?2026h after an expired window (lost ?2026l) starts a new burst.
        s.begin();
        assert!(s.in_window());
        s.end();
        assert!(!s.is_active() && !s.in_window());
        assert_eq!(s.since_ns.load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn a_batch_bumps_the_cursor_epoch_once() {
        let mut t = term(20, 3);
        t.begin_batch();
        put_str(&mut t, "hello");
        t.newline();
        put_str(&mut t, "world");
        t.end_batch();
        assert_eq!(t.cursor_move_epoch.load(Ordering::Relaxed), 1);
        assert!(t.dirty.load(Ordering::Relaxed));
        // Outside a batch, every move still counts (input, scrolling…).
        put_str(&mut t, "ab");
        assert_eq!(t.cursor_move_epoch.load(Ordering::Relaxed), 3);
    }

    /// The bound on DCH / ICH counts changes nothing: for every count up
    /// to well past the row, the row equals what the unbounded loop made.
    #[test]
    fn bounded_insert_and_delete_chars_match_the_unbounded_loop() {
        let unbounded = |cells: &mut Vec<Cell>, col: usize, n: usize, fill: &Cell, delete: bool| {
            for _ in 0..n {
                if col < cells.len() {
                    if delete {
                        cells.remove(col);
                        cells.push(fill.clone());
                    } else {
                        cells.pop();
                        cells.insert(col, fill.clone());
                    }
                }
            }
        };
        for delete in [true, false] {
            for col in [0u16, 3, 9] {
                for n in [0u16, 1, 5, 7, 10, 25, 300] {
                    let mut t = term(10, 2);
                    put_str(&mut t, "abcdefghij");
                    t.cursor_x = col;
                    t.cursor_y = 0;
                    let mut expected = t.grid[0].cells.clone();
                    let fill = t.bce_blank();
                    unbounded(&mut expected, col as usize, n as usize, &fill, delete);
                    if delete { t.delete_chars(n) } else { t.insert_chars(n) }
                    assert!(cells_eq(&t.grid[0].cells, &expected), "delete={delete} col={col} n={n}");
                }
            }
        }
        // A hostile count is one pass over the row.
        let mut t = term(200, 2);
        t.cursor_x = 0;
        let start = std::time::Instant::now();
        for _ in 0..100 {
            t.delete_chars(u16::MAX);
            t.insert_chars(u16::MAX);
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    /// `wrap_logical_line` as it was before item 13 (b): every row padded
    /// to `new_cols`. Kept to show the new rows are the same once padded
    /// (grid) or trimmed (scrollback).
    fn wrap_logical_line_padded(cells: Vec<Cell>, new_cols: usize, blank: &Cell) -> Vec<Row> {
        let len = cells
            .iter()
            .rposition(|c| c.c != ' ' || c.cluster.is_some() || c.bg != blank.bg)
            .map_or(0, |i| i + 1);
        if len == 0 {
            return vec![Row::new(new_cols, blank)];
        }
        let trimmed = &cells[..len];
        let mut rows: Vec<Row> = Vec::new();
        let mut current: Vec<Cell> = Vec::with_capacity(new_cols);
        let mut i = 0;
        while i < trimmed.len() {
            let pair = trimmed[i].c != '\0' && i + 1 < trimmed.len() && trimmed[i + 1].c == '\0';
            let needed = if pair { 2 } else { 1 };
            if current.len() + needed > new_cols {
                if needed > new_cols {
                    i += 2;
                    continue;
                }
                current.resize(new_cols, blank.clone());
                rows.push(Row { cells: current, wrapped: true });
                current = Vec::with_capacity(new_cols);
            }
            current.push(trimmed[i].clone());
            if pair {
                current.push(trimmed[i + 1].clone());
            }
            i += needed;
        }
        if !current.is_empty() || rows.is_empty() {
            current.resize(new_cols, blank.clone());
            rows.push(Row { cells: current, wrapped: true });
        }
        if let Some(last) = rows.last_mut() {
            last.wrapped = false;
        }
        rows
    }

    #[test]
    fn unpadded_wrap_rows_equal_the_padded_ones_once_padded_or_trimmed() {
        let t = term(10, 4);
        let blank = t.blank.clone();
        let (fg, bg) = (t.default_fg, t.default_bg);
        let cell = |c: char| Cell { c, ..blank.clone() };
        let wide = |c: char| [Cell { c, ..blank.clone() }, Cell { c: '\0', ..blank.clone() }];
        let colored = Cell { c: ' ', bg: [9, 9, 9], ..blank.clone() };
        let underlined = Cell { c: ' ', attrs: CellAttrs::UNDERLINE, ..blank.clone() };
        let mut lines: Vec<Vec<Cell>> = vec![
            vec![],
            vec![cell(' '); 7],
            "hello world, this is a long line".chars().map(cell).collect(),
            "ab   ".chars().map(cell).collect(),
        ];
        let mut mixed: Vec<Cell> = Vec::new();
        for i in 0..23 {
            if i % 3 == 0 {
                mixed.extend(wide('漢'));
            } else if i % 5 == 0 {
                mixed.push(colored.clone());
            } else if i % 7 == 0 {
                mixed.push(underlined.clone());
            } else {
                mixed.push(cell('x'));
            }
        }
        lines.push(mixed.clone());
        mixed.extend(vec![cell(' '); 4]);
        lines.push(mixed);
        for line in &lines {
            for cols in 1..14 {
                let old = wrap_logical_line_padded(line.clone(), cols, &blank);
                let new = TerminalState::wrap_logical_line(line.clone(), cols, &blank);
                assert_eq!(old.len(), new.len());
                for (o, n) in old.iter().zip(&new) {
                    assert_eq!(o.wrapped, n.wrapped);
                    let mut padded = Row { cells: n.cells.clone(), wrapped: n.wrapped };
                    TerminalState::pad_grid_rows(std::slice::from_mut(&mut padded), cols, &blank);
                    assert_eq!(cells_eq(&padded.cells, &o.cells), true, "grid row, {cols} cols");
                    let (mut ot, mut nt) = (o.clone(), n.clone());
                    ot.trim_trailing_blanks(fg, bg);
                    nt.trim_trailing_blanks(fg, bg);
                    assert!(cells_eq(&ot.cells, &nt.cells), "scrollback row, {cols} cols");
                }
            }
        }
    }

    fn cells_eq(a: &[Cell], b: &[Cell]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(x, y)| {
                x.c == y.c && x.cluster == y.cluster && x.fg == y.fg && x.bg == y.bg && x.attrs == y.attrs && x.hyperlink_id == y.hyperlink_id
            })
    }

    #[test]
    fn reflow_keeps_line_straddling_scrollback_boundary() {
        // A logical line wrapping from scrollback into the grid must stay
        // joined through a column resize.
        let mut t = term(10, 3);
        // Fill several rows so the first ones scroll out
        for i in 0..3u16 {
            t.set_cursor_pos(t.rows - 1, 0);
            put_str(&mut t, &format!("fill{}", i));
            t.newline();
            t.carriage_return();
        }
        // One long soft-wrapped line spanning 25 chars over 10 cols
        put_str(&mut t, "ABCDEFGHIJKLMNOPQRSTUVWXY");
        t.newline();
        t.carriage_return();
        // Push enough lines for the wrapped line to straddle the boundary
        put_str(&mut t, "tail1");
        t.newline();
        t.carriage_return();
        assert!(t.scrollback_len() > 0);
        // Resize wider: the 25-char line must reassemble
        t.resize(30, 3);
        let dump = t.dump_text(DumpMode::All, true).text;
        assert!(
            dump.contains("ABCDEFGHIJKLMNOPQRSTUVWXY"),
            "soft-wrapped line must rejoin across the scrollback boundary, got:\n{}",
            dump
        );
    }

    #[test]
    fn reflow_never_splits_wide_char_pair() {
        let mut t = term(10, 4);
        // 3 narrow + wide chars so a 7-col reflow boundary lands mid-pair
        put_str(&mut t, "abc日本語x");
        t.resize(7, 4);
        // Every '\0' continuation must directly follow its wide base
        let lines = t.visible_lines();
        for line in lines.iter() {
            for (i, cell) in line.iter().enumerate() {
                if cell.c == '\0' {
                    assert!(i > 0, "continuation cell at row start");
                    let prev = &line[i - 1];
                    assert!(
                        prev.c != ' ' && prev.c != '\0',
                        "continuation cell must follow a wide base"
                    );
                }
            }
        }
        let dump = t.dump_text(DumpMode::All, true).text;
        assert!(
            dump.contains("日"),
            "wide chars must survive reflow: {}",
            dump
        );
        assert!(
            dump.contains("語"),
            "wide chars must survive reflow: {}",
            dump
        );
    }

    #[test]
    fn vs16_promotion_claims_continuation_cell() {
        let mut t = term(10, 3);
        t.put_char('\u{2764}'); // ❤ text presentation, width 1
        let before = t.cursor_x;
        t.put_char('\u{FE0F}'); // VS16 arrives standalone (chunk split)
        let lines = t.visible_lines();
        assert_eq!(lines[0][0].cluster.as_deref(), Some("\u{2764}\u{FE0F}"));
        // If unicode_width promotes the pair to width 2, the next column
        // must be claimed by a continuation cell and the cursor advanced.
        use unicode_width::UnicodeWidthStr;
        let w = UnicodeWidthStr::width("\u{2764}\u{FE0F}");
        if w == 2 {
            assert_eq!(lines[0][1].c, '\0');
            assert_eq!(t.cursor_x, before + 1);
        }
    }

    #[test]
    fn shrink_keeps_content_on_screen_over_trailing_blanks() {
        // Workflow repro: 10x4, "abcdefgh" on row 0, resize(5,4).
        // The wrapped line must stay fully on screen; trailing blank rows
        // must absorb the extra height instead of pushing content to
        // the scrollback.
        let mut t = term(10, 4);
        put_str(&mut t, "abcdefgh");
        t.resize(5, 4);
        assert_eq!(t.scrollback_len(), 0, "no content may leak into scrollback");
        assert_eq!(row_text(&t, 0), "abcde");
        assert_eq!(row_text(&t, 1), "fgh");
    }

    #[test]
    fn reflow_keeps_trailing_wide_char_continuation() {
        // Workflow repro: "abc日" then resize(4,4) — the wide base must keep
        // its continuation cell and never sit alone on a row's last column.
        let mut t = term(10, 4);
        put_str(&mut t, "abc日");
        t.resize(4, 4);
        let lines = t.visible_lines();
        for line in lines.iter() {
            for (i, cell) in line.iter().enumerate() {
                if cell.c == '日' {
                    assert!(
                        i + 1 < line.len() && line[i + 1].c == '\0',
                        "wide base must be followed by its continuation"
                    );
                }
            }
        }
        let dump = t.dump_text(DumpMode::All, true).text;
        assert!(dump.contains('日'));
    }

    #[test]
    fn reflow_cursor_lands_after_content_with_wide_pads() {
        // Workflow repro: "日本語x" (7 cells, cursor at 7), resize(5,4).
        // The pad inserted at the wide-pair row boundary must not shift the
        // cursor onto 'x' — typing after the resize must append, not
        // overwrite.
        let mut t = term(10, 4);
        put_str(&mut t, "日本語x");
        t.resize(5, 4);
        t.put_char('X');
        let dump = t.dump_text(DumpMode::All, true).text;
        assert!(dump.contains('語'), "no glyph may be overwritten: {}", dump);
        assert!(
            dump.contains("xX"),
            "cursor must land right after 'x': {}",
            dump
        );
    }

    #[test]
    fn decrc_restores_charset_state() {
        let mut t = term(20, 5);
        t.save_cursor();
        t.set_charset(false, true); // G0 = DEC graphics
        t.put_char('q');
        {
            let lines = t.visible_lines();
            assert_eq!(lines[0][0].c, '─', "q drawn in DEC graphics");
        }
        t.restore_cursor(); // back to (0,0) AND ASCII designation
        t.cursor_forward(1); // don't overwrite the first cell
        t.put_char('q');
        let lines = t.visible_lines();
        assert_eq!(lines[0][1].c, 'q', "after DECRC, q must be plain ASCII");
    }

    #[test]
    fn huge_cursor_moves_do_not_overflow() {
        let mut t = term(10, 5);
        t.cursor_down(u16::MAX);
        t.cursor_forward(u16::MAX);
        assert_eq!(t.cursor_y, 4);
        assert_eq!(t.cursor_x, 9);
    }

    #[test]
    fn tab_preserves_pending_wrap() {
        let mut t = term(10, 3);
        put_str(&mut t, "0123456789"); // pending wrap set
        t.tab(); // HT at last column: no stop beyond -> stays, flag kept
        t.put_char('A');
        assert_eq!(t.cursor_y, 1, "wrap must still fire after HT");
        assert_eq!(row_text(&t, 1), "A");
    }

    #[test]
    fn decrc_restores_sgr_attributes() {
        let mut t = term(10, 5);
        t.set_sgr(&[34]); // blue fg
        t.save_cursor();
        t.set_sgr(&[0]); // reset
        t.restore_cursor();
        t.put_char('x');
        let blue = AnsiColor::from_index(4).to_rgb();
        let lines = t.visible_lines();
        assert_eq!(lines[0][0].fg, blue, "DECRC must restore SGR attributes");
    }

    #[test]
    fn reflow_keeps_colored_bg_cells() {
        let mut t = term(10, 5);
        t.set_sgr(&[41]); // red bg
        t.erase_in_line(2); // row 0 painted red via BCE
        t.set_sgr(&[0]);
        t.set_cursor_pos(0, 0);
        t.put_char('x'); // ensure row 0 counts as content
        t.resize(8, 5); // cols change -> reflow
        let red = AnsiColor::from_index(1).to_rgb();
        let lines = t.visible_lines();
        assert!(
            lines[0].iter().skip(1).take(6).all(|c| c.bg == red),
            "colored background must survive reflow"
        );
    }

    #[test]
    fn rep_repeats_last_char() {
        let mut t = term(20, 5);
        t.put_char('-');
        t.repeat_last_char(5);
        assert_eq!(row_text(&t, 0), "------");
        assert_eq!(t.cursor_x, 6);
    }

    #[test]
    fn scroll_region_scrolls_only_region() {
        let mut t = term(10, 5);
        for i in 0..5u16 {
            t.set_cursor_pos(i, 0);
            put_str(&mut t, &format!("L{}", i));
        }
        t.set_scroll_region(1, 3);
        t.set_cursor_pos(3, 0); // bottom of region
        t.newline(); // scrolls region only
        assert_eq!(row_text(&t, 0), "L0", "above region untouched");
        assert_eq!(row_text(&t, 1), "L2");
        assert_eq!(row_text(&t, 2), "L3");
        assert_eq!(row_text(&t, 3), "", "scrolled-in blank row");
        assert_eq!(row_text(&t, 4), "L4", "below region untouched");
    }

    // --- Regression: text extraction across wide chars / clusters ---

    #[test]
    fn search_finds_text_with_wide_chars() {
        let mut t = term(20, 5);
        put_str(&mut t, "前 hello");
        let res = t.search_lines("前 hello");
        assert_eq!(
            res.len(),
            1,
            "wide-char continuation cells must not break matching"
        );
        assert_eq!(res[0].text, "前 hello");
    }

    #[test]
    fn url_detection_spans_wide_chars() {
        let mut t = term(30, 5);
        put_str(&mut t, "https://例.jp next");
        let (_, url) = t
            .url_at(0, 2)
            .expect("URL with a wide char must be detected");
        assert_eq!(url, "https://例.jp", "URL must not be cut at the wide char");
    }

    #[test]
    fn selection_follows_content_when_scrollback_trims() {
        let mut t = TerminalState::new(10, 3, 5, FG, BG); // scrollback limit 5
        for i in 0..8 {
            put_str(&mut t, &format!("L{}", i));
            t.newline();
            t.carriage_return();
        }
        // Scrollback is full (5 rows). Select the line containing "L4".
        let (line, _) = (0..t.scrollback.len() + t.grid.len())
            .find_map(|i| {
                let row = t.row_at(i)?;
                let text: String = row.cells.iter().map(|c| c.c).collect();
                text.starts_with("L4").then_some((i, ()))
            })
            .expect("L4 must exist");
        t.selection = Some(Selection {
            anchor: GridPos { line, col: 0 },
            end: GridPos { line, col: 1 },
            mode: SelectionMode::Normal,
        });
        assert_eq!(t.selected_text(), "L4");
        // One more line scrolls in → scrollback pops the oldest row.
        put_str(&mut t, "L8");
        t.newline();
        assert_eq!(
            t.selected_text(),
            "L4",
            "selection must follow its content after trim"
        );
    }

    /// A filter jump's band is an absolute index like the selection: when the
    /// full scrollback drops its oldest line, every index shifts down by one
    /// and the band has to follow its content. Left alone it slides one row
    /// per output line and ends up banding the neighbour of the row the jump
    /// landed on — the one row the eye is trying to find.
    #[test]
    fn the_jump_band_follows_content_when_scrollback_trims() {
        let mut t = TerminalState::new(10, 3, 5, FG, BG); // scrollback limit 5
        for i in 0..8 {
            put_str(&mut t, &format!("L{}", i));
            t.newline();
            t.carriage_return();
        }
        let (line, _) = (0..t.scrollback.len() + t.grid.len())
            .find_map(|i| {
                let row = t.row_at(i)?;
                let text: String = row.cells.iter().map(|c| c.c).collect();
                text.starts_with("L4").then_some((i, ()))
            })
            .expect("L4 must exist");
        t.flash_line(line);
        assert_eq!(t.highlight_line.expect("banded").0, line);
        // One more line scrolls in → the scrollback pops its oldest row.
        put_str(&mut t, "L8");
        t.newline();
        assert_eq!(
            t.highlight_line.expect("still banded").0,
            line - 1,
            "the band moved with the line it marks"
        );
        // A band on the row that just fell out of the buffer has nothing left
        // to mark, so it goes instead of sliding onto the new first row.
        t.flash_line(0);
        put_str(&mut t, "L9");
        t.newline();
        assert!(t.highlight_line.is_none(), "a band on the trimmed row is dropped");
    }

    #[test]
    fn sgr_clamps_out_of_range_color_params() {
        let mut t = term(10, 5);
        t.set_sgr(&[38, 2, 300, 50, 100]);
        assert_eq!(
            t.current_fg,
            [255, 50, 100],
            "RGB params >255 must clamp, not truncate"
        );
        t.set_sgr(&[48, 2, 10, 999, 20]);
        assert_eq!(t.current_bg, [10, 255, 20]);
    }

    // --- Cmd+R rows-nudge round-trip (probe) ---
    fn sb_dump(t: &TerminalState) -> Vec<String> {
        (0..t.scrollback_len())
            .map(|i| {
                t.scrollback[i]
                    .cells
                    .iter()
                    .filter(|c| c.c != '\0')
                    .map(|c| c.c)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn probe_scroll_region_top0_pushes_blank_to_scrollback() {
        // Layout like Claude Code: content area = region [0..2], footer rows 3,4.
        let mut t = term(10, 5);
        for i in 0..5u16 {
            t.set_cursor_pos(i, 0);
            put_str(&mut t, &format!("R{}", i));
        }
        // Set scroll region top=0 bottom=2 (content scrolls above a fixed footer)
        t.set_scroll_region(0, 2);
        // Reverse-index at top of region: inserts a BLANK at grid[0]
        t.set_cursor_pos(0, 0);
        t.reverse_index();
        eprintln!(
            "AFTER RI grid: {:?}",
            (0..5).map(|r| row_text(&t, r)).collect::<Vec<_>>()
        );
        // Now drop the region back to full screen (TUI exits its region)
        t.set_scroll_region(0, 4);
        // Normal output scrolls the screen; the blank at grid[0] gets pushed to scrollback
        t.set_cursor_pos(4, 0);
        for _ in 0..3 {
            t.newline();
        }
        eprintln!("scrollback: {:?}", sb_dump(&t));
        eprintln!(
            "grid: {:?}",
            (0..5).map(|r| row_text(&t, r)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn probe_ri_full_screen_no_region() {
        let mut t = term(10, 5);
        for i in 0..10u16 {
            put_str(&mut t, &format!("A{}", i));
            t.newline();
            t.set_cursor_pos(t.cursor_y, 0);
        }
        // No DECSTBM. Reverse Index at top of full screen (ESC M when cursor at row 0).
        t.set_cursor_pos(0, 0);
        t.reverse_index(); // scroll_down(1): blank at grid[0]
        eprintln!(
            "grid after RI: {:?}",
            (0..5).map(|r| row_text(&t, r)).collect::<Vec<_>>()
        );
        t.set_cursor_pos(4, 0);
        for _ in 0..3 {
            t.newline();
        }
        eprintln!("sb after scroll: {:?}", sb_dump(&t));
    }

    #[test]
    fn probe_blank_lands_mid_scrollback() {
        let mut t = term(10, 5);
        // Fill scrollback with real content A0..A5 via scrolling.
        for i in 0..10u16 {
            put_str(&mut t, &format!("A{}", i));
            t.newline();
            t.set_cursor_pos(t.cursor_y, 0);
        }
        eprintln!("sb after fill: {:?}", sb_dump(&t));
        eprintln!(
            "grid: {:?}",
            (0..5).map(|r| row_text(&t, r)).collect::<Vec<_>>()
        );
        // A TUI sets a region with top=0 and reverse-indexes (inserts blank at grid[0]).
        t.set_scroll_region(0, 2);
        t.set_cursor_pos(0, 0);
        t.reverse_index();
        // TUI exits region, normal flow resumes, blank scrolls into scrollback.
        t.set_scroll_region(0, 4);
        t.set_cursor_pos(4, 0);
        for _ in 0..4 {
            t.newline();
        }
        eprintln!("sb after blank scrolls in: {:?}", sb_dump(&t));
    }

    #[test]
    fn probe_il_dl_in_region() {
        let mut t = term(10, 5);
        for i in 0..5u16 {
            t.set_cursor_pos(i, 0);
            put_str(&mut t, &format!("R{}", i));
        }
        t.set_scroll_region(0, 3); // region 0..3, footer row 4
        t.set_cursor_pos(1, 0);
        t.insert_lines(1);
        eprintln!(
            "after IL@1: {:?}",
            (0..5).map(|r| row_text(&t, r)).collect::<Vec<_>>()
        );
        t.set_cursor_pos(1, 0);
        t.delete_lines(1);
        eprintln!(
            "after DL@1: {:?}",
            (0..5).map(|r| row_text(&t, r)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn probe_rows_nudge_roundtrip_full_screen() {
        // Full screen of content, cursor on the last (prompt) row.
        let mut t = term(10, 5);
        for i in 0..5u16 {
            t.set_cursor_pos(i, 0);
            put_str(&mut t, &format!("L{}", i));
        }
        t.set_cursor_pos(4, 2); // cursor on bottom prompt row
        let before: Vec<String> = (0..5).map(|r| row_text(&t, r)).collect();
        let sb_before = t.scrollback_len();
        // Nudge R -> R-1 -> R (what the window tick does on a real resize).
        t.resize(10, 4);
        t.resize(10, 5);
        let after: Vec<String> = (0..5).map(|r| row_text(&t, r)).collect();
        eprintln!("BEFORE {:?} sb={}", before, sb_before);
        eprintln!("AFTER  {:?} sb={}", after, t.scrollback_len());
        eprintln!(
            "SCROLLBACK {:?}",
            (0..t.scrollback_len())
                .map(|i| {
                    t.scrollback[i]
                        .cells
                        .iter()
                        .filter(|c| c.c != '\0')
                        .map(|c| c.c)
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn probe_rows_nudge_roundtrip_with_scrollback_and_blank_bottom() {
        // Content already in scrollback, blank bottom row on screen.
        let mut t = term(10, 5);
        for i in 0..12u16 {
            put_str(&mut t, &format!("L{}", i));
            t.newline();
        }
        // Now scrollback has older lines; grid bottom row is the blank line after L11.
        let before: Vec<String> = (0..5).map(|r| row_text(&t, r)).collect();
        let sb_before: Vec<String> = (0..t.scrollback_len())
            .map(|i| {
                t.scrollback[i]
                    .cells
                    .iter()
                    .filter(|c| c.c != '\0')
                    .map(|c| c.c)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        t.resize(10, 4);
        t.resize(10, 5);
        let after: Vec<String> = (0..5).map(|r| row_text(&t, r)).collect();
        let sb_after: Vec<String> = (0..t.scrollback_len())
            .map(|i| {
                t.scrollback[i]
                    .cells
                    .iter()
                    .filter(|c| c.c != '\0')
                    .map(|c| c.c)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        eprintln!("GRID BEFORE {:?}", before);
        eprintln!("GRID AFTER  {:?}", after);
        eprintln!("SB BEFORE {:?}", sb_before);
        eprintln!("SB AFTER  {:?}", sb_after);
    }

    // --- Characterization: selection, words, selected text, URLs ---
    //
    // These freeze the behavior as of 13/10/2026, before the embedding refactor
    // (docs/embedding.md). They describe what Kova does, quirks included: a failing
    // test after a refactor means behavior moved, not that the test is wrong.
    mod frozen_selection {
        use super::*;

        /// One hard line per entry (newline + carriage return between them).
        fn lines(t: &mut TerminalState, ls: &[&str]) {
            for (i, l) in ls.iter().enumerate() {
                if i > 0 {
                    t.newline();
                    t.carriage_return();
                }
                put_str(t, l);
            }
        }

        fn select(t: &mut TerminalState, a: (usize, u16), e: (usize, u16)) {
            t.selection = Some(Selection {
                anchor: GridPos {
                    line: a.0,
                    col: a.1,
                },
                end: GridPos {
                    line: e.0,
                    col: e.1,
                },
                mode: SelectionMode::Normal,
            });
        }

        fn wb(t: &TerminalState, line: usize, col: u16) -> (u16, u16) {
            t.word_bounds_at(GridPos { line, col })
        }

        // word_bounds_at

        #[test]
        fn word_is_a_run_of_word_chars_around_the_click() {
            let mut t = term(20, 3);
            put_str(&mut t, "foo bar");
            assert_eq!(wb(&t, 0, 1), (0, 2));
            assert_eq!(wb(&t, 0, 0), (0, 2));
            assert_eq!(wb(&t, 0, 6), (4, 6));
        }

        #[test]
        fn clicking_a_space_or_delimiter_selects_that_cell_only() {
            let mut t = term(20, 3);
            put_str(&mut t, "foo bar:baz");
            assert_eq!(wb(&t, 0, 3), (3, 3), "space");
            assert_eq!(wb(&t, 0, 7), (7, 7), "colon is a delimiter");
            assert_eq!(wb(&t, 0, 15), (15, 15), "blank padding past the text");
        }

        #[test]
        fn path_punctuation_belongs_to_the_word() {
            // '_', '-', '.', '/', '~' are word chars; ':' is not.
            let mut t = term(40, 3);
            put_str(&mut t, "see ~/src/my_main-v2.rs:12 ok");
            assert_eq!(wb(&t, 0, 8), (4, 22), "~/src/my_main-v2.rs");
            assert_eq!(wb(&t, 0, 24), (24, 25), "12 after the colon");
        }

        #[test]
        fn unicode_letters_are_word_chars() {
            let mut t = term(20, 3);
            put_str(&mut t, "café x");
            assert_eq!(wb(&t, 0, 1), (0, 3));
        }

        #[test]
        fn wide_char_word_stops_at_its_continuation_cell() {
            // Quirk frozen as-is: the '\0' continuation of a wide char is not a word
            // char, so a double-click on CJK text selects a single glyph.
            let mut t = term(20, 3);
            put_str(&mut t, "前前 a");
            assert_eq!(wb(&t, 0, 0), (0, 0));
            assert_eq!(wb(&t, 0, 2), (2, 2));
        }

        #[test]
        fn word_does_not_cross_a_soft_wrap() {
            let mut t = term(5, 3);
            put_str(&mut t, "abcdefgh");
            assert_eq!(wb(&t, 0, 2), (0, 4));
            assert_eq!(wb(&t, 1, 1), (0, 2));
        }

        #[test]
        fn out_of_range_position_returns_the_click_itself() {
            let mut t = term(10, 3);
            put_str(&mut t, "abc");
            assert_eq!(wb(&t, 0, 50), (50, 50), "column past the row");
            assert_eq!(wb(&t, 99, 1), (1, 1), "line past the buffer");
        }

        // is_selected

        #[test]
        fn nothing_is_selected_without_a_selection() {
            let t = term(10, 3);
            assert!(!t.is_selected(0, 0));
        }

        #[test]
        fn single_line_selection_is_inclusive_on_both_ends() {
            let mut t = term(10, 3);
            select(&mut t, (0, 2), (0, 4));
            let got: Vec<bool> = (0..6).map(|c| t.is_selected(0, c)).collect();
            assert_eq!(got, [false, false, true, true, true, false]);
            assert!(!t.is_selected(1, 3));
        }

        #[test]
        fn reversed_selection_covers_the_same_cells() {
            let mut t = term(10, 3);
            select(&mut t, (0, 4), (0, 2));
            let got: Vec<bool> = (0..6).map(|c| t.is_selected(0, c)).collect();
            assert_eq!(got, [false, false, true, true, true, false]);
        }

        #[test]
        fn multi_line_selection_runs_to_line_ends_in_between() {
            let mut t = term(10, 4);
            select(&mut t, (0, 3), (2, 1));
            assert!(!t.is_selected(0, 2));
            assert!(t.is_selected(0, 3));
            assert!(t.is_selected(0, 9));
            assert!(t.is_selected(1, 0));
            assert!(t.is_selected(1, 9));
            assert!(t.is_selected(2, 0));
            assert!(t.is_selected(2, 1));
            assert!(!t.is_selected(2, 2));
            assert!(!t.is_selected(3, 0));
            // Reversed (dragging upward) is the same range.
            select(&mut t, (2, 1), (0, 3));
            assert!(!t.is_selected(0, 2));
            assert!(t.is_selected(1, 5));
            assert!(!t.is_selected(2, 2));
        }

        #[test]
        fn clear_selection_drops_it() {
            let mut t = term(10, 3);
            select(&mut t, (0, 0), (0, 3));
            t.clear_selection();
            assert!(t.selection.is_none());
            assert_eq!(t.selected_text(), "");
        }

        // selected_text

        #[test]
        fn selected_text_is_empty_without_a_selection() {
            let mut t = term(10, 3);
            put_str(&mut t, "hello");
            assert_eq!(t.selected_text(), "");
        }

        #[test]
        fn selected_text_of_part_of_a_line() {
            let mut t = term(20, 3);
            put_str(&mut t, "hello world");
            select(&mut t, (0, 6), (0, 10));
            assert_eq!(t.selected_text(), "world");
            select(&mut t, (0, 10), (0, 6));
            assert_eq!(t.selected_text(), "world", "anchor after end");
        }

        #[test]
        fn selected_text_trims_trailing_blanks_and_joins_hard_lines_with_newline() {
            let mut t = term(10, 4);
            lines(&mut t, &["ab  ", "cd"]);
            select(&mut t, (0, 0), (1, 9));
            assert_eq!(t.selected_text(), "ab\ncd");
        }

        #[test]
        fn selected_text_keeps_a_blank_line_between_paragraphs() {
            let mut t = term(10, 4);
            lines(&mut t, &["a", "", "b"]);
            select(&mut t, (0, 0), (2, 9));
            assert_eq!(t.selected_text(), "a\n\nb");
        }

        #[test]
        fn selected_text_does_not_break_a_soft_wrapped_line() {
            let mut t = term(5, 3);
            put_str(&mut t, "abcdefgh");
            select(&mut t, (0, 0), (1, 4));
            assert_eq!(t.selected_text(), "abcdefgh");
        }

        #[test]
        fn selected_text_skips_wide_char_continuations() {
            let mut t = term(20, 3);
            put_str(&mut t, "前 hello");
            select(&mut t, (0, 0), (0, 7));
            assert_eq!(t.selected_text(), "前 hello");
        }

        #[test]
        fn selected_text_emits_whole_clusters() {
            let mut t = term(10, 3);
            put_str(&mut t, "e\u{301}x");
            select(&mut t, (0, 0), (0, 1));
            assert_eq!(t.selected_text(), "e\u{301}x");
        }

        #[test]
        fn selected_text_clamps_an_end_past_the_row() {
            let mut t = term(10, 3);
            put_str(&mut t, "abc");
            select(&mut t, (0, 1), (0, 500));
            assert_eq!(t.selected_text(), "bc");
        }

        #[test]
        fn selected_text_spans_scrollback_and_grid() {
            let mut t = term(10, 2);
            lines(&mut t, &["one", "two", "three", "four"]);
            assert_eq!(t.scrollback_len(), 2);
            select(&mut t, (1, 0), (2, 9));
            assert_eq!(t.selected_text(), "two\nthree");
        }

        #[test]
        fn selected_text_drops_paste_block_tag_lines() {
            // Tag lines are skipped without a newline of their own; the line before
            // a dropped closing tag keeps its newline (frozen as-is).
            let mut t = term(20, 5);
            lines(&mut t, &["hello", "```slack", "body", "```/slack"]);
            select(&mut t, (0, 0), (3, 19));
            assert_eq!(t.selected_text(), "hello\nbody\n");
        }

        #[test]
        fn a_bare_fence_is_kept_in_the_selection() {
            let mut t = term(20, 5);
            lines(&mut t, &["```", "code", "```"]);
            select(&mut t, (0, 0), (2, 19));
            assert_eq!(t.selected_text(), "```\ncode\n```");
        }

        #[test]
        fn selection_is_dropped_when_the_screen_is_cleared() {
            let mut t = term(10, 3);
            put_str(&mut t, "abc");
            select(&mut t, (0, 0), (0, 2));
            t.clear_scrollback_and_screen();
            assert!(t.selection.is_none());
        }

        // selected_text_joined (Cmd+Shift+C)

        #[test]
        fn joined_text_merges_consecutive_lines_with_a_space() {
            let mut t = term(10, 4);
            lines(&mut t, &["hello", "world"]);
            select(&mut t, (0, 0), (1, 9));
            assert_eq!(t.selected_text_joined(), "hello world");
        }

        #[test]
        fn joined_text_keeps_paragraphs_and_collapses_blank_runs() {
            let mut t = term(10, 6);
            lines(&mut t, &["a", "b", "", "", "c"]);
            select(&mut t, (0, 0), (4, 9));
            assert_eq!(t.selected_text_joined(), "a b\n\nc");
        }

        #[test]
        fn joined_text_collapses_every_run_of_spaces_indent_included() {
            // Quirk frozen as-is: the space collapse also eats the first line's indent.
            let mut t = term(20, 4);
            lines(&mut t, &["  one   two", "    three"]);
            select(&mut t, (0, 0), (1, 19));
            assert_eq!(t.selected_text_joined(), " one two three");
        }

        #[test]
        fn joined_text_is_empty_without_a_selection() {
            let t = term(10, 3);
            assert_eq!(t.selected_text_joined(), "");
        }

        // url_at

        #[test]
        fn url_under_the_click_with_its_segment() {
            let mut t = term(40, 3);
            put_str(&mut t, "go https://a.com/x now");
            let (segs, url) = t.url_at(0, 5).expect("url");
            assert_eq!(url, "https://a.com/x");
            assert_eq!(segs, vec![(0, 3, 18)], "end column is exclusive");
            assert!(t.url_at(0, 1).is_none(), "click before the url");
            assert!(t.url_at(0, 19).is_none(), "click after the url");
        }

        #[test]
        fn plain_http_is_detected_other_schemes_are_not() {
            let mut t = term(40, 3);
            lines(&mut t, &["http://b.org", "ftp://c.org", "file:///tmp/x"]);
            assert_eq!(t.url_at(0, 0).map(|u| u.1).as_deref(), Some("http://b.org"));
            assert!(t.url_at(1, 2).is_none());
            assert!(t.url_at(2, 2).is_none());
        }

        #[test]
        fn trailing_punctuation_is_not_part_of_the_url() {
            let mut t = term(60, 3);
            put_str(&mut t, "(see https://a.com/x).");
            assert_eq!(t.url_at(0, 6).unwrap().1, "https://a.com/x");
            t.carriage_return();
            t.newline();
            put_str(&mut t, "https://a.com/p?q=1;,:]");
            assert_eq!(t.url_at(1, 0).unwrap().1, "https://a.com/p?q=1");
        }

        #[test]
        fn quotes_angles_and_backticks_end_the_url() {
            let mut t = term(60, 4);
            lines(
                &mut t,
                &["<https://a.com>", "\"https://b.com\"", "`https://c.com`"],
            );
            assert_eq!(t.url_at(0, 3).unwrap().1, "https://a.com");
            assert_eq!(t.url_at(1, 3).unwrap().1, "https://b.com");
            assert_eq!(t.url_at(2, 3).unwrap().1, "https://c.com");
        }

        #[test]
        fn the_url_under_the_click_wins_among_several() {
            let mut t = term(60, 3);
            put_str(&mut t, "https://one.io and https://two.io");
            assert_eq!(t.url_at(0, 2).unwrap().1, "https://one.io");
            assert_eq!(t.url_at(0, 25).unwrap().1, "https://two.io");
            assert!(t.url_at(0, 16).is_none(), "the word between");
        }

        #[test]
        fn a_url_soft_wrapped_over_two_rows_is_one_url() {
            let mut t = term(10, 4);
            put_str(&mut t, "https://example.com/ab");
            let expected = "https://example.com/ab";
            let (segs, url) = t.url_at(0, 3).unwrap();
            assert_eq!(url, expected);
            assert_eq!(segs, vec![(0, 0, 10), (1, 0, 10), (2, 0, 2)]);
            let (segs2, url2) = t.url_at(2, 1).expect("clicking the tail finds it too");
            assert_eq!(url2, expected);
            assert_eq!(segs2, segs);
        }

        #[test]
        fn a_hard_line_break_ends_the_url() {
            let mut t = term(40, 3);
            lines(&mut t, &["https://a.com/", "rest"]);
            assert_eq!(t.url_at(0, 0).unwrap().1, "https://a.com/");
            assert!(t.url_at(1, 1).is_none());
        }

        #[test]
        fn osc8_hyperlink_wins_and_covers_its_cells() {
            let mut t = term(20, 3);
            put_str(&mut t, "see ");
            t.set_hyperlink(Some("https://target.example/doc".into()));
            put_str(&mut t, "click");
            t.set_hyperlink(None);
            put_str(&mut t, " end");
            let (segs, url) = t.url_at(0, 5).unwrap();
            assert_eq!(url, "https://target.example/doc");
            assert_eq!(segs, vec![(0, 4, 9)]);
            assert!(t.url_at(0, 1).is_none());
        }

        #[test]
        fn osc8_hyperlink_segments_on_every_visible_row() {
            let mut t = term(20, 3);
            t.set_hyperlink(Some("https://x.example".into()));
            put_str(&mut t, "one");
            t.set_hyperlink(None);
            t.newline();
            t.carriage_return();
            put_str(&mut t, "and ");
            t.set_hyperlink(Some("https://x.example".into()));
            put_str(&mut t, "two");
            t.set_hyperlink(None);
            let (segs, url) = t.url_at(1, 5).unwrap();
            assert_eq!(url, "https://x.example");
            assert_eq!(segs, vec![(0, 0, 3), (1, 4, 7)]);
        }

        #[test]
        fn url_at_out_of_range_is_none() {
            let mut t = term(20, 3);
            put_str(&mut t, "https://a.com");
            assert!(t.url_at(0, 25).is_none(), "column past the row");
            assert!(t.url_at(7, 0).is_none(), "row past the screen");
        }

        // Pixel → cell (cell 10×20 px)

        #[test]
        fn grid_pos_at_maps_pixels_to_cells() {
            let mut t = term(10, 4);
            lines(&mut t, &["a", "b", "c", "d"]); // full screen: no gravity offset
            assert_eq!(t.y_offset_rows(), 0);
            let at = |x, y| t.grid_pos_at(x, y, 10.0, 20.0);
            assert_eq!(at(0.0, 0.0), Some(GridPos { line: 0, col: 0 }));
            assert_eq!(at(9.9, 19.9), Some(GridPos { line: 0, col: 0 }));
            assert_eq!(at(10.0, 20.0), Some(GridPos { line: 1, col: 1 }));
            assert_eq!(at(95.0, 79.0), Some(GridPos { line: 3, col: 9 }));
            assert_eq!(
                at(500.0, 10.0),
                Some(GridPos { line: 0, col: 9 }),
                "right edge clamps"
            );
            assert_eq!(at(-0.1, 10.0), None, "left of the grid");
            assert_eq!(at(5.0, -0.1), None, "above the grid");
            assert_eq!(at(5.0, 80.0), None, "below the last row");
        }

        #[test]
        fn grid_pos_at_follows_scrollback_and_scroll_offset() {
            let mut t = term(10, 2);
            lines(&mut t, &["one", "two", "three", "four"]);
            assert_eq!(t.scrollback_len(), 2);
            assert_eq!(
                t.grid_pos_at(0.0, 0.0, 10.0, 20.0),
                Some(GridPos { line: 2, col: 0 })
            );
            t.scroll(1);
            assert_eq!(
                t.grid_pos_at(0.0, 0.0, 10.0, 20.0),
                Some(GridPos { line: 1, col: 0 })
            );
            t.scroll(5);
            assert_eq!(
                t.grid_pos_at(0.0, 25.0, 10.0, 20.0),
                Some(GridPos { line: 1, col: 0 })
            );
        }

        #[test]
        fn grid_pos_at_accounts_for_bottom_gravity() {
            // Short shell output sits at the bottom: rows above it are padding.
            let mut t = term(10, 5);
            put_str(&mut t, "$ ls");
            assert_eq!(t.y_offset_rows(), 4);
            assert_eq!(
                t.grid_pos_at(0.0, 0.0, 10.0, 20.0),
                None,
                "padding rows are not cells"
            );
            assert_eq!(
                t.grid_pos_at(15.0, 85.0, 10.0, 20.0),
                Some(GridPos { line: 0, col: 1 })
            );
            assert_eq!(t.sgr_cell_at(15.0, 85.0, 10.0, 20.0), Some((2, 1)));
        }

        #[test]
        fn sgr_cell_at_is_one_based_and_clamps_both_edges() {
            let mut t = term(10, 4);
            lines(&mut t, &["a", "b", "c", "d"]);
            let at = |x, y| t.sgr_cell_at(x, y, 10.0, 20.0);
            assert_eq!(at(0.0, 0.0), Some((1, 1)));
            assert_eq!(at(25.0, 45.0), Some((3, 3)));
            assert_eq!(at(500.0, 500.0), Some((10, 4)), "bottom-right clamps");
            assert_eq!(at(-1.0, 0.0), None);
            assert_eq!(at(0.0, -1.0), None);
        }

        // Selection by click and drag

        fn pos(line: usize, col: u16) -> GridPos {
            GridPos { line, col }
        }

        fn sel_of(t: &TerminalState) -> (GridPos, GridPos, SelectionMode) {
            let s = t.selection.as_ref().expect("selection");
            (s.anchor, s.end, s.mode)
        }

        #[test]
        fn single_click_starts_an_empty_character_selection() {
            let mut t = term(20, 3);
            put_str(&mut t, "hello world");
            t.dirty.store(false, Ordering::Relaxed);
            t.start_selection(pos(0, 3), 1);
            assert_eq!(sel_of(&t), (pos(0, 3), pos(0, 3), SelectionMode::Normal));
            assert!(t.dirty.load(Ordering::Relaxed));
        }

        #[test]
        fn double_click_selects_the_word() {
            let mut t = term(20, 3);
            put_str(&mut t, "hello world");
            t.start_selection(pos(0, 8), 2);
            assert_eq!(sel_of(&t), (pos(0, 6), pos(0, 10), SelectionMode::Word));
            assert_eq!(t.selected_text(), "world");
        }

        #[test]
        fn triple_click_and_more_select_the_whole_row() {
            let mut t = term(20, 3);
            put_str(&mut t, "hello world");
            t.start_selection(pos(0, 2), 3);
            assert_eq!(sel_of(&t), (pos(0, 0), pos(0, 19), SelectionMode::Line));
            assert_eq!(t.selected_text(), "hello world");
            t.start_selection(pos(0, 2), 5);
            assert_eq!(sel_of(&t).2, SelectionMode::Line);
        }

        #[test]
        fn click_count_zero_is_a_character_selection() {
            let mut t = term(20, 3);
            t.start_selection(pos(0, 1), 0);
            assert_eq!(sel_of(&t).2, SelectionMode::Normal);
        }

        #[test]
        fn dragging_a_character_selection_moves_its_end() {
            let mut t = term(20, 3);
            lines(&mut t, &["hello world", "second"]);
            t.start_selection(pos(0, 6), 1);
            t.extend_selection(pos(1, 2));
            assert_eq!(sel_of(&t), (pos(0, 6), pos(1, 2), SelectionMode::Normal));
            assert_eq!(
                t.selected_text(),
                "world
sec"
            );
            t.extend_selection(pos(0, 2));
            assert_eq!(
                t.selected_text(),
                "llo w",
                "dragging back before the anchor"
            );
        }

        #[test]
        fn dragging_a_word_selection_grows_by_whole_words() {
            let mut t = term(30, 3);
            put_str(&mut t, "alpha beta gamma");
            t.start_selection(pos(0, 7), 2); // "beta" 6..9
            t.extend_selection(pos(0, 12)); // into "gamma" 11..15
            assert_eq!(sel_of(&t), (pos(0, 6), pos(0, 15), SelectionMode::Word));
            assert_eq!(t.selected_text(), "beta gamma");
            t.extend_selection(pos(0, 1)); // back into "alpha" 0..4
            assert_eq!(sel_of(&t), (pos(0, 6), pos(0, 0), SelectionMode::Word));
            // Quirk frozen as-is: the anchor stays at the start of the first word, so
            // dragging backward drops the rest of it.
            assert_eq!(t.selected_text(), "alpha b");
        }

        #[test]
        fn dragging_a_line_selection_grows_by_whole_rows() {
            let mut t = term(10, 4);
            lines(&mut t, &["one", "two", "three"]);
            t.start_selection(pos(1, 1), 3);
            t.extend_selection(pos(2, 0));
            assert_eq!(sel_of(&t), (pos(1, 0), pos(2, 9), SelectionMode::Line));
            assert_eq!(
                t.selected_text(),
                "two
three"
            );
            t.extend_selection(pos(0, 5));
            assert_eq!(sel_of(&t), (pos(1, 9), pos(0, 0), SelectionMode::Line));
            assert_eq!(
                t.selected_text(),
                "one
two"
            );
        }

        #[test]
        fn extend_without_a_selection_does_nothing() {
            let mut t = term(10, 3);
            t.extend_selection(pos(0, 3));
            assert!(t.selection.is_none());
        }

        #[test]
        fn mouse_up_after_a_plain_click_clears_and_copies_nothing() {
            let mut t = term(20, 3);
            put_str(&mut t, "hello");
            t.start_selection(pos(0, 2), 1);
            t.dirty.store(false, Ordering::Relaxed);
            assert_eq!(t.finish_selection(), None);
            assert!(t.selection.is_none());
            assert!(t.dirty.load(Ordering::Relaxed));
        }

        #[test]
        fn mouse_up_after_a_drag_returns_the_text_to_copy() {
            let mut t = term(20, 3);
            put_str(&mut t, "hello world");
            t.start_selection(pos(0, 0), 1);
            t.extend_selection(pos(0, 4));
            assert_eq!(t.finish_selection().as_deref(), Some("hello"));
            assert!(t.selection.is_some(), "the selection stays on screen");
        }

        #[test]
        fn mouse_up_after_a_double_click_copies_the_word_even_one_cell_long() {
            let mut t = term(20, 3);
            put_str(&mut t, "a bc");
            t.start_selection(pos(0, 0), 2);
            assert_eq!(t.finish_selection().as_deref(), Some("a"));
        }

        #[test]
        fn mouse_up_over_blank_cells_copies_nothing_and_keeps_the_selection() {
            let mut t = term(20, 3);
            t.start_selection(pos(0, 2), 1);
            t.extend_selection(pos(0, 6));
            assert_eq!(t.finish_selection(), None);
            assert!(t.selection.is_some());
            assert_eq!(t.finish_selection(), None);
        }

        #[test]
        fn drag_past_the_pane_autoscrolls_faster_with_distance() {
            let mut t = term(10, 4);
            lines(&mut t, &["a", "b", "c", "d"]); // rows span 0..80 px
            assert_eq!(t.drag_autoscroll_speed(40.0, 20.0), 0, "on the grid");
            assert_eq!(t.drag_autoscroll_speed(80.0, 20.0), 0, "bottom edge itself");
            assert_eq!(t.drag_autoscroll_speed(-1.0, 20.0), -1);
            assert_eq!(t.drag_autoscroll_speed(-41.0, 20.0), -3);
            assert_eq!(t.drag_autoscroll_speed(81.0, 20.0), 1);
            assert_eq!(t.drag_autoscroll_speed(121.0, 20.0), 3);
            assert_eq!(
                t.drag_autoscroll_speed(5000.0, 20.0),
                10,
                "capped at 10 lines per tick"
            );
            assert_eq!(t.drag_autoscroll_speed(-5000.0, 20.0), -10);
        }

        #[test]
        fn drag_above_bottom_gravity_padding_scrolls_up() {
            let mut t = term(10, 5);
            put_str(&mut t, "$ ls"); // 4 padding rows: grid starts at 80 px
            assert_eq!(t.drag_autoscroll_speed(70.0, 20.0), -1);
            assert_eq!(t.drag_autoscroll_speed(90.0, 20.0), 0);
        }

        #[test]
        fn url_at_reads_visible_rows_when_scrolled_back() {
            let mut t = term(30, 2);
            lines(&mut t, &["https://old.example", "b", "c", "d"]);
            assert!(t.scrollback_len() >= 2);
            assert!(t.url_at(0, 2).is_none(), "live screen shows c/d");
            t.scroll(t.scrollback_len() as i32);
            assert_eq!(t.url_at(0, 2).unwrap().1, "https://old.example");
        }
    }

    // --- content_generation: what the Ctrl+F filter keys its matches on ---

    /// Push `n` numbered lines ("line 0", "line 1", ...) through the grid.
    fn push_lines(t: &mut TerminalState, from: usize, n: usize) {
        for i in from..from + n {
            t.carriage_return();
            put_str(t, &format!("line {}", i));
            t.newline();
        }
    }

    #[test]
    fn content_generation_moves_when_full_scrollback_trims() {
        // 3 rows, scrollback of 5: after 10 lines the buffer is full and every
        // new line drops the oldest one, shifting all absolute indices.
        let mut t = TerminalState::new(20, 3, 5, FG, BG);
        push_lines(&mut t, 0, 10);
        assert_eq!(t.scrollback_len(), 5);
        let before = t.search_lines("line 7");
        assert_eq!(before.len(), 1);
        let g0 = t.content_generation();

        push_lines(&mut t, 10, 1);
        assert_eq!(t.scrollback_len(), 5, "1-in/1-out");
        assert_ne!(
            t.content_generation(),
            g0,
            "a trim must invalidate cached indices"
        );
        let after = t.search_lines("line 7");
        assert_eq!(
            after[0].abs_line + 1,
            before[0].abs_line,
            "the same line now sits one index higher: the old index is stale"
        );
    }

    #[test]
    fn content_generation_stable_without_changes() {
        let mut t = term(20, 3);
        push_lines(&mut t, 0, 4);
        let g0 = t.content_generation();
        let _ = t.search_lines("line");
        t.scroll(1);
        assert_eq!(
            t.content_generation(),
            g0,
            "reading and scrolling change no content"
        );
    }

    #[test]
    fn content_generation_moves_on_reflow_and_clear() {
        let mut t = term(20, 3);
        push_lines(&mut t, 0, 6);
        let g0 = t.content_generation();
        t.resize(20, 3);
        assert_eq!(t.content_generation(), g0, "same size is a no-op");
        t.resize(10, 3);
        let after_resize = t.content_generation();
        assert_ne!(after_resize, g0, "a reflow rebuilds the lines");
        t.clear_scrollback_and_screen();
        assert_ne!(t.content_generation(), after_resize);
    }

    #[test]
    fn search_lines_indexes_scrollback_then_grid_case_insensitively() {
        let mut t = term(20, 3);
        push_lines(&mut t, 0, 5); // lines 0..=2 in scrollback, 3..=4 on the grid
        let sb = t.scrollback_len();
        assert_eq!(sb, 3);
        let hits = t.search_lines("LINE 4");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].abs_line,
            sb + 1,
            "grid row 1 = scrollback length + 1"
        );
        assert_eq!(hits[0].text, "line 4");
        assert_eq!(t.search_lines("Line 0")[0].abs_line, 0);
        // Non-ASCII lines take the Unicode lowercasing path.
        t.carriage_return();
        put_str(&mut t, "ÉCOLE");
        assert_eq!(t.search_lines("école").len(), 1);
    }

    // --- Resize/reflow cost on a full default scrollback (manual bench) ---
    // cargo test --release bench_resize_reflow -- --ignored --nocapture

    #[test]
    #[ignore]
    fn bench_resize_reflow() {
        use std::time::Instant;
        let limit = crate::config::TerminalConfig::default().scrollback;
        let build = || -> TerminalState {
            let mut t = TerminalState::new(200, 50, limit, FG, BG);
            let mut seed: u64 = 0x9E3779B97F4A7C15;
            let mut rnd = move |n: u64| -> u64 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % n
            };
            let words = [
                "cargo",
                "build",
                "warning:",
                "src/main.rs",
                "fn",
                "let",
                "error[E0308]",
                "-->",
                "Compiling",
                "kova",
                "v2.0.1",
                "|",
                "=",
                "note:",
                "ok",
                "test",
                "passed",
            ];
            let wide = ["日本語", "✅", "🚀", "中文"];
            let total = limit + 50 + 200;
            for _ in 0..total {
                if rnd(100) < 60 {
                    let target = 40 + rnd(81) as usize;
                    let mut len = 0usize;
                    while len < target {
                        if rnd(10) == 0 {
                            t.set_sgr(&[(31 + rnd(6)) as u16]);
                        }
                        if rnd(25) == 0 {
                            let w = wide[rnd(wide.len() as u64) as usize];
                            put_str(&mut t, w);
                            len += w.chars().count() * 2;
                        } else {
                            let w = words[rnd(words.len() as u64) as usize];
                            put_str(&mut t, w);
                            len += w.len();
                        }
                        t.set_sgr(&[0]);
                        t.put_char(' ');
                        len += 1;
                    }
                } else if rnd(2) == 0 {
                    let n = rnd(15) as usize;
                    put_str(&mut t, &"x".repeat(n));
                }
                t.newline();
                t.carriage_return();
            }
            t
        };

        let t0 = Instant::now();
        let base = build();
        eprintln!(
            "fill: scrollback_len={} (limit {limit}) in {:?}",
            base.scrollback_len(),
            t0.elapsed()
        );
        assert_eq!(base.scrollback_len(), limit);

        // (a) one resize 200 -> 199 cols
        let mut t = build();
        let s = Instant::now();
        t.resize(199, 50);
        eprintln!(
            "(a) 200->199 cols, 1 resize: {:?} (scrollback after {})",
            s.elapsed(),
            t.scrollback_len()
        );

        // (b) live drag: 30 resizes 200 -> 170, one column at a time
        let mut t = build();
        let s = Instant::now();
        let mut steps = Vec::new();
        for c in (170..200u16).rev() {
            let st = Instant::now();
            t.resize(c, 50);
            steps.push(st.elapsed());
        }
        let total = s.elapsed();
        let max = steps.iter().max().unwrap();
        let min = steps.iter().min().unwrap();
        eprintln!(
            "(b) 30 resizes 200->170: total {:?}, mean {:?}/step, min {:?}, max {:?}",
            total,
            total / 30,
            min,
            max
        );

        // (c) rows-only resize (cols unchanged)
        let mut t = build();
        let s = Instant::now();
        t.resize(200, 40);
        eprintln!("(c) rows-only 50->40: {:?}", s.elapsed());
        let s = Instant::now();
        t.resize(200, 50);
        eprintln!("(c) rows-only 40->50: {:?}", s.elapsed());

        // (d) same as (a) in alt screen
        let mut t = build();
        t.enter_alt_screen();
        let s = Instant::now();
        t.resize(199, 50);
        eprintln!("(d) alt screen 200->199 cols: {:?}", s.elapsed());
    }
}
