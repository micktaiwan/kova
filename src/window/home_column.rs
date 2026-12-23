//! The home tab in its window (`docs/home-tab-spec.md`): gathering the panes
//! its column names, the clicks on it, the gestures refused on the tab, and
//! its creation from the config. What needs no window is in `crate::home`.

use super::*;
use crate::home::{self, PaneFacts, PaneState, Row};
use std::time::{Duration, Instant};

/// How often the column re-reads the panes while it is on screen.
const REFRESH: Duration = Duration::from_millis(500);
/// How often a missing home tab is created again when the config asks for one.
const CREATE_EVERY: Duration = Duration::from_secs(5);

const REFUSED: &str = "This is the home tab: it stays first, alone and open (right-click it to unmark it)";
const REFUSED_SPLIT: &str = "The home tab holds one pane: open the new one in another tab";

/// When the config last had its home tab checked, and whether the user
/// unmarked it since launch (it is then not created again).
static CREATION: parking_lot::Mutex<(Option<Instant>, bool)> = parking_lot::Mutex::new((None, false));

/// Where a closed conversation ran, asked of the history index off the main
/// thread: `None` inside when no transcript has it.
pub(super) struct Lookup {
    session_id: String,
    answer: std::sync::mpsc::Receiver<Option<(crate::agent_session::Agent, String)>>,
}

/// Every Kova view, whatever its window.
pub(super) fn for_each_view(mut f: impl FnMut(&KovaView)) {
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    let windows = NSApplication::sharedApplication(mtm).windows();
    for i in 0..windows.count() {
        let win = windows.objectAtIndex(i);
        if let Some(view) = crate::app::kova_view(&win) {
            f(view);
        }
    }
}

pub(super) fn state_of(pane: &Pane) -> PaneState {
    if pane.is_working() || pane.has_background_work() {
        PaneState::Working
    } else if pane.is_paused() || pane.dormant_session_id().is_some() {
        if pane.still_waits() { PaneState::AsleepWaiting } else { PaneState::Asleep }
    } else if pane.is_awaiting() || pane.still_waits() {
        PaneState::Waiting
    } else {
        PaneState::Idle
    }
}

impl KovaView {
    /// `tab` is drawn with the column: the home tab, or any tab of its window
    /// when the config asks for it.
    pub(super) fn has_home_column(&self, tab: &Tab) -> bool {
        tab.home.is_some() || self.ivars().home_everywhere.get()
    }

    /// Width a tab with several panes has for them: the window's, less the
    /// column when it is on every tab. The home tab holds one pane that never
    /// scrolls, so it has no need of its own answer.
    pub(super) fn pane_area_width(&self) -> f32 {
        let screen_w = self.drawable_viewport().width;
        if self.ivars().home_everywhere.get() { screen_w - self.column_width() } else { screen_w }
    }

    /// Width the column takes from `tab`'s panes: 0 for a tab without it, and
    /// in a window too narrow for it.
    pub(super) fn home_inset(&self, tab: &Tab) -> f32 {
        if self.has_home_column(tab) { self.column_width() } else { 0.0 }
    }

    fn column_width(&self) -> f32 {
        let screen_w = self.drawable_viewport().width;
        self.cell_size().map_or(0.0, |(cell_w, _)| home::column_width(screen_w, cell_w))
    }

    fn holds_home_tab(&self) -> bool {
        self.ivars().tabs.borrow().iter().any(|t| t.home.is_some())
    }

    /// The home tab is on screen in this window.
    pub(super) fn home_on_screen(&self) -> bool {
        self.ivars().tabs.borrow().get(self.ivars().active_tab.get()).is_some_and(|t| t.home.is_some())
    }

    /// Say no to a gesture that would close, move or merge the tab on screen
    /// when it is the home tab. True when refused.
    pub(super) fn refuse_on_home(&self) -> bool {
        let refused = self.home_on_screen();
        if refused {
            self.set_transient_status(REFUSED);
        }
        refused
    }

