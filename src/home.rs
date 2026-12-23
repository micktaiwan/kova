//! The home tab (`docs/home-tab-spec.md`): the one tab the user always comes
//! back to, and the column on its left that names the panes its agent talks
//! about. This file is the part with no window in it: the declared topics, the
//! rows the column shows, where each row sits, and the rules the tab strip
//! keeps (`enforce`). The renderer draws from the same layout the click reads.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::pane::{PaneId, Tab};

/// Width of the column, in cells.
const COLUMN_COLS: f32 = 36.0;
/// The column hides rather than leave the terminal fewer cells than this.
const MIN_TERMINAL_COLS: f32 = 80.0;
/// How many topics one declaration may hold.
pub const MAX_TOPICS: usize = 12;
/// How many conversations taken off the column are remembered.
const MAX_DISMISSED: usize = 50;
/// Where a row's text starts, in cells. What is left of it is the mark, which
/// on a closed topic is the button that takes it off.
pub const TEXT_COL: f32 = 3.5;
/// How many waiting panes are named before "+N more".
const MAX_WAITING: usize = 5;
/// Under a topic that names no pane: there is nowhere to go.
pub const NO_PANE: &str = "no pane yet";
/// In the margin of the topic the agent is on.
pub const CURRENT_MARK: &str = "\u{25B8}";
/// Drawn before the title of the home tab in the tab bar.
pub const TAB_MARK: &str = "\u{2302}";

/// What makes a tab the home tab, saved with it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeTab {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<Topic>,
    /// Closed conversations the user took off the column. The agent declares
    /// its whole list each time: without this they would come back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed: Vec<String>,
    /// The pane each topic was last seen in, by topic. Not saved: pane ids
    /// change at each relaunch, and a pane not restored yet is not a closed one.
    #[serde(skip)]
    pub seen: Vec<(Topic, PaneId)>,
}

impl HomeTab {
    /// The user took a closed topic off the column.
    pub fn dismiss(&mut self, label: &str, session_id: Option<&str>) {
        self.topics.retain(|t| t.label != label || t.session_id.as_deref() != session_id);
        if let Some(id) = session_id {
            self.dismissed.retain(|d| d != id);
            self.dismissed.push(id.to_string());
            let extra = self.dismissed.len().saturating_sub(MAX_DISMISSED);
            self.dismissed.drain(..extra);
        }
    }

    /// Take off the topics whose pane was closed since last time: closing it is
    /// how the user says the subject is over. A topic whose pane is still there
    /// with another conversation stays, and so does one declared when its
    /// conversation was closed already.
    pub fn settle(&mut self, panes: &[PaneFacts]) {
        let before = std::mem::take(&mut self.seen);
        for topic in self.topics.clone() {
            let same = |t: &Topic| (&t.session_id, t.pane_id) == (&topic.session_id, topic.pane_id);
            let last = before.iter().find(|(t, _)| same(t)).map(|&(_, id)| id);
            match (topic_pane(&topic, panes), last) {
                (Some(pane), _) => self.seen.push((topic, pane.id)),
                (None, Some(id)) if panes.iter().any(|p| p.id == id) => self.seen.push((topic, id)),
                (None, Some(_)) => {
                    log::info!("Home tab: the pane of \"{}\" was closed, topic taken off", topic.label);
                    self.dismiss(&topic.label, topic.session_id.as_deref());
                }
                (None, None) => {}
            }
        }
    }

    /// Replace the topics, but for those the user took off, whose labels are
    /// returned. A conversation open again is a topic like any other.
    pub fn declare(&mut self, topics: Vec<Topic>, panes: &[PaneFacts]) -> Vec<String> {
        self.dismissed.retain(|id| !panes.iter().any(|p| p.session.as_ref() == Some(id)));
        let (off, kept): (Vec<_>, Vec<_>) =
            topics.into_iter().partition(|t| t.session_id.as_ref().is_some_and(|id| self.dismissed.contains(id)));
        self.topics = kept;
        self.settle(panes);
        off.into_iter().map(|t| t.label).collect()
    }
}

