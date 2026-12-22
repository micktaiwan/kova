//! `find-panes` in the windows: what the search needs of each open pane, taken
//! on the main thread, then the search itself on a worker that answers the
//! socket. The ranking is in `crate::pane_search`.

use super::home_column::{for_each_view, state_of};
use super::*;
use crate::agent_session::Agent;
use crate::home;
use crate::ipc::IpcResponse;
use crate::pane_search::{self, OpenPane};

/// The home tab is left out: its agent talks about every subject, so it would
/// answer every question.
pub fn find_panes(query: String, limit: usize, responder: std::sync::mpsc::Sender<IpcResponse>) {
    let user_home = std::env::var("HOME").unwrap_or_default();
    let mut hidden_dirs = Vec::new();
    let mut panes = Vec::new();
    let mut terminals = std::collections::HashMap::new();
    let mut live: Vec<(Agent, String)> =
        crate::claude_session::live_session_ids().into_iter().map(|id| (Agent::Claude, id)).collect();
    for_each_view(|view| {
        if let Some(config) = view.ivars().config.get() {
            hidden_dirs = config.home.hidden_dirs.clone();
        }
        for tab in view.ivars().tabs.borrow().iter() {
            let tab_title = tab.title();
            tab.for_each_pane(&mut |pane| {
                let session = pane.agent_kind().zip(pane.agent_session_id()).or_else(|| pane.dormant_session());
                live.extend(session.clone());
                if tab.home.is_some() || pane.ui_pane.get() {
                    return;
                }
                let cwd = pane.cached_cwd().unwrap_or_default();
                terminals.insert(pane.id, pane.terminal.clone());
                panes.push(OpenPane {
                    id: pane.id,
                    tab_id: tab.id,
                    tab: tab_title.clone(),
                    title: pane.display_title("shell"),
                    subject: pane.subject.clone(),
                    hidden: home::under_any(&cwd, &hidden_dirs, &user_home),
                    cwd,
                    session,
                    state: state_of(pane).name(),
                });
            });
        }
    });
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let terms = crate::claude_history::split_terms(&query);
        // First, as it refreshes the index the open panes are then matched on.
        let closed = crate::claude_history::mentions(&terms, &live, limit);
        let sessions: Vec<_> = panes.iter().filter_map(|p| p.session.clone()).collect();
        let said = crate::claude_history::texts_of(&sessions);
        let screen = |id| {
            terminals.get(&id).map_or_else(String::new, |t| t.read().dump_text(crate::terminal::DumpMode::All, true).text)
        };
        let data = pane_search::answer(
            &terms,
            &panes,
            &said,
            screen,
            closed,
            |cwd| home::under_any(cwd, &hidden_dirs, &user_home),
            limit,
        );
        log::info!("find-panes: {} pane(s) of {} in {:?}", data["panes_total"], panes.len(), started.elapsed());
        let _ = responder.send(IpcResponse::Ok { data: Some(data) });
    });
}