    /// Same for a split of the pane `anchor`.
    pub(super) fn refuse_split_on_home(&self, anchor: PaneId) -> bool {
        let refused = self.ivars().tabs.borrow().iter().any(|t| t.home.is_some() && t.contains(anchor));
        if refused {
            self.set_transient_status(REFUSED_SPLIT);
        }
        refused
    }

    /// `switch-tab-1` in a window without the home tab, when another has it:
    /// go there. False when there is nowhere else to go.
    pub(super) fn go_home_elsewhere(&self) -> bool {
        if self.holds_home_tab() {
            return false;
        }
        let mut target = None;
        for_each_view(|view| {
            if let Some(tab) = view.ivars().tabs.borrow().iter().find(|t| t.home.is_some()) {
                target = Some(tab.focused_pane);
            }
        });
        let Some(pane_id) = target else { return false };
        attention::focus_pane_in_any_window(pane_id);
        true
    }

    /// Once a frame: the tab's rules, then its column. Runs with no tab
    /// borrowed.
    pub(super) fn tick_home(&self) {
        let ivars = self.ivars();
        self.create_configured_home();
        self.finish_reopen();
        let mut active = ivars.active_tab.get();
        let changed = home::enforce(&mut ivars.tabs.borrow_mut(), &mut active, self.backing_scale());
        if changed {
            // A drag holds a tab by its index.
            ivars.drag_tab.set(None);
            ivars.active_tab.set(active);
            self.resize_all_panes();
            self.request_frame();
        }

        let everywhere = ivars.config.get().is_some_and(|c| c.home.column_on_every_tab) && self.holds_home_tab();
        if ivars.home_everywhere.replace(everywhere) != everywhere {
            let (area_w, min_w) = (self.pane_area_width(), self.min_split_width_px());
            for tab in ivars.tabs.borrow_mut().iter_mut() {
                tab.clamp_scroll(area_w, min_w);
            }
            self.resize_all_panes();
            self.request_frame();
        }

        if !everywhere && !self.home_on_screen() {
            // Read again the moment it is shown.
            ivars.home_read_at.set(None);
            return;
        }
        // "Just left" names another pane as soon as the user moves.
        let here = self.pane_here();
        if ivars.home_here.replace(here) != here {
            ivars.home_read_at.set(None);
        }
        if ivars.home_read_at.get().is_some_and(|at| at.elapsed() < REFRESH) {
            return;
        }
        ivars.home_read_at.set(Some(Instant::now()));
        let facts = self.pane_facts();
        if let Some(home) = ivars.tabs.borrow_mut().iter_mut().find_map(|t| t.home.as_mut()) {
            home.settle(&facts);
        }
        let rows = self.home_rows_of(&facts);
        if **ivars.home_rows.borrow() != rows {
            *ivars.home_rows.borrow_mut() = Arc::new(rows);
        }
    }

    /// The column's rows as of now, whether or not it is on screen.
    fn read_home_rows(&self) -> Vec<Row> {
        self.home_rows_of(&self.pane_facts())
    }

    fn home_rows_of(&self, facts: &[PaneFacts]) -> Vec<Row> {
        let (home_pane, here, topics) = {
            let tabs = self.ivars().tabs.borrow();
            let here = tabs.get(self.ivars().active_tab.get()).map(|t| t.focused_pane);
            let Some(tab) = tabs.iter().find(|t| t.home.is_some()) else { return Vec::new() };
            (tab.focused_pane, here.unwrap_or(tab.focused_pane), tab.home.as_ref().map(|h| h.topics.clone()).unwrap_or_default())
        };
        let just_left = crate::pane_history::last_other_than(&[home_pane, here], &pane_history_state);
        home::rows(&topics, facts, just_left)
    }

