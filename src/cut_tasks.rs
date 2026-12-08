//! Background work a Kova restart cut off in a Claude Code conversation.
//!
//! A Claude session starts commands in the background (Bash `run_in_background`,
//! background agents and forked skills) and waits for their
//! `<task-notification>` to go on. Those processes die with the pane when Kova
//! quits; `claude --resume` does not know it, and the conversation would wait
//! forever for a notification that never comes. At a launch restore, the
//! transcript tells which tasks were started and never ended, and the resume
//! line carries a message that says so (`Surface::wake`).
//!
//! What the transcript records (Claude Code 2.1.x JSONL, checked on real
//! sessions):
//! - a Bash launch: a `user` record whose `toolUseResult.backgroundTaskId` is
//!   the task id; the matching assistant `tool_use` holds the command and its
//!   description;
//! - a background agent: `toolUseResult` with `isAsync: true` and `agentId`;
//!   a forked skill: `background: true` and `agentId`;
//! - an end: `<task-notification><task-id>ID</task-id>…` in a `user` record's
//!   text, or in an `attachment` of type `queued_command` (a notification that
//!   arrived during a turn), or a successful `TaskStop` ("Successfully stopped
//!   task: ID"). A `queue-operation` record is not an end: it was queued, the
//!   conversation may never have seen it.

use std::io::BufRead;
use std::path::{Path, PathBuf};

/// Starts the message Kova gives a resumed conversation. Tasks launched before
/// the last such message were already reported once, so a second restart does
/// not report them again.
pub const NOTICE_PREFIX: &str = "[Kova] Kova restarted";

/// Longest command kept in the message: the transcript holds the rest.
const MAX_COMMAND_CHARS: usize = 160;
const MAX_DESCRIPTION_CHARS: usize = 120;

/// A background task launched and never ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutTask {
    pub id: String,
    /// What the launch said it was doing (`description`, or the skill name).
    pub description: Option<String>,
    /// The Bash command, when it was one.
    pub command: Option<String>,
}

/// Substrings a line must hold to be worth parsing: the transcript can be tens
/// of MB, and a JSON parse of every line would stall the frame that wakes the
/// pane.
const INTERESTING: [&str; 6] = [
    "backgroundTaskId",
    "agentId",
    "task-notification",
    "run_in_background",
    "Successfully stopped task",
    NOTICE_PREFIX,
];

/// The tasks a transcript launched in the background and never saw end, in
/// launch order, after the last restart notice.
pub fn cut_tasks<R: BufRead>(reader: R) -> Vec<CutTask> {
    let mut commands: std::collections::HashMap<String, (Option<String>, Option<String>)> = Default::default();
    let mut launched: Vec<CutTask> = Vec::new();
    let mut ended: std::collections::HashSet<String> = Default::default();
    for line in reader.lines().map_while(Result::ok) {
        if !INTERESTING.iter().any(|k| line.contains(k)) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        match record.get("type").and_then(|t| t.as_str()) {
            Some("assistant") => collect_background_calls(&record, &mut commands),
            Some("attachment") => {
                let attachment = &record["attachment"];
                if attachment["type"] == "queued_command" {
                    if let Some(prompt) = attachment["prompt"].as_str() {
                        ended.extend(notified_ids(prompt));
                    }
                }
            }
            Some("user") => {
                let content = &record["message"]["content"];
                let texts: Vec<&str> = match content {
                    serde_json::Value::String(s) => vec![s.as_str()],
                    serde_json::Value::Array(blocks) => blocks
                        .iter()
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str())
                        .collect(),
                    _ => Vec::new(),
                };
                if texts.iter().any(|t| t.trim_start().starts_with(NOTICE_PREFIX)) {
                    // Everything before was reported by that notice.
                    launched.clear();
                    ended.clear();
                }
                for text in &texts {
                    ended.extend(notified_ids(text));
                }
                let result = &record["toolUseResult"];
                if let Some(id) = stopped_id(result) {
                    ended.insert(id);
                }
                if let Some(id) = launched_id(result) {
                    let tool_use_id = content
                        .as_array()
                        .and_then(|blocks| blocks.iter().find(|b| b["type"] == "tool_result"))
                        .and_then(|b| b["tool_use_id"].as_str());
                    let (description, command) = tool_use_id
                        .and_then(|t| commands.get(t).cloned())
                        .unwrap_or_else(|| {
                            let label = result["description"].as_str().or(result["commandName"].as_str());
                            (label.map(str::to_string), None)
                        });
                    launched.retain(|t| t.id != id);
                    launched.push(CutTask { id, description, command });
                }
            }
            _ => {}
        }
    }
    launched.retain(|t| !ended.contains(&t.id));
    launched
}