/// One thing the agent of the home tab says it is talking about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topic {
    pub label: String,
    /// The conversation it is about; survives a relaunch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The pane it is about, when that pane holds no conversation. Not saved:
    /// pane ids change at each relaunch.
    #[serde(skip)]
    pub pane_id: Option<PaneId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub current: bool,
}

/// Read the `topics` field of `set-home-topics`. The texts come from any
/// process that reaches the socket: they are cleaned for display, and nothing
/// here is ever typed into a pane.
pub fn parse_topics(v: Option<&serde_json::Value>) -> Result<Vec<Topic>, String> {
    let list = v
        .ok_or("missing \"topics\" field ([] clears the list)")?
        .as_array()
        .ok_or("\"topics\" must be an array")?;
    if list.len() > MAX_TOPICS {
        return Err(format!("too many topics: {} (at most {MAX_TOPICS})", list.len()));
    }
    let mut topics = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let obj = item.as_object().ok_or(format!("topics[{i}] must be an object"))?;
        if let Some(key) = obj.keys().find(|k| !["label", "session_id", "pane_id", "current"].contains(&k.as_str())) {
            return Err(format!("topics[{i}]: unknown field \"{key}\" (accepts: label, session_id, pane_id, current)"));
        }
        let field = |name: &str| obj.get(name).filter(|v| !v.is_null());
        let label = field("label").and_then(|l| l.as_str()).map(crate::raf::display_text).unwrap_or_default();
        if label.is_empty() {
            return Err(format!("topics[{i}]: \"label\" must be a non-empty string"));
        }
        let session_id = match field("session_id") {
            None => None,
            Some(s) => Some(
                s.as_str()
                    .filter(|s| crate::claude_session::is_safe_session_id(s))
                    .ok_or(format!("topics[{i}]: \"session_id\" is not a session id"))?
                    .to_string(),
            ),
        };
        let pane_id = match field("pane_id") {
            None => None,
            Some(n) => Some(
                n.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or(format!("topics[{i}]: \"pane_id\" must be a pane id"))?,
            ),
        };
        if session_id.is_some() && pane_id.is_some() {
            return Err(format!("topics[{i}]: give \"session_id\" or \"pane_id\", not both"));
        }
        let current = match field("current") {
            None => false,
            Some(b) => b.as_bool().ok_or(format!("topics[{i}]: \"current\" must be true or false"))?,
        };
        topics.push(Topic { label, session_id, pane_id, current });
    }
    if topics.iter().filter(|t| t.current).count() > 1 {
        return Err("at most one topic can be \"current\"".to_string());
    }
    Ok(topics)
}

/// What a pane is doing, as its row says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneState {
    Working,
    Waiting,
    Idle,
    /// Its conversation is paused, or not resumed since a relaunch.
    Asleep,
    /// Asleep, and it was waiting for the user when it fell asleep.
    AsleepWaiting,
    /// No open pane holds the conversation.
    Closed,
}

impl PaneState {
    /// What the column writes beside the tab, when the mark alone does not
    /// say it.
    pub fn words(self) -> Option<&'static str> {
        match self {
            Self::Working | Self::Idle => None,
            Self::Waiting | Self::Asleep => Some(self.name()),
            Self::AsleepWaiting => Some("asleep, waits for you"),
            Self::Closed => Some("closed, click to reopen"),
        }
    }

    /// The mark in the row's gutter: full for a live conversation, hollow
    /// for one asleep, a cross for one that is gone.
    pub fn mark(self) -> &'static str {
        match self {
            Self::Working | Self::Waiting | Self::Idle => "\u{25CF}",
            Self::Asleep | Self::AsleepWaiting => "\u{25CB}",
            Self::Closed => "\u{00D7}",
        }
    }

    /// It is the user's turn, whether its agent runs or not.
    pub fn waits(self) -> bool {
        matches!(self, Self::Waiting | Self::AsleepWaiting)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Asleep => "asleep",
            Self::AsleepWaiting => "asleep-waiting",
            Self::Closed => "closed",
        }
    }
}