    /// Every open pane of every window but the home one.
    fn pane_facts(&self) -> Vec<PaneFacts> {
        let hidden_dirs = self.ivars().config.get().map(|c| c.home.hidden_dirs.clone()).unwrap_or_default();
        let user_home = std::env::var("HOME").unwrap_or_default();
        let mut out = Vec::new();
        for_each_view(|view| {
            for tab in view.ivars().tabs.borrow().iter().filter(|t| t.home.is_none()) {
                let (tab_title, tab_color) = (tab.title(), tab.color);
                tab.for_each_pane(&mut |pane| {
                    if pane.ui_pane.get() {
                        return;
                    }
                    out.push(PaneFacts {
                        id: pane.id,
                        title: pane.display_title("shell"),
                        tab: tab_title.clone(),
                        tab_color,
                        session: pane.agent_session_id().or_else(|| pane.dormant_session_id()),
                        state: state_of(pane),
                        unseen_since: pane.is_awaiting_unseen().then(|| pane.awaiting_since()).flatten(),
                        hidden: !hidden_dirs.is_empty()
                            && pane.cached_cwd().is_some_and(|cwd| home::under_any(&cwd, &hidden_dirs, &user_home)),
                    });
                });
            }
        });
        out
    }

    /// The pane this window's keyboard is in.
    fn pane_here(&self) -> Option<PaneId> {
        self.ivars().tabs.borrow().get(self.ivars().active_tab.get()).map(|t| t.focused_pane)
    }

    /// What the renderer draws of the column this frame.
    pub(super) fn home_column(&self) -> crate::renderer::HomeColumn {
        let width = {
            let tabs = self.ivars().tabs.borrow();
            tabs.get(self.ivars().active_tab.get()).map_or(0.0, |t| self.home_inset(t))
        };
        if width <= 0.0 {
            return crate::renderer::HomeColumn::default();
        }
        // From the tab bar down, over the subject strip: the rows stay put
        // from one tab to the next.
        let y = self.tab_bar_height();
        let height = self.drawable_viewport().height - y - self.global_bar_height();
        crate::renderer::HomeColumn { y, width, height, rows: self.ivars().home_rows.borrow().clone(), hovered: self.ivars().home_hovered.get(), on_cross: self.ivars().home_on_cross.get(), here: self.pane_here() }
    }

    /// The pointer is over the column; the row under it, if any.
    fn home_row_under(&self, px: f32, py: f32) -> Option<Option<(usize, Row)>> {
        let column = self.home_column();
        if column.width <= 0.0 || px >= column.width || py < column.y || py >= column.y + column.height {
            return None;
        }
        let (_, cell_h) = self.cell_size()?;
        let row = home::row_at(&column.rows, (py - column.y) / cell_h, column.height / cell_h);
        Some(row.map(|i| (i, column.rows[i].clone())))
    }

    /// `px` is on the cross of `row`, a closed topic.
    fn on_cross(&self, row: &Row, px: f32) -> bool {
        matches!(row, Row::Entry { state: Some(PaneState::Closed), .. })
            && self.cell_size().is_some_and(|(cell_w, _)| px < home::TEXT_COL * cell_w)
    }

    /// Take a closed topic off the column. The home tab can be in another
    /// window only when this one shows no column.
    fn dismiss_topic(&self, label: &str, session_id: Option<&str>) {
        log::info!("Home tab: topic \"{}\" taken off", label);
        if let Some(home) = self.ivars().tabs.borrow_mut().iter_mut().find_map(|t| t.home.as_mut()) {
            home.dismiss(label, session_id);
        }
        self.ivars().home_read_at.set(None);
        self.request_frame();
    }

    /// The pointer moved: light the row a click would act on. True when it is
    /// on one.
    pub(super) fn hover_home_column(&self, px: f32, py: f32) -> bool {
        let under = self.home_row_under(px, py);
        let on_cross = matches!(&under, Some(Some((_, row))) if self.on_cross(row, px));
        if self.ivars().home_on_cross.replace(on_cross) != on_cross {
            self.request_frame();
        }
        let row = match under {
            Some(Some((i, Row::More(_) | Row::Entry { state: Some(_), .. }))) => Some(i),
            _ => None,
        };
        self.set_home_hover(row);
        row.is_some()
    }