/// Remember the description and command of each Bash call started in the
/// background, by `tool_use` id.
fn collect_background_calls(
    record: &serde_json::Value,
    into: &mut std::collections::HashMap<String, (Option<String>, Option<String>)>,
) {
    let Some(blocks) = record["message"]["content"].as_array() else { return };
    for block in blocks {
        if block["type"] != "tool_use" || block["input"]["run_in_background"] != true {
            continue;
        }
        let Some(id) = block["id"].as_str() else { continue };
        let input = &block["input"];
        into.insert(
            id.to_string(),
            (input["description"].as_str().map(str::to_string), input["command"].as_str().map(str::to_string)),
        );
    }
}

/// The task a tool call started in the background, from its `toolUseResult`.
fn launched_id(result: &serde_json::Value) -> Option<String> {
    if let Some(id) = result["backgroundTaskId"].as_str() {
        return Some(id.to_string());
    }
    let background = result["isAsync"] == true || result["background"] == true;
    background.then(|| result["agentId"].as_str().map(str::to_string)).flatten()
}

/// The task a successful `TaskStop` ended.
fn stopped_id(result: &serde_json::Value) -> Option<String> {
    let message = result["message"].as_str()?;
    let rest = message.strip_prefix("Successfully stopped task: ")?;
    let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    (!id.is_empty()).then_some(id)
}

/// Task ids of the `<task-notification>` blocks in `text`.
fn notified_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<task-notification>") {
        rest = &rest[start + "<task-notification>".len()..];
        let head = rest.trim_start();
        if let Some(after) = head.strip_prefix("<task-id>") {
            if let Some(end) = after.find("</task-id>") {
                ids.push(after[..end].trim().to_string());
            }
        }
    }
    ids
}

/// The transcript of Claude conversation `session_id`:
/// `<config dir>/projects/<slug>/<id>.jsonl`, any slug.
pub fn transcript_path(home: &Path, session_id: &str, config_dir: Option<&str>) -> Option<PathBuf> {
    if !crate::claude_session::is_safe_session_id(session_id) {
        return None;
    }
    let base = config_dir.map(PathBuf::from).unwrap_or_else(|| home.join(".claude"));
    let file = format!("{}.jsonl", session_id);
    std::fs::read_dir(base.join("projects"))
        .ok()?
        .flatten()
        .map(|slug| slug.path().join(&file))
        .find(|p| p.is_file())
}

/// The message a resumed conversation gets, `None` when it gets none: only a
/// Claude conversation woken by a launch restore (never one the user or Kova
/// paused) with at least one cut task. One line: it is typed into a shell.
pub fn restart_notice(agent: crate::agent_session::Agent, was_paused: bool, tasks: &[CutTask]) -> Option<String> {
    if agent != crate::agent_session::Agent::Claude || was_paused || tasks.is_empty() {
        return None;
    }
    let list: Vec<String> = tasks.iter().map(describe).collect();
    Some(format!(
        "{}: these background tasks were cut off without a completion notification: {}. Relaunch what is still useful and pick up where you left off.",
        NOTICE_PREFIX,
        list.join("; ")
    ))
}

