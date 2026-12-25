//! Kova's terminal, as a library (docs/embedding.md).
//!
//! Two clients share this code: Kova.app (`src/main.rs`, which drives
//! `app::AppDelegate`) and any other host that links the static library
//! through the C API of `capi` (`include/kova.h`) — e.g. a host app with one pane per document.

pub mod app;
pub mod capi;
pub mod config;
pub mod session;

mod agent_scan;
mod agent_session;
mod anchors;
mod appkit_input;
mod ask;
mod auto_pause;
mod ask_card;
mod card_edits;
mod card_view;
mod pane_ui;
mod ui_board;
mod ui_cli;
mod decision_card;
mod bookmarks;
mod claude_history;
mod pane_search;
mod claude_session;
mod closed_pane;
mod cut_tasks;
mod codex_session;
mod embed;
mod events;
mod home;
mod tazu_session;
mod input;
mod ipc;
mod keybindings;
mod launchers;
mod link;
mod notification;
mod omp_session;
mod pane;
mod pane_history;
mod pi_session;
mod raf;
mod recent_projects;
mod renderer;
mod resize_repair;
mod search_history;
mod surface;
mod tab_colors;
mod terminal;
mod update_check;
mod window;

/// `kova ui …` (see `ui_cli::USAGE`): returns the exit code.
pub fn ui_cli(args: &[String]) -> i32 {
    ui_cli::run(args)
}

/// `kova link …` (see `link::cli::USAGE`): returns the exit code.
pub fn link_cli(args: &[String]) -> i32 {
    link::run_cli(args)
}

/// `kova ask …` (see `ask::USAGE`): returns the exit code.
pub fn ask_cli(args: &[String]) -> i32 {
    ask::run_cli(args)
}

/// Process RSS (Resident Set Size) in MB via mach API.
pub(crate) fn get_rss_mb() -> f64 {
    unsafe {
        let mut info: libc::mach_task_basic_info_data_t = std::mem::zeroed();
        let mut count = (std::mem::size_of::<libc::mach_task_basic_info_data_t>()
            / std::mem::size_of::<libc::natural_t>()) as u32;
        let kr = libc::task_info(
            #[allow(deprecated)]
            libc::mach_task_self_,
            libc::MACH_TASK_BASIC_INFO,
            &mut info as *mut _ as *mut i32,
            &mut count,
        );
        if kr == 0 {
            info.resident_size as f64 / (1024.0 * 1024.0)
        } else {
            -1.0
        }
    }
}