    pub(super) fn set_home_hover(&self, row: Option<usize>) {
        if self.ivars().home_hovered.replace(row) != row {
            self.request_frame();
        }
    }

    /// A click in the column: go to the row's pane. True when the click was
    /// in the column, on a row or not.
    pub(super) fn click_home_column(&self, px: f32, py: f32) -> bool {
        let Some(row) = self.home_row_under(px, py) else { return false };
        match row.map(|(_, row)| row) {
            Some(row @ Row::Entry { .. }) if self.on_cross(&row, px) => {
                if let Row::Entry { label, reopen, .. } = row {
                    self.dismiss_topic(&label, reopen.as_deref());
                }
            }
            Some(Row::Entry { pane_id: Some(id), .. }) => {
                if pane_history_state(id) == crate::pane_history::PaneState::Gone {
                    self.set_transient_status("This pane has just been closed");
                } else {
                    log::info!("Home tab: going to pane {}", id);
                    attention::focus_pane_in_any_window(id);
                }
            }
            Some(Row::Entry { reopen: Some(session_id), .. }) => self.look_up_closed(session_id),
            Some(Row::Entry { state: Some(PaneState::Closed), .. }) => {
                self.set_transient_status("This pane was closed, and no conversation is known for it");
            }
            Some(Row::Entry { state: None, .. }) => {
                self.set_transient_status("No pane works on this yet: the agent of the home tab has not opened one");
            }
            Some(Row::More(_)) => self.open_pane_switcher(true, switcher::SwitcherView::Panes),
            _ => {}
        }
        true
    }