fn describe(task: &CutTask) -> String {
    let mut out = one_line(&task.id, 64);
    let description = task.description.as_deref().map(|d| one_line(d, MAX_DESCRIPTION_CHARS));
    let command = task.command.as_deref().map(|c| one_line(c, MAX_COMMAND_CHARS));
    match (description, command) {
        (Some(d), Some(c)) => out.push_str(&format!(" ({}: `{}`)", d, c)),
        (Some(d), None) => out.push_str(&format!(" ({})", d)),
        (None, Some(c)) => out.push_str(&format!(" (`{}`)", c)),
        (None, None) => {}
    }
    out
}

/// Text from the transcript, made safe to type into a terminal: every control
/// character (newline, ^U, ESC…) becomes a space, and it is cut at `max` chars.
fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        format!("{}…", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}

/// The cut tasks of Claude conversation `session_id`, read from its transcript.
/// Empty when there is no transcript.
pub fn cut_tasks_of(home: &Path, session_id: &str, config_dir: Option<&str>) -> Vec<CutTask> {
    let Some(path) = transcript_path(home, session_id, config_dir) else { return Vec::new() };
    let Ok(file) = std::fs::File::open(&path) else { return Vec::new() };
    cut_tasks(std::io::BufReader::with_capacity(1 << 20, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_session::Agent;

    /// The records Claude Code writes, trimmed to the fields the parser reads.
    fn bash_call(tool_use: &str, description: &str, command: &str) -> String {
        serde_json::json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": tool_use, "name": "Bash",
            "input": {"command": command, "description": description, "run_in_background": true}}]}})
        .to_string()
    }
    fn bash_launch(tool_use: &str, task: &str) -> String {
        serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": tool_use,
            "content": format!("Command running in background with ID: {}. Output is being written to: /tmp/x", task)}]},
            "toolUseResult": {"stdout": "", "backgroundTaskId": task}})
        .to_string()
    }
    fn notification(task: &str) -> String {
        serde_json::json!({"type": "user", "message": {"content": format!(
            "<task-notification>\n<task-id>{}</task-id>\n<status>completed</status>\n</task-notification>", task)},
            "origin": {"kind": "task-notification"}})
        .to_string()
    }
    fn queued(task: &str) -> String {
        serde_json::json!({"type": "queue-operation", "operation": "enqueue",
            "content": format!("<task-notification>\n<task-id>{}</task-id>\n</task-notification>", task)})
        .to_string()
    }
    fn parse(lines: &[String]) -> Vec<CutTask> {
        cut_tasks(std::io::Cursor::new(lines.join("\n")))
    }

    #[test]
    fn launched_then_finished_is_not_cut() {
        let lines = [bash_call("t1", "Watch CI", "gh pr checks 1 --watch"), bash_launch("t1", "b0qf0dzhu"), notification("b0qf0dzhu")];
        assert!(parse(&lines).is_empty());
    }

    #[test]
    fn launched_alone_is_cut_with_its_command() {
        let lines = [
            bash_call("t1", "Watch PR checks on the new commit", "gh pr checks 42 --watch"),
            bash_launch("t1", "bh4whxwph"),
            // Queued but never delivered: the conversation did not see it.
            queued("bh4whxwph"),
        ];
        assert_eq!(
            parse(&lines),
            vec![CutTask {
                id: "bh4whxwph".into(),
                description: Some("Watch PR checks on the new commit".into()),
                command: Some("gh pr checks 42 --watch".into()),
            }]
        );
    }

    #[test]
    fn background_agent_and_skill_are_tracked() {
        let agent = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "content": "Async agent launched"}]},
            "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": "a33f7868af3f63f48", "description": "Review module"}})
        .to_string();
        let skill = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t3",
            "content": "Running in the background as @review"}]},
            "toolUseResult": {"background": true, "agentId": "a40d18535e9135f2b", "commandName": "review"}})
        .to_string();
        let lines = [agent, skill, notification("a40d18535e9135f2b")];
        assert_eq!(
            parse(&lines),
            vec![CutTask { id: "a33f7868af3f63f48".into(), description: Some("Review module".into()), command: None }]
        );
    }

    #[test]
    fn a_notification_delivered_mid_turn_or_a_stop_ends_the_task() {
        let attachment = serde_json::json!({"type": "attachment", "attachment": {"type": "queued_command",
            "prompt": "<task-notification>\n<task-id>bvr1308c8</task-id>\n</task-notification>"}})
        .to_string();
        let stop = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t9", "content": "{}"}]},
            "toolUseResult": {"message": "Successfully stopped task: b1gtd1y58 (sleep 100)"}})
        .to_string();
        let lines = [bash_launch("t1", "bvr1308c8"), attachment, bash_launch("t2", "b1gtd1y58"), stop];
        assert!(parse(&lines).is_empty());
    }

    #[test]
    fn a_task_id_quoted_in_a_tool_result_is_not_an_end() {
        // A grep of a transcript prints notification text inside a tool result.
        let grep = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t5",
            "content": "<task-notification>\n<task-id>bh4whxwph</task-id>"}]}})
        .to_string();
        let lines = [bash_launch("t1", "bh4whxwph"), grep];
        assert_eq!(parse(&lines).len(), 1);
    }

    #[test]
    fn tasks_reported_by_an_earlier_restart_are_not_reported_again() {
        let notice = serde_json::json!({"type": "user", "message": {"content": format!("{}: these background tasks were cut off…", NOTICE_PREFIX)}}).to_string();
        let lines = [bash_launch("t1", "old1"), notice.clone(), bash_launch("t2", "new1")];
        assert_eq!(parse(&lines).iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["new1"]);
        assert!(parse(&[bash_launch("t1", "old1"), notice]).is_empty());
    }

    #[test]
    fn only_a_restored_claude_pane_with_cut_tasks_gets_a_notice() {
        let cut = vec![CutTask { id: "bh4whxwph".into(), description: Some("Watch CI".into()), command: Some("gh pr checks --watch".into()) }];
        let notice = restart_notice(Agent::Claude, false, &cut).expect("a notice");
        assert!(notice.starts_with(NOTICE_PREFIX));
        assert!(notice.contains("bh4whxwph (Watch CI: `gh pr checks --watch`)"));
        assert_eq!(restart_notice(Agent::Claude, true, &cut), None, "a paused pane gets nothing");
        assert_eq!(restart_notice(Agent::Claude, false, &[]), None, "nothing cut, nothing sent");
        assert_eq!(restart_notice(Agent::Codex, false, &cut), None, "only Claude writes these transcripts");
    }

    #[test]
    fn the_notice_is_one_line_whatever_the_transcript_holds() {
        let cut = vec![CutTask { id: "b1".into(), description: Some("a\nb\u{15}c".into()), command: Some("x".repeat(500)) }];
        let notice = restart_notice(Agent::Claude, false, &cut).unwrap();
        assert!(!notice.chars().any(|c| c.is_control()));
        assert!(notice.chars().count() < 600);
    }

    /// Not a unit test: runs the parser on real transcripts and prints what it
    /// finds and how long it took. `KOVA_TRANSCRIPTS=a.jsonl:b.jsonl cargo test
    /// --release --lib cut_tasks::tests::real -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_transcripts() {
        for path in std::env::var("KOVA_TRANSCRIPTS").unwrap_or_default().split(':').filter(|p| !p.is_empty()) {
            let start = std::time::Instant::now();
            let file = std::fs::File::open(path).expect("transcript");
            let cut = cut_tasks(std::io::BufReader::with_capacity(1 << 20, file));
            println!("{} ms  {}  {:?}", start.elapsed().as_millis(), path, cut);
            if let Some(notice) = restart_notice(Agent::Claude, false, &cut) {
                println!("  {}", notice);
            }
        }
    }
}