/// What the column needs to know of one open pane.
#[derive(Clone, Debug)]
pub struct PaneFacts {
    pub id: PaneId,
    pub title: String,
    pub tab: String,
    /// Its tab's color, an index into the tab palette.
    pub tab_color: Option<usize>,
    /// The conversation it runs, or keeps asleep.
    pub session: Option<String>,
    pub state: PaneState,
    /// Waiting for the user and not looked at since: when it started.
    pub unseen_since: Option<u64>,
    /// Under one of the configured `hidden_dirs`.
    pub hidden: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    JustLeft,
    Topics,
    Waiting,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Self::JustLeft => "Just left",
            Self::Topics => "Topics",
            Self::Waiting => "Waiting for you",
        }
    }
}

/// One row of the column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// A section and how many entries it has in all, listed or not.
    Header(Section, usize),
    Entry {
        section: Section,
        label: String,
        /// `None`: a topic that names no pane.
        state: Option<PaneState>,
        tab: String,
        tab_color: Option<usize>,
        pane_id: Option<PaneId>,
        /// The conversation of a closed topic: a click reopens it.
        reopen: Option<String>,
        current: bool,
    },
    /// Waiting panes left out of the list.
    More(usize),
}

impl Row {
    /// Height, in text lines.
    pub fn lines(&self) -> f32 {
        match self {
            Self::Header(..) => 1.75,
            // Two lines of text and half a line of padding on each side.
            Self::Entry { .. } => 3.0,
            Self::More(_) => 2.0,
        }
    }
}

/// The open pane a topic is about.
pub fn topic_pane<'a>(topic: &Topic, panes: &'a [PaneFacts]) -> Option<&'a PaneFacts> {
    match (&topic.session_id, topic.pane_id) {
        (Some(id), _) => panes.iter().find(|p| p.session.as_deref() == Some(id)),
        (None, Some(id)) => panes.iter().find(|p| p.id == id),
        (None, None) => None,
    }
}

/// The column's rows. `panes` holds every open pane but the home one; a pane
/// shows once, in the first section that has it.
pub fn rows(topics: &[Topic], panes: &[PaneFacts], just_left: Option<PaneId>) -> Vec<Row> {
    let mut out = Vec::new();
    let mut shown: Vec<PaneId> = Vec::new();
    let entry = |section, label: &str, pane: &PaneFacts, current| Row::Entry {
        section,
        label: label.to_string(),
        state: Some(pane.state),
        tab: pane.tab.clone(),
        tab_color: pane.tab_color,
        pane_id: Some(pane.id),
        reopen: None,
        current,
    };

    if let Some(pane) = just_left.and_then(|id| panes.iter().find(|p| p.id == id)) {
        out.push(Row::Header(Section::JustLeft, 1));
        out.push(entry(Section::JustLeft, &pane.title, pane, false));
        shown.push(pane.id);
    }

    let mut topic_rows = Vec::new();
    for topic in topics {
        match topic_pane(topic, panes) {
            // Shown here even when it is also the pane just left: its label
            // and its place in the discussion are not what that section says.
            Some(pane) => {
                topic_rows.push(entry(Section::Topics, &topic.label, pane, topic.current));
                shown.push(pane.id);
            }
            None => topic_rows.push(Row::Entry {
                section: Section::Topics,
                label: topic.label.clone(),
                state: (topic.session_id.is_some() || topic.pane_id.is_some()).then_some(PaneState::Closed),
                tab: String::new(),
                tab_color: None,
                pane_id: None,
                reopen: topic.session_id.clone(),
                current: topic.current,
            }),
        }
    }
    // The ones that wait for the user on top, each group in the declared order.
    topic_rows.sort_by_key(|row| !matches!(row, Row::Entry { state: Some(state), .. } if state.waits()));
    if !topic_rows.is_empty() {
        out.push(Row::Header(Section::Topics, topic_rows.len()));
        out.append(&mut topic_rows);
    }

    let mut waiting: Vec<(u64, &PaneFacts)> = panes
        .iter()
        .filter(|p| !p.hidden && !shown.contains(&p.id))
        .filter_map(|p| p.unseen_since.map(|since| (since, p)))
        .collect();
    waiting.sort_by_key(|&(since, p)| (std::cmp::Reverse(since), p.id));
    if !waiting.is_empty() {
        out.push(Row::Header(Section::Waiting, waiting.len()));
        for (_, pane) in waiting.iter().take(MAX_WAITING) {
            out.push(entry(Section::Waiting, &pane.title, pane, false));
        }
        if waiting.len() > MAX_WAITING {
            out.push(Row::More(waiting.len() - MAX_WAITING));
        }
    }
    out
}

