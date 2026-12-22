//! "Which pane talks about X?", asked over the socket (`find-panes`). It reads
//! what the search palette reads (names, conversations, screens) but answers a
//! program: ranked rows with ids, the pane that says it most first, instead of
//! a list a person scans tab by tab.

use std::cmp::Reverse;
use std::collections::HashMap;

use crate::agent_session::Agent;
use crate::claude_history::{find_term, fit, Fit, Mention};
use crate::pane::{PaneId, TabId};

/// Rows of each list when the request names no `limit`, and the most it may ask.
pub const DEFAULT_LIMIT: usize = 8;
pub const MAX_LIMIT: usize = 50;
/// Chars of a snippet, and how many of them come before the match.
const SNIPPET: usize = 140;
const LEAD: usize = 50;

/// One open pane, as gathered on the main thread.
pub struct OpenPane {
    pub id: PaneId,
    pub tab_id: TabId,
    pub tab: String,
    pub title: String,
    pub subject: Option<String>,
    pub cwd: String,
    pub session: Option<(Agent, String)>,
    pub state: &'static str,
    /// Under one of the `hidden_dirs` of the home tab.
    pub hidden: bool,
}

/// How a pane answers the query.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
struct Score {
    /// Terms it carries: a pane with all of them beats any pane without.
    terms: usize,
    /// All of its terms are in its name, its directory or its subject.
    named: bool,
    /// Its weakest term is a word of its own, not a piece of a longer one.
    word: bool,
    /// How often it says its weakest term.
    mentions: usize,
}

struct Match {
    score: Score,
    missing: Vec<String>,
    snippet: Option<String>,
}

fn score(names: &str, said: &str, terms: &[String]) -> Match {
    let (mut found, mut named, mut word, mut mentions) = (0, true, true, usize::MAX);
    let mut missing = Vec::new();
    let mut snippet = None;
    for term in terms {
        let (in_names, in_said) = (fit(names, term), fit(said, term));
        let best = in_names.max(in_said);
        if best == Fit::Absent {
            missing.push(term.clone());
            continue;
        }
        found += 1;
        named &= in_names != Fit::Absent;
        word &= best == Fit::Word;
        mentions = mentions.min(said.matches(term.as_str()).count());
        if snippet.is_none() {
            snippet = snippet_of(said, term);
        }
    }
    let score = Score { terms: found, named: named && found > 0, word, mentions: if found == 0 { 0 } else { mentions } };
    Match { score, missing, snippet }
}

/// The last line of `said` that carries `term`, cut around it: the latest
/// thing said is what tells whether the subject is still alive.
fn snippet_of(said: &str, term: &str) -> Option<String> {
    let line = said.lines().rev().find(|l| l.contains(term))?;
    let (at, _) = find_term(line, term)?;
    let before = line[..at].chars().count();
    let start = before.saturating_sub(LEAD);
    let total = line.chars().count();
    let cut: String = line.chars().skip(start).take(SNIPPET).collect();
    let (head, tail) = (if start > 0 { "…" } else { "" }, if start + SNIPPET < total { "…" } else { "" });
    Some(format!("{head}{}{tail}", crate::raf::display_text(&cut)))
}

