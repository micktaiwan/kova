use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub font: FontConfig,
    pub colors: ColorsConfig,
    pub window: WindowConfig,
    pub terminal: TerminalConfig,
    pub status_bar: StatusBarConfig,
    pub tab_bar: TabBarConfig,
    pub splits: SplitsConfig,
    pub global_status_bar: GlobalStatusBarConfig,
    pub bookmarks: BookmarksConfig,
    pub switcher: SwitcherConfig,
    pub keys: KeysConfig,
    pub agents: AgentsConfig,
    pub home: HomeConfig,
}

/// The home tab (`docs/home-tab-spec.md`), read at launch.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HomeConfig {
    /// Typed and run in the home tab Kova creates when there is none. Empty
    /// (the default): Kova creates no home tab by itself.
    pub command: String,
    /// Where it starts; empty is the home directory. `~` is understood.
    pub cwd: String,
    pub title: String,
    /// Panes in or under these directories never show under "Waiting for you".
    pub hidden_dirs: Vec<String>,
    /// Show the column on every tab of the home tab's window, not only there.
    pub column_on_every_tab: bool,
}

impl Default for HomeConfig {
    fn default() -> Self {
        HomeConfig {
            command: String::new(),
            cwd: String::new(),
            title: "Home".into(),
            hidden_dirs: Vec::new(),
            column_on_every_tab: false,
        }
    }
}

/// What Kova does on its own with the coding agents running in its panes.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// Pause an agent (as `p` in Cmd+P does) once it has sat idle and
    /// unfocused for `auto_pause_hours`. Off by default. Both keys are changed
    /// at run time by the `auto-pause` IPC command, which writes them back.
    pub auto_pause: bool,
    pub auto_pause_hours: f64,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        AgentsConfig { auto_pause: false, auto_pause_hours: crate::auto_pause::DEFAULT_HOURS }
    }
}