/// Where each row starts, in text lines from the top of the column: half a
/// line of margin above, and one before each section but the first.
pub fn row_tops(rows: &[Row]) -> Vec<f32> {
    let mut y = 0.5;
    let mut tops = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        if i > 0 && matches!(row, Row::Header(..)) {
            y += 1.0;
        }
        tops.push(y);
        y += row.lines();
    }
    tops
}

/// The row at `line` text lines from the top of a column `height` lines high.
/// A row that does not fit whole is not drawn, so it is not there to click.
pub fn row_at(rows: &[Row], line: f32, height: f32) -> Option<usize> {
    row_tops(rows)
        .iter()
        .zip(rows)
        .position(|(&top, row)| line >= top && line < top + row.lines() && top + row.lines() <= height)
}

/// `text` cut to `cells` columns, with an ellipsis when it does not fit.
pub fn fit(text: &str, cells: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if text.width() <= cells {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 1;
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used > cells {
            break;
        }
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

/// Width of the column in pixels in a window `screen_w` wide, 0 when the
/// terminal would be left too narrow.
pub fn column_width(screen_w: f32, cell_w: f32) -> f32 {
    let width = (COLUMN_COLS * cell_w).round();
    if screen_w - width < MIN_TERMINAL_COLS * cell_w {
        0.0
    } else {
        width
    }
}

/// Whether `cwd` is one of `dirs` or under it. `~` in a dir is `home`.
pub fn under_any(cwd: &str, dirs: &[String], home: &str) -> bool {
    dirs.iter().filter(|d| !d.trim().is_empty()).any(|dir| {
        let dir = expand_home(dir.trim(), home);
        Path::new(cwd).starts_with(Path::new(&dir))
    })
}

/// `~` and `~/…` resolved against `home`.
pub fn expand_home(path: &str, home: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => home.to_string(),
        Some(rest) if rest.starts_with('/') => format!("{home}{rest}"),
        _ => path.to_string(),
    }
}

/// Keep the home tab first in its window, alone in its tab and unscrolled.
/// Every gesture that would break this is refused where it starts; this is the
/// net under them, run each frame. Whatever tab was on screen stays on screen.
/// Returns whether anything changed.
pub fn enforce(tabs: &mut Vec<Tab>, active: &mut usize, geometry_scale: f32) -> bool {
    let Some(at) = tabs.iter().position(|t| t.home.is_some()) else { return false };
    let on_screen = tabs.get(*active).map(|t| t.id);
    let mut changed = false;
    if at != 0 {
        let tab = tabs.remove(at);
        tabs.insert(0, tab);
        changed = true;
    }
    // Only a restored or merged session could hold two: the first stays home.
    for tab in tabs.iter_mut().skip(1).filter(|t| t.home.is_some()) {
        tab.home = None;
        changed = true;
    }
    let home = &mut tabs[0];
    if home.virtual_width_override != 0.0 || home.scroll_offset_x != 0.0 {
        home.virtual_width_override = 0.0;
        home.scroll_offset_x = 0.0;
        changed = true;
    }
    if !home.is_single_pane() {
        let keep = home.first_pane().id;
        let mut extra = Vec::new();
        home.for_each_pane(&mut |p| {
            if p.id != keep {
                extra.push(p.id);
            }
        });
        for (i, id) in extra.into_iter().enumerate() {
            tabs[0].minimized_stack.retain(|&m| m != id);
            if let Some(mut pane) = tabs[0].extract_pane(id) {
                pane.minimized = false;
                tabs.insert(1 + i, Tab::from_pane(pane, geometry_scale));
            }
        }
        tabs[0].restore_pane(keep);
        tabs[0].focused_pane = keep;
        changed = true;
    }
    if let Some(i) = on_screen.and_then(|id| tabs.iter().position(|t| t.id == id)) {
        *active = i;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::Pane;
    use serde_json::json;

    fn pane(id: PaneId, session: Option<&str>, state: PaneState, unseen: Option<u64>) -> PaneFacts {
        PaneFacts {
            id,
            title: format!("pane {id}"),
            tab: "work".into(),
            tab_color: Some(2),
            session: session.map(String::from),
            state,
            unseen_since: unseen,
            hidden: false,
        }
    }

    fn ids(rows: &[Row]) -> Vec<Option<PaneId>> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Entry { pane_id, .. } => Some(*pane_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn topics_are_read_cleaned_and_bounded() {
        let v = json!([
            {"label": "Search\nbug", "session_id": "abc-1", "current": true},
            {"label": "Billing", "pane_id": 41},
            {"label": "No pane yet"},
        ]);
        let t = parse_topics(Some(&v)).unwrap();
        assert_eq!(t[0].label, "Search bug", "a newline becomes a space");
        assert!(t[0].current);
        assert_eq!((t[1].pane_id, t[1].session_id.clone()), (Some(41), None));
        assert_eq!((t[2].pane_id, t[2].session_id.clone()), (None, None));
        assert_eq!(parse_topics(Some(&json!([]))).unwrap(), vec![]);
    }

    #[test]
    fn a_wrong_topic_is_refused_with_its_place() {
        let err = |v: serde_json::Value| parse_topics(Some(&v)).unwrap_err();
        assert!(parse_topics(None).unwrap_err().contains("missing"));
        assert!(err(json!("x")).contains("array"));
        assert!(err(json!([{"label": " "}])).contains("topics[0]"));
        assert!(err(json!([{"label": "a"}, {"label": "b", "sesion_id": "x"}])).contains("unknown field \"sesion_id\""));
        assert!(err(json!([{"label": "a", "session_id": "../x"}])).contains("session id"));
        assert!(err(json!([{"label": "a", "pane_id": -1}])).contains("pane id"));
        assert!(err(json!([{"label": "a", "pane_id": 1, "session_id": "s"}])).contains("not both"));
        assert!(err(json!([{"label": "a", "current": true}, {"label": "b", "current": true}])).contains("at most one"));
        let many: Vec<_> = (0..=MAX_TOPICS).map(|i| json!({"label": format!("t{i}")})).collect();
        assert!(err(json!(many)).contains("too many"));
    }

    #[test]
    fn the_column_lists_the_pane_just_left_then_topics_then_what_waits() {
        let panes = [
            pane(1, Some("s1"), PaneState::Idle, None),
            pane(2, Some("s2"), PaneState::Waiting, Some(100)),
            pane(3, None, PaneState::Waiting, Some(300)),
            pane(4, None, PaneState::Waiting, Some(200)),
        ];
        let topics = parse_topics(Some(&json!([{"label": "Two", "session_id": "s2", "current": true}]))).unwrap();
        let rows = rows(&topics, &panes, Some(1));
        assert_eq!(rows[0], Row::Header(Section::JustLeft, 1));
        assert_eq!(ids(&rows), [Some(1), Some(2), Some(3), Some(4)], "newest wait first, pane 2 only as a topic");
        assert!(matches!(&rows[3], Row::Entry { label, current: true, state: Some(PaneState::Waiting), .. } if label == "Two"));
    }

    #[test]
    fn topics_that_wait_for_the_user_come_first_and_the_rest_keep_their_order() {
        let panes = [
            pane(1, Some("s1"), PaneState::Working, None),
            pane(2, Some("s2"), PaneState::Waiting, None),
            pane(3, Some("s3"), PaneState::Idle, None),
            pane(4, Some("s4"), PaneState::AsleepWaiting, None),
        ];
        let topics = parse_topics(Some(&json!([
            {"label": "a", "session_id": "s1", "current": true},
            {"label": "b", "session_id": "s2"},
            {"label": "no pane"},
            {"label": "c", "session_id": "s3"},
            {"label": "d", "session_id": "s4"},
        ])))
        .unwrap();
        assert_eq!(ids(&rows(&topics, &panes, None)), [Some(2), Some(4), Some(1), None, Some(3)]);
    }

    #[test]
    fn a_topic_the_user_took_off_stays_off_until_its_conversation_opens_again() {
        let list = || parse_topics(Some(&json!([{"label": "a", "session_id": "s1"}, {"label": "b", "session_id": "s2"}]))).unwrap();
        let mut home = HomeTab::default();
        assert!(home.declare(list(), &[]).is_empty());
        home.dismiss("a", Some("s1"));
        assert_eq!(home.topics.len(), 1);
        assert_eq!(home.declare(list(), &[]), ["a"], "declared again, still off");
        assert_eq!(home.topics[0].label, "b");
        let open = [pane(1, Some("s1"), PaneState::Idle, None)];
        assert!(home.declare(list(), &open).is_empty());
        assert_eq!((home.topics.len(), home.dismissed.len()), (2, 0));
    }

    #[test]
    fn closing_a_pane_takes_its_topic_off_and_nothing_else_does() {
        let mut home = HomeTab::default();
        let list = || parse_topics(Some(&json!([{"label": "a", "session_id": "s1"}, {"label": "old", "session_id": "s2"}, {"label": "idea"}]))).unwrap();
        let left = |h: &HomeTab| h.topics.iter().map(|t| t.label.clone()).collect::<Vec<_>>();
        home.declare(list(), &[pane(1, Some("s1"), PaneState::Idle, None)]);
        home.settle(&[pane(1, None, PaneState::Idle, None)]);
        assert_eq!(left(&home), ["a", "old", "idea"], "the agent quit, its pane is still there");
        home.settle(&[pane(5, Some("s1"), PaneState::Idle, None)]);
        assert_eq!(left(&home), ["a", "old", "idea"], "resumed in another pane");
        home.settle(&[]);
        assert_eq!(left(&home), ["old", "idea"]);
        assert_eq!(home.declare(list(), &[]), ["a"], "the agent does not know yet");

        let mut restored: HomeTab = serde_json::from_str(&serde_json::to_string(&HomeTab { topics: list(), ..Default::default() }).unwrap()).unwrap();
        restored.settle(&[]);
        assert_eq!(left(&restored), ["a", "old", "idea"], "panes not restored yet are not closed ones");
    }

    #[test]
    fn an_empty_section_has_no_header_and_an_empty_column_no_row() {
        assert!(rows(&[], &[pane(1, None, PaneState::Idle, None)], None).is_empty());
        let r = rows(&[], &[pane(1, None, PaneState::Waiting, Some(1))], Some(9));
        assert_eq!(r[0], Row::Header(Section::Waiting, 1), "the pane just left was closed");
    }

    #[test]
    fn a_topic_says_when_its_conversation_is_closed_and_nothing_when_it_names_none() {
        let topics = parse_topics(Some(&json!([{"label": "Gone", "session_id": "s9"}, {"label": "Idea"}]))).unwrap();
        let states: Vec<_> = rows(&topics, &[], None)
            .into_iter()
            .filter_map(|r| match r {
                Row::Entry { state, .. } => Some(state),
                _ => None,
            })
            .collect();
        assert_eq!(states, [Some(PaneState::Closed), None]);
        assert!(matches!(&rows(&topics, &[], None)[1], Row::Entry { reopen: Some(id), .. } if id == "s9"), "a click can reopen it");
    }

    #[test]
    fn waiting_panes_are_capped_and_hidden_dirs_left_out() {
        let mut panes: Vec<_> = (1..=8).map(|i| pane(i, None, PaneState::Waiting, Some(i as u64))).collect();
        panes[7].hidden = true;
        let r = rows(&[], &panes, None);
        assert_eq!(ids(&r), [Some(7), Some(6), Some(5), Some(4), Some(3)]);
        assert_eq!(r.last(), Some(&Row::More(2)), "the hidden one is not even counted");
    }

    #[test]
    fn every_row_is_hit_where_it_is_drawn() {
        let panes = [pane(1, None, PaneState::Idle, None), pane(2, None, PaneState::Waiting, Some(1))];
        let r = rows(&[], &panes, Some(1));
        let tops = row_tops(&r);
        for (i, top) in tops.iter().enumerate() {
            assert_eq!(row_at(&r, top + 0.1, 100.0), Some(i));
            assert_eq!(row_at(&r, top + r[i].lines() - 0.1, 100.0), Some(i));
        }
        assert_eq!(row_at(&r, 0.1, 100.0), None, "the margin");
        assert_eq!(row_at(&r, 90.0, 100.0), None, "below the last row");
        assert_eq!(row_at(&r, tops[3] + 0.1, tops[3] + 1.0), None, "a row cut by the bottom is not drawn");
    }

    #[test]
    fn a_long_name_is_cut_with_an_ellipsis_that_fits() {
        assert_eq!(fit("short", 5), "short");
        assert_eq!(fit("longer", 5), "long\u{2026}");
        assert_eq!(fit("été à la mer", 6), "été à\u{2026}");
    }

    #[test]
    fn the_column_gives_way_to_a_narrow_terminal() {
        assert_eq!(column_width(2000.0, 10.0), 360.0);
        assert_eq!(column_width(1160.0, 10.0), 360.0, "exactly 80 cells left");
        assert_eq!(column_width(1150.0, 10.0), 0.0);
    }

    #[test]
    fn a_hidden_dir_covers_what_is_under_it_and_not_its_namesakes() {
        let dirs = ["~/private".to_string(), "".to_string()];
        assert!(under_any("/Users/me/private", &dirs, "/Users/me"));
        assert!(under_any("/Users/me/private/notes", &dirs, "/Users/me"));
        assert!(!under_any("/Users/me/private-not", &dirs, "/Users/me"));
        assert!(!under_any("/Users/me", &dirs, "/Users/me"));
    }

    #[test]
    fn a_saved_home_tab_keeps_its_topics_by_session_only() {
        let home = HomeTab {
            dismissed: Vec::new(),
            seen: Vec::new(),
            topics: vec![Topic { label: "a".into(), session_id: Some("s".into()), pane_id: Some(3), current: true }],
        };
        let back: HomeTab = serde_json::from_str(&serde_json::to_string(&home).unwrap()).unwrap();
        assert_eq!(back.topics[0].session_id.as_deref(), Some("s"));
        assert_eq!(back.topics[0].pane_id, None, "a pane id means nothing after a relaunch");
        assert!(back.topics[0].current);
    }

    #[test]
    fn enforce_puts_the_home_tab_first_alone_and_leaves_the_screen_as_it_was() {
        let mut fds = Vec::new();
        let mut mk = || {
            let (p, fd) = Pane::capture(10, 2);
            fds.push(fd);
            p
        };
        let (a, b, c, d) = (mk(), mk(), mk(), mk());
        let (b_id, c_id) = (b.id, c.id);
        let mut tabs = vec![
            Tab::with_columns(vec![vec![a]]),
            Tab::with_columns(vec![vec![b], vec![c]]),
            Tab::with_columns(vec![vec![d]]),
        ];
        let mut active = 2;
        assert!(!enforce(&mut tabs, &mut active, 2.0), "no home tab: nothing to keep");

        tabs[1].home = Some(HomeTab::default());
        tabs[1].virtual_width_override = 500.0;
        let on_screen = tabs[2].id;
        assert!(enforce(&mut tabs, &mut active, 2.0));
        assert!(tabs[0].home.is_some() && tabs[0].is_single_pane());
        assert_eq!(tabs[0].first_pane().id, b_id);
        assert_eq!(tabs[0].virtual_width_override, 0.0);
        assert_eq!(tabs[1].first_pane().id, c_id, "the extra pane got its own tab");
        assert_eq!(tabs.len(), 4);
        assert_eq!(tabs[active].id, on_screen);
        assert!(!enforce(&mut tabs, &mut active, 2.0), "settled");
    }
}