    fn look_up_closed(&self, session_id: String) {
        if self.ivars().home_reopen.borrow().is_some() {
            return; // a second click on the same wait
        }
        self.set_transient_status("Reopening the conversation…");
        let (tx, answer) = std::sync::mpsc::channel();
        let id = session_id.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::claude_history::locate(&id));
        });
        *self.ivars().home_reopen.borrow_mut() = Some(Lookup { session_id, answer });
    }

    /// Reopen the conversation once it is located, the way the search palette
    /// does: in the tab of its project, or a new one.
    fn finish_reopen(&self) {
        use std::sync::mpsc::TryRecvError;
        let answer = match self.ivars().home_reopen.borrow().as_ref().map(|l| l.answer.try_recv()) {
            None | Some(Err(TryRecvError::Empty)) => return,
            Some(Ok(found)) => found,
            Some(Err(TryRecvError::Disconnected)) => None,
        };
        let Some(lookup) = self.ivars().home_reopen.borrow_mut().take() else { return };
        match answer {
            Some((agent, cwd)) => {
                log::info!("Home tab: reopening {} in {}", lookup.session_id, cwd);
                self.open_archived_session(agent, &lookup.session_id, &cwd);
            }
            None => self.set_transient_status("This conversation has no transcript left to reopen"),
        }
    }

    /// The config asks for a home tab and no window has one: open it, first in
    /// the first window, without showing it.
    fn create_configured_home(&self) {
        let Some(config) = self.ivars().config.get() else { return };
        let command = config.home.command.trim();
        if command.is_empty() {
            return;
        }
        {
            let mut creation = CREATION.lock();
            if creation.1 || creation.0.is_some_and(|at| at.elapsed() < CREATE_EVERY) {
                return;
            }
            creation.0 = Some(Instant::now());
        }
        let mut exists = false;
        for_each_view(|view| exists |= view.holds_home_tab());
        if exists {
            return;
        }
        let user_home = std::env::var("HOME").unwrap_or_default();
        let cwd = match config.home.cwd.trim() {
            "" => user_home.clone(),
            dir => home::expand_home(dir, &user_home),
        };
        let mut tab = match Tab::new_with_cwd(config, Some(&cwd)) {
            Ok(tab) => tab,
            Err(e) => {
                log::error!("Home tab: could not open it: {}", e);
                return;
            }
        };
        tab.custom_title = Some(config.home.title.clone()).filter(|t| !t.trim().is_empty());
        tab.home = Some(home::HomeTab::default());
        tab.first_pane().pending_command.set(Some(command.to_string()));
        tab.first_pane().run_pending_command();
        log::info!("Home tab: opened as tab {} in {}", tab.id, cwd);
        let ivars = self.ivars();
        ivars.tabs.borrow_mut().insert(0, tab);
        ivars.active_tab.set(ivars.active_tab.get() + 1);
        self.request_frame();
    }

    /// Mark the tab at `idx` as the home tab, or unmark it when it is
    /// (right-click menu).
    pub(super) fn toggle_home_tab(&self, idx: usize) {
        let Some((id, is_home)) = self.ivars().tabs.borrow().get(idx).map(|t| (t.id, t.home.is_some())) else { return };
        let outcome = if is_home {
            unset_home();
            Ok(())
        } else {
            set_home(id)
        };
        if let Err(message) = outcome {
            self.set_transient_status(&message);
        }
    }

    /// `get-home` for this window: `None` when the home tab is not here.
    pub fn ipc_get_home(&self) -> Option<serde_json::Value> {
        let (tab_id, pane_id, width, on_screen) = {
            let tabs = self.ivars().tabs.borrow();
            let i = tabs.iter().position(|t| t.home.is_some())?;
            (tabs[i].id, tabs[i].focused_pane, self.home_inset(&tabs[i]), i == self.ivars().active_tab.get())
        };
        let rows: Vec<serde_json::Value> = self
            .read_home_rows()
            .iter()
            .filter_map(|row| match row {
                Row::Entry { section, label, state, tab, pane_id, current, .. } => Some(serde_json::json!({
                    "section": section.title(),
                    "label": label,
                    "state": state.map(|s| s.name()),
                    "tab": tab,
                    "pane_id": pane_id,
                    "current": current,
                })),
                Row::Header(..) => None,
                Row::More(n) => Some(serde_json::json!({ "section": home::Section::Waiting.title(), "more": n })),
            })
            .collect();
        Some(serde_json::json!({
            "tab_id": tab_id,
            "pane_id": pane_id,
            "visible": (on_screen || self.ivars().home_everywhere.get()) && width > 0.0,
            "column_width": width,
            "rows": rows,
        }))
    }
}

/// Make tab `tab_id` the home tab, whatever its window; the previous one goes
/// back to being an ordinary tab. It moves to the front on the next frame.
pub fn set_home(tab_id: TabId) -> Result<(), String> {
    let mut panes = None;
    for_each_view(|view| {
        if let Some(tab) = view.ivars().tabs.borrow().iter().find(|t| t.id == tab_id) {
            let mut n = 0;
            tab.for_each_pane(&mut |_| n += 1);
            panes = Some(n);
        }
    });
    match panes {
        None => return Err(format!("tab {tab_id} not found")),
        Some(1) => {}
        Some(n) => return Err(format!("the home tab holds a single pane, and tab {tab_id} has {n}")),
    }
    for_each_view(|view| {
        for tab in view.ivars().tabs.borrow_mut().iter_mut() {
            if tab.id != tab_id {
                tab.home = None;
            } else if tab.home.is_none() {
                tab.home = Some(home::HomeTab::default());
            }
        }
        view.home_changed();
    });
    log::info!("Home tab: tab {}", tab_id);
    Ok(())
}