/// The answer to `find-panes`. `said` holds the indexed conversations of the
/// open panes, `screen` dumps a pane's terminal (asked only when nothing else
/// says it: it is the slow part), `closed` what the archive found.
pub fn answer(
    terms: &[String],
    panes: &[OpenPane],
    said: &HashMap<(Agent, String), String>,
    screen: impl Fn(PaneId) -> String,
    closed: (Vec<Mention>, usize),
    closed_hidden: impl Fn(&str) -> bool,
    limit: usize,
) -> serde_json::Value {
    let empty = String::new();
    let mut open: Vec<(&OpenPane, Match)> = panes
        .iter()
        .map(|p| {
            let names = format!("{}\n{}\n{}", p.title, p.subject.as_deref().unwrap_or(""), p.cwd).to_lowercase();
            let text = p.session.as_ref().and_then(|key| said.get(key)).unwrap_or(&empty);
            let mut m = score(&names, text, terms);
            if !m.missing.is_empty() {
                let shown = screen(p.id).to_lowercase();
                m = score(&names, &format!("{text}\n{shown}"), terms);
            }
            (p, m)
        })
        .filter(|(_, m)| m.score.terms > 0)
        .collect();
    // A pane that lacks a term is an answer only when none has them all.
    let complete = open.iter().any(|(_, m)| m.missing.is_empty()) || !closed.0.is_empty();
    if complete {
        open.retain(|(_, m)| m.missing.is_empty());
    }
    open.sort_by_key(|(p, m)| (Reverse(m.score), p.id));
    let total = open.len();

    let panes: Vec<_> = open
        .into_iter()
        .take(limit)
        .map(|(p, m)| {
            let mut row = serde_json::json!({
                "pane_id": p.id,
                "tab_id": p.tab_id,
                "tab": p.tab,
                "title": p.title,
                "cwd": p.cwd,
                "agent": p.session.as_ref().map(|(agent, _)| agent.label()),
                "session_id": p.session.as_ref().map(|(_, id)| id),
                "state": p.state,
                "hidden": p.hidden,
                "named": m.score.named,
                "mentions": m.score.mentions,
                "snippet": m.snippet,
            });
            if !m.missing.is_empty() {
                row["missing"] = serde_json::json!(m.missing);
            }
            row
        })
        .collect();
    let (closed, closed_total) = closed;
    let closed: Vec<_> = closed
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "session_id": c.hit.id,
                "agent": c.hit.agent.label(),
                "title": c.hit.title,
                "cwd": c.hit.cwd,
                "last_active": c.hit.last_active,
                "hidden": closed_hidden(&c.hit.cwd),
                "mentions": c.mentions,
                "snippet": terms.iter().find_map(|t| snippet_of(&c.said, t)),
            })
        })
        .collect();
    serde_json::json!({ "panes": panes, "panes_total": total, "closed": closed, "closed_total": closed_total })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_history::split_terms;

    fn pane(id: PaneId, title: &str, session: Option<&str>) -> OpenPane {
        OpenPane {
            id,
            tab_id: 1,
            tab: "work".into(),
            title: title.into(),
            subject: None,
            cwd: "/src/app".into(),
            session: session.map(|s| (Agent::Claude, s.to_string())),
            state: "idle",
            hidden: false,
        }
    }

    fn ask(query: &str, panes: &[OpenPane], said: &[(&str, &str)], screen: &str) -> serde_json::Value {
        let said = said.iter().map(|(id, t)| ((Agent::Claude, id.to_string()), t.to_string())).collect();
        answer(&split_terms(query), panes, &said, |_| screen.to_string(), (Vec::new(), 0), |_| false, 8)
    }

    fn ids(v: &serde_json::Value) -> Vec<u64> {
        v["panes"].as_array().unwrap().iter().map(|p| p["pane_id"].as_u64().unwrap()).collect()
    }

    #[test]
    fn the_named_pane_comes_first_then_the_one_that_says_it_most() {
        let panes = [pane(1, "misc", Some("a")), pane(2, "misc", Some("b")), pane(3, "Billing export", None), pane(4, "x", None)];
        let v = ask("Billing", &panes, &[("a", "billing once"), ("b", "billing\nthe billing page\nbilling")], "");
        assert_eq!(ids(&v), [3, 2, 1], "pane 4 never says it");
        assert_eq!(v["panes"][1]["mentions"], 3);
        assert_eq!(v["panes"][0]["named"], true);
    }

    #[test]
    fn a_word_beats_a_piece_of_a_longer_one() {
        let panes = [pane(1, "x", Some("a")), pane(2, "x", Some("b"))];
        let v = ask("pitr", &panes, &[("a", "chapitre chapitre"), ("b", "the pitr backup")], "");
        assert_eq!(ids(&v), [2, 1]);
    }

    #[test]
    fn partial_answers_show_only_when_no_pane_has_every_term() {
        let panes = [pane(1, "x", Some("a")), pane(2, "x", Some("b"))];
        let said = [("a", "invoice for march"), ("b", "invoice")];
        assert_eq!(ids(&ask("invoice march", &panes, &said, "")), [1]);
        let v = ask("invoice refund", &panes, &said, "");
        assert_eq!(ids(&v), [1, 2]);
        assert_eq!(v["panes"][0]["missing"], serde_json::json!(["refund"]));
        assert_eq!(ids(&ask("nothing", &panes, &said, "")), [] as [u64; 0]);
    }

    #[test]
    fn the_screen_answers_for_a_pane_with_no_conversation() {
        let v = ask("Migration", &[pane(1, "zsh", None)], &[], "running MIGRATION 12");
        assert_eq!(ids(&v), [1]);
        assert_eq!(v["panes"][0]["snippet"], "running migration 12");
    }

    #[test]
    fn the_snippet_is_the_latest_mention_cut_around_it() {
        let long = format!("old invoice\n{} invoice {}", "é".repeat(200), "z".repeat(200));
        let s = snippet_of(&long, "invoice").unwrap();
        assert!(s.starts_with('…') && s.ends_with('…') && s.contains("invoice"), "{s}");
        assert!(s.chars().count() <= SNIPPET + 2);
    }
}