impl AgentsConfig {
    pub fn auto_pause_settings(&self) -> crate::auto_pause::Settings {
        crate::auto_pause::Settings { enabled: self.auto_pause, hours: self.auto_pause_hours }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FontConfig {
    pub family: String,
    pub size: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ColorsConfig {
    pub foreground: [f32; 3],
    pub background: [f32; 3],
    pub cursor: [f32; 3],
    /// The body of a tagged block (see `terminal::paste_block`): the part of an
    /// answer meant to leave the terminal rather than be read in it.
    pub paste_block: [f32; 3],
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WindowConfig {
    pub width: f64,
    pub height: f64,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    pub columns: u16,
    pub rows: u16,
    pub scrollback: usize,
    pub fps: u32,
    pub cursor_blink_frames: u32,
    pub scroll_sensitivity: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct StatusBarConfig {
    pub enabled: bool,
    pub bg_color: [f32; 3],
    pub fg_color: [f32; 3],
    pub cwd_color: [f32; 3],
    pub branch_color: [f32; 3],
    pub scroll_color: [f32; 3],
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct GlobalStatusBarConfig {
    pub bg_color: [f32; 3],
    pub fg_color: [f32; 3],
    pub time_color: [f32; 3],
    pub scroll_indicator_color: [f32; 3],
}

/// Colors of a bookmarked conversation: the band its row wears in the pane
/// switcher (Cmd+P), and the status bar of the pane that still holds it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BookmarksConfig {
    /// Status-bar background of a pane holding a bookmarked conversation.
    pub bar_bg: [f32; 3],
    /// Switcher row background of a bookmarked pane that is not selected.
    pub row_bg: [f32; 3],
    /// Same row when the selection is on it.
    pub row_selected_bg: [f32; 3],
    /// Text drawn on that band — dark by default, since the band is light.
    pub row_fg: [f32; 4],
    /// Dimmer text on the same band (process name, minimized rows).
    pub row_dim_fg: [f32; 4],
}

impl Default for BookmarksConfig {
    fn default() -> Self {
        BookmarksConfig {
            // Deep enough to sit under the status bar's usual palette (cwd grey,
            // branch green, scroll amber) without washing it out, and to read as
            // a state rather than an alarm — the bell and completion bars own the
            // loud end of the range.
            bar_bg: [0.05, 0.09, 0.24],
            // A light band, dark text on it. The selected variant is the same hue
            // pushed harder, so selection still reads on a row that already has a
            // background of its own.
            row_bg: [0.69, 0.78, 0.86],
            row_selected_bg: [0.51, 0.64, 0.79],
            row_fg: [0.05, 0.07, 0.12, 1.0],
            row_dim_fg: [0.22, 0.30, 0.42, 1.0],
        }
    }
}

/// The pane switcher (Cmd+P).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SwitcherConfig {
    /// Band under the selected row — the cursor of the list.
    pub selected_bg: [f32; 3],
}

impl Default for SwitcherConfig {
    fn default() -> Self {
        SwitcherConfig { selected_bg: [0.25, 0.35, 0.55] }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SplitsConfig {
    pub min_width: f32,
    /// How much an unfocused pane is faded, 0.0 (not at all) .. 1.0 (invisible).
    pub dim_opacity: f32,
    /// What the fade applies to: the whole pane, or only its text.
    pub dim_mode: DimMode,
    /// Thickness in points of the outline drawn around the focused pane.
    /// 0.0 disables it.
    pub focus_border_width: f32,
    pub focus_border_color: [f32; 3],
}

/// How an unfocused pane is faded. `Full` lays a veil over everything, which
/// also washes out the colours a TUI painted; `Text` leaves every background
/// alone and only fades the glyphs, so a colourful pane stays readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DimMode {
    Full,
    Text,
}

impl Default for SplitsConfig {
    fn default() -> Self {
        SplitsConfig {
            min_width: 300.0,
            dim_opacity: 0.3,
            dim_mode: DimMode::Full,
            focus_border_width: 2.0,
            focus_border_color: [0.4, 0.6, 1.0],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TabBarConfig {
    pub bg_color: [f32; 3],
    pub fg_color: [f32; 3],
    pub active_bg: [f32; 3],
}

impl Default for TabBarConfig {
    fn default() -> Self {
        TabBarConfig {
            bg_color: [0.12, 0.12, 0.14],
            fg_color: [0.5, 0.5, 0.55],
            active_bg: [0.22, 0.22, 0.26],
        }
    }
}

impl Default for StatusBarConfig {
    fn default() -> Self {
        StatusBarConfig {
            enabled: true,
            bg_color: [0.15, 0.15, 0.18],
            fg_color: [0.8, 0.8, 0.85],
            cwd_color: [0.6, 0.6, 0.65],
            branch_color: [0.4, 0.7, 0.5],
            scroll_color: [0.8, 0.6, 0.3],
        }
    }
}

impl Default for GlobalStatusBarConfig {
    fn default() -> Self {
        GlobalStatusBarConfig {
            bg_color: [0.10, 0.10, 0.12],
            fg_color: [0.8, 0.8, 0.85],
            time_color: [0.65, 0.65, 0.7],
            scroll_indicator_color: [0.8, 0.6, 0.3],
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            font: FontConfig::default(),
            colors: ColorsConfig::default(),
            window: WindowConfig::default(),
            terminal: TerminalConfig::default(),
            status_bar: StatusBarConfig::default(),
            tab_bar: TabBarConfig::default(),
            splits: SplitsConfig::default(),
            global_status_bar: GlobalStatusBarConfig::default(),
            bookmarks: BookmarksConfig::default(),
            switcher: SwitcherConfig::default(),
            keys: KeysConfig::default(),
            agents: AgentsConfig::default(),
            home: HomeConfig::default(),
        }
    }
}

impl Default for FontConfig {
    fn default() -> Self {
        FontConfig {
            family: "Hack".to_string(),
            size: 13.0,
        }
    }
}

impl Default for ColorsConfig {
    fn default() -> Self {
        ColorsConfig {
            foreground: [1.0, 1.0, 1.0],
            background: [0.1, 0.1, 0.12],
            cursor: [0.8, 0.8, 0.8],
            paste_block: [0.60, 0.80, 1.0],
        }
    }
}

impl Default for WindowConfig {
    fn default() -> Self {
        WindowConfig {
            width: 800.0,
            height: 600.0,
            x: 200.0,
            y: 200.0,
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        TerminalConfig {
            columns: 80,
            rows: 24,
            scrollback: 10_000,
            fps: 60,
            cursor_blink_frames: 60,
            scroll_sensitivity: 6.0,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("Failed to read config at {}: {}", path.display(), e);
                }
                return Config::default();
            }
        };
        match toml::from_str::<Config>(&content) {
            Ok(mut config) => {
                log::info!("Loaded config from {}", path.display());
                config.sanitize();
                config
            }
            Err(e) => {
                log::warn!("Invalid config at {}: {}. Using defaults.", path.display(), e);
                Config::default()
            }
        }
    }

    /// Clamp fields that would break the app if left at pathological values
    /// (zero rows/cols, negative fps, etc.). Falls back to defaults field-by-field.
    fn sanitize(&mut self) {
        let d = TerminalConfig::default();
        if self.terminal.columns == 0 {
            log::warn!("config: terminal.columns=0, using default {}", d.columns);
            self.terminal.columns = d.columns;
        }
        if self.terminal.rows == 0 {
            log::warn!("config: terminal.rows=0, using default {}", d.rows);
            self.terminal.rows = d.rows;
        }
        if self.terminal.fps == 0 {
            self.terminal.fps = d.fps;
        }
        let ds = SplitsConfig::default();
        if !(0.0..=1.0).contains(&self.splits.dim_opacity) {
            log::warn!("config: splits.dim_opacity out of 0..1, using default {}", ds.dim_opacity);
            self.splits.dim_opacity = ds.dim_opacity;
        }
        if !(0.0..=64.0).contains(&self.splits.focus_border_width) {
            log::warn!("config: splits.focus_border_width out of 0..64, using default {}", ds.focus_border_width);
            self.splits.focus_border_width = ds.focus_border_width;
        }
        if !crate::auto_pause::valid_hours(self.agents.auto_pause_hours) {
            log::warn!(
                "config: agents.auto_pause_hours must be > 0, using default {}",
                crate::auto_pause::DEFAULT_HOURS
            );
            self.agents.auto_pause_hours = crate::auto_pause::DEFAULT_HOURS;
        }
        if self.font.size <= 0.0 {
            let ds = FontConfig::default().size;
            log::warn!("config: font.size<=0, using default {}", ds);
            self.font.size = ds;
        }
    }
}


pub(crate) fn config_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config/kova/config.toml")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KeysConfig {
    pub new_tab: String,
    pub close_pane_or_tab: String,
    pub vsplit: String,
    pub hsplit: String,
    pub vsplit_root: String,
    pub hsplit_root: String,
    pub new_window: String,
    pub close_window: String,
    pub kill_window: String,
    pub copy: String,
    pub copy_raw: String,
    pub paste: String,
    pub toggle_filter: String,
    pub prev_tab: String,
    pub next_tab: String,
    pub rename_tab: String,
    pub rename_pane: String,
    pub detach_tab: String,
    pub break_pane: String,
    pub merge_tab: String,
    pub merge_window: String,

    pub switch_tab_1: String,
    pub switch_tab_2: String,
    pub switch_tab_3: String,
    pub switch_tab_4: String,
    pub switch_tab_5: String,
    pub switch_tab_6: String,
    pub switch_tab_7: String,
    pub switch_tab_8: String,
    pub switch_tab_9: String,
    pub navigate_up: String,
    pub navigate_down: String,
    pub navigate_left: String,
    pub navigate_right: String,
    pub swap_up: String,
    pub swap_down: String,
    pub swap_left: String,
    pub swap_right: String,
    pub reparent_up: String,
    pub reparent_down: String,
    pub reparent_left: String,
    pub reparent_right: String,
    pub resize_left: String,
    pub resize_right: String,
    pub resize_up: String,
    pub resize_down: String,
    pub edge_grow_left: String,
    pub edge_grow_right: String,
    pub minimize_pane: String,
    pub restore_minimized: String,
    pub toggle_help: String,
    pub close_tab: String,
    pub reopen_closed_pane: String,
    pub open_recent_project: String,
    pub open_search: String,
    pub open_pane_switcher: String,
    pub open_unread_switcher: String,
    pub open_working_switcher: String,
    pub toggle_bookmark: String,
    pub toggle_anchor: String,
    pub focus_anchor: String,
    pub equalize: String,
    pub repaint_pane: String,
    pub next_attention: String,
    pub history_back: String,
    pub history_forward: String,
    pub terminal: TerminalKeysConfig,
}

impl Default for KeysConfig {
    fn default() -> Self {
        KeysConfig {
            new_tab: "cmd+t".into(),
            close_pane_or_tab: "cmd+w".into(),
            vsplit: "cmd+d".into(),
            hsplit: "cmd+shift+d".into(),
            vsplit_root: "cmd+e".into(),
            hsplit_root: "cmd+shift+e".into(),
            new_window: "cmd+n".into(),
            close_window: "cmd+q".into(),
            kill_window: "cmd+option+q".into(),
            copy: "cmd+c".into(),
            copy_raw: "cmd+shift+c".into(),
            paste: "cmd+v".into(),
            toggle_filter: "cmd+f".into(),
            prev_tab: "cmd+shift+[".into(),
            next_tab: "cmd+shift+]".into(),
            rename_tab: "cmd+shift+r".into(),
            rename_pane: "cmd+option+r".into(),
            detach_tab: "cmd+shift+t".into(),
            break_pane: "cmd+ctrl+t".into(),
            merge_tab: "cmd+ctrl+m".into(),
            merge_window: "cmd+ctrl+shift+m".into(),

            switch_tab_1: "cmd+1".into(),
            switch_tab_2: "cmd+2".into(),
            switch_tab_3: "cmd+3".into(),
            switch_tab_4: "cmd+4".into(),
            switch_tab_5: "cmd+5".into(),
            switch_tab_6: "cmd+6".into(),
            switch_tab_7: "cmd+7".into(),
            switch_tab_8: "cmd+8".into(),
            switch_tab_9: "cmd+9".into(),
            navigate_up: "cmd+option+up".into(),
            navigate_down: "cmd+option+down".into(),
            navigate_left: "cmd+option+left".into(),
            navigate_right: "cmd+option+right".into(),
            swap_up: "cmd+shift+up".into(),
            swap_down: "cmd+shift+down".into(),
            swap_left: "cmd+shift+left".into(),
            swap_right: "cmd+shift+right".into(),
            reparent_up: "cmd+ctrl+shift+up".into(),
            reparent_down: "cmd+ctrl+shift+down".into(),
            reparent_left: "cmd+ctrl+shift+left".into(),
            reparent_right: "cmd+ctrl+shift+right".into(),
            resize_left: "cmd+ctrl+left".into(),
            resize_right: "cmd+ctrl+right".into(),
            resize_up: "cmd+ctrl+up".into(),
            resize_down: "cmd+ctrl+down".into(),
            edge_grow_left: "cmd+ctrl+option+left".into(),
            edge_grow_right: "cmd+ctrl+option+right".into(),
            minimize_pane: "cmd+m".into(),
            restore_minimized: "cmd+option+m".into(),
            toggle_help: "cmd+shift+/".into(),
            close_tab: "cmd+shift+w".into(),
            reopen_closed_pane: "cmd+shift+z".into(),
            open_recent_project: "cmd+o".into(),
            open_search: "cmd+shift+f".into(),
            open_pane_switcher: "cmd+p".into(),
            open_unread_switcher: "cmd+shift+j".into(),
            open_working_switcher: "cmd+shift+h".into(),
            toggle_bookmark: "cmd+b".into(),
            toggle_anchor: "cmd+shift+a".into(),
            focus_anchor: "cmd+a".into(),
            equalize: "cmd+shift++".into(),
            repaint_pane: "cmd+r".into(),
            next_attention: "cmd+j".into(),
            history_back: "cmd+shift+option+left".into(),
            history_forward: "cmd+shift+option+right".into(),
            terminal: TerminalKeysConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TerminalKeysConfig {
    pub kill_line: String,
    pub home: String,
    pub end: String,
    pub word_back: String,
    pub word_forward: String,
    pub shift_enter: String,
}

impl Default for TerminalKeysConfig {
    fn default() -> Self {
        TerminalKeysConfig {
            kill_line: "cmd+backspace".into(),
            home: "cmd+left".into(),
            end: "cmd+right".into(),
            word_back: "option+left".into(),
            word_forward: "option+right".into(),
            shift_enter: "shift+enter".into(),
        }
    }
}