/// Back to no home tab. The configured one is not created again before the
/// next launch: the user just took it away.
pub fn unset_home() {
    CREATION.lock().1 = true;
    for_each_view(|view| {
        for tab in view.ivars().tabs.borrow_mut().iter_mut() {
            tab.home = None;
        }
        view.home_changed();
    });
    log::info!("Home tab: unmarked");
}

/// Replace the topics of the home tab. Returns the labels that name a pane or
/// a conversation no open pane has, then those the user took off the column.
pub fn set_topics(mut topics: Vec<home::Topic>) -> Result<(Vec<String>, Vec<String>), String> {
    let mut facts = None;
    for_each_view(|view| {
        if facts.is_none() && view.holds_home_tab() {
            facts = Some(view.pane_facts());
        }
    });
    let facts = facts.ok_or("no home tab (set one with set-home-tab)")?;
    let mut unresolved = Vec::new();
    for topic in topics.iter_mut() {
        match home::topic_pane(topic, &facts) {
            // Kept by its conversation, which outlives the pane id.
            Some(pane) => {
                if let Some(session) = &pane.session {
                    topic.session_id = Some(session.clone());
                    topic.pane_id = None;
                }
            }
            None if topic.session_id.is_some() || topic.pane_id.is_some() => unresolved.push(topic.label.clone()),
            None => {}
        }
    }
    let mut dismissed = Vec::new();
    for_each_view(|view| {
        if let Some(home) = view.ivars().tabs.borrow_mut().iter_mut().find_map(|t| t.home.as_mut()) {
            dismissed = home.declare(topics.clone(), &facts);
        }
        view.ivars().home_read_at.set(None);
    });
    unresolved.retain(|label| !dismissed.contains(label));
    Ok((unresolved, dismissed))
}

impl KovaView {
    /// The home tab was marked or unmarked: the column comes or goes.
    fn home_changed(&self) {
        self.ivars().home_read_at.set(None);
        self.resize_all_panes();
        self.request_frame();
    }

    /// Why an IPC command that names these tabs or panes is refused, when it
    /// would close, split, fill or empty the home tab of this window.
    pub fn ipc_home_refusal(&self, cmd: &crate::ipc::IpcCommand, is_key_window: bool) -> Option<String> {
        use crate::ipc::IpcCommand;
        let tabs = self.ivars().tabs.borrow();
        let tab = tabs.iter().find(|t| t.home.is_some())?;
        match cmd {
            IpcCommand::ClosePaneById(id) if tab.contains(*id) => Some(format!(
                "pane {id} is the home tab's: unmark it first ({{\"cmd\":\"set-home-tab\",\"tab_id\":null}})"
            )),
            IpcCommand::CloseTab(id) if tab.id == *id => Some(format!(
                "tab {id} is the home tab: unmark it first ({{\"cmd\":\"set-home-tab\",\"tab_id\":null}})"
            )),
            IpcCommand::Split { tab_id: Some(id), .. } => {
                (tab.id == *id).then(|| format!("tab {id} is the home tab, which holds a single pane"))
            }
            IpcCommand::Split { .. } if is_key_window && tabs[self.ivars().active_tab.get()].home.is_some() => Some(
                "the tab on screen is the home tab, which holds a single pane: give the \"tab_id\" of another tab, or use new-tab"
                    .to_string(),
            ),
            IpcCommand::MergeTab { source_tab_id, target_tab_id }
                if tab.id == *source_tab_id || tab.id == *target_tab_id =>
            {
                Some(format!("tab {} is the home tab: it takes no other pane and joins no other tab", tab.id))
            }
            IpcCommand::MovePanes { pane_ids, target } => {
                if *target == MoveTarget::Tab(tab.id) {
                    Some(format!("tab {} is the home tab, which holds a single pane", tab.id))
                } else {
                    pane_ids
                        .iter()
                        .find(|id| tab.contains(**id))
                        .map(|id| format!("pane {id} is the home tab's: it stays there"))
                }
            }
            _ => None,
        }
    }
}
