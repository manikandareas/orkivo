//! Provider engine (ADR 0024, docs/provider-engine.md): long-lived Codex app-server and
//! Claude Code processes, spoken to over their own stdio protocols as T3 Code does.
//!
//! The runtime modes are ported from T3 Code (MIT, © 2026 T3 Tools Inc.; see
//! THIRD_PARTY_LICENSES.md): `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts` and
//! `ClaudeAdapterV2.ts`.
pub mod claude;
pub mod codex;
#[cfg(test)]
pub(crate) mod replay;
pub mod rpc;
pub mod version;
pub mod wire;

use serde::{Deserialize, Serialize};

/// Ends every CLI Orkivo started: waiting Claude processes, the Codex sign-in, every Codex
/// app-server, and the processes replies still hold (Quit, Delete all data, Uninstall).
pub fn close_all() {
    claude::close_idle(None);
    codex::cancel_sign_in();
    codex::close_all();
    // A running reply holds its process until its task ends, which never happens when the app
    // exits: nothing would end it on Unix (on Windows its Job does). The registry records every
    // engine started and its tools, so the sweep a crash gets also ends these.
    #[cfg(unix)]
    if let Some(path) = wire::registry::configured() {
        wire::registry::sweep(&path);
    }
}

/// A background terminal (Codex) or task (Claude) still running, as the task panel lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskInfo {
    /// Codex `processId` or Claude `task_id`; passed back to stop it.
    pub id: String,
    /// The command or the task's description.
    pub label: String,
}

/// An MCP server of a running CLI and its connection state as the CLI reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServer {
    pub name: String,
    pub status: String,
}

/// The most text one reply keeps, in bytes.
pub(crate) const MAX_REPLY: usize = 2 * 1024 * 1024;

/// `text` cut to at most `max` bytes, at a character boundary.
pub(crate) fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Adds streamed text to a reply up to `MAX_REPLY`; returns what was added, to show.
pub(crate) fn append_reply<'a>(reply: &mut String, text: &'a str) -> &'a str {
    let added = cut(text, MAX_REPLY.saturating_sub(reply.len()));
    reply.push_str(added);
    added
}

/// How much of what an approval is about (a command, files, a plan, permissions) a chat shows.
const DETAIL_CHARS: usize = 20_000;
/// Why and where, under it.
const NOTES_CHARS: usize = 2_000;

/// What an approval shows: `subject` cut to fit, with a note saying how much is left out (the
/// user approves all of it, so a cut is never silent), then `notes` (why, where), which always
/// show.
pub(crate) fn approval_detail(subject: &str, notes: &str) -> String {
    let notes: String = notes.chars().take(NOTES_CHARS).collect();
    let len = subject.chars().count();
    if len <= DETAIL_CHARS {
        return format!("{subject}{notes}");
    }
    let kept: String = subject.chars().take(DETAIL_CHARS).collect();
    format!(
        "{kept}\n… {} more characters not shown{notes}",
        len - DETAIL_CHARS
    )
}

/// Questions the AI asks (Claude's `AskUserQuestion`, Codex's user input) as a chat shows them,
/// or `None` when they are more than a chat should show. Answers go back keyed by the question
/// text, so a question is never cut: too large, and it is declined whole.
pub(crate) fn chat_questions(questions: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::{Value, json};
    let fits =
        |v: &Value, max: usize| v.is_null() || v.as_str().is_some_and(|s| s.chars().count() <= max);
    let list = questions
        .as_array()
        .filter(|l| !l.is_empty() && l.len() <= 20)?;
    let shown = list.iter().map(|q| {
        let options = match &q["options"] {
            Value::Null => vec![],
            o => o.as_array().filter(|o| o.len() <= 20)?.clone(),
        };
        let ok = q["question"].as_str().is_some_and(|s| s.chars().count() <= 2_000)
            && fits(&q["header"], 200)
            && options.iter().all(|o| {
                o["label"].as_str().is_some_and(|s| s.chars().count() <= 500)
                    && fits(&o["description"], 2_000)
            });
        ok.then(|| json!({
            "question": q["question"],
            "header": q["header"],
            "multiSelect": q["multiSelect"].as_bool().unwrap_or(false),
            "options": options.iter().map(|o| json!({"label": o["label"], "description": o["description"]})).collect::<Vec<_>>(),
        }))
    });
    shown.collect::<Option<Vec<_>>>().map(Value::from)
}

/// A task id from the UI: what both CLIs hand out (Claude `bq0dt1dyp`, Codex `69790`).
pub fn check_task_id(id: &str) -> crate::Result<&str> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c));
    ok.then_some(id)
        .ok_or_else(|| crate::Error::InvalidInput("invalid task id".into()))
}

/// How much the agent may do without asking (docs/provider-engine.md §5), from T3 Code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    /// Ask before commands and edits.
    #[default]
    ApprovalRequired,
    /// Edit the chat folder without asking; ask for anything else.
    AutoAcceptEdits,
    /// The provider's own reviewer decides what needs the user.
    Auto,
    /// No sandbox and no questions; needs the user's confirmation per chat.
    FullAccess,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_reply_keeps_at_most_max_reply_bytes_and_never_splits_a_character() {
        assert_eq!(cut("héllo", 2), "h"); // `é` is two bytes
        assert_eq!(cut("abc", 10), "abc");
        let mut reply = "x".repeat(MAX_REPLY - 1);
        assert_eq!(append_reply(&mut reply, "é!"), "");
        assert_eq!(append_reply(&mut reply, "ab"), "a");
        assert_eq!(reply.len(), MAX_REPLY);
        assert_eq!(append_reply(&mut reply, "more"), "");
    }

    #[test]
    fn a_long_approval_says_what_it_leaves_out_and_keeps_why_and_where() {
        let short = approval_detail("rm -rf build", "\n\nWhy: clean\nIn: /data");
        assert_eq!(short, "rm -rf build\n\nWhy: clean\nIn: /data");
        let long = approval_detail(&"x".repeat(DETAIL_CHARS + 5), "\nIn: /data");
        assert!(
            long.ends_with("\n… 5 more characters not shown\nIn: /data"),
            "{}",
            &long[long.len() - 60..]
        );
    }

    #[test]
    fn questions_are_shown_whole_or_declined_whole() {
        let q = json!([{"question": "Which color?", "header": "Color", "options": [{"label": "Red"}, {"label": "Blue", "description": "calm"}], "extra": 1}]);
        assert_eq!(
            chat_questions(&q).unwrap(),
            json!([{"question": "Which color?", "header": "Color", "multiSelect": false,
                    "options": [{"label": "Red", "description": null}, {"label": "Blue", "description": "calm"}]}])
        );
        let long = json!([{"question": "x".repeat(2_001)}]);
        assert_eq!(chat_questions(&long), None);
        let many: Vec<_> = (0..21)
            .map(|i| json!({"question": format!("q{i}")}))
            .collect();
        assert_eq!(chat_questions(&json!(many)), None);
        assert_eq!(chat_questions(&json!([{"question": 3}])), None);
        assert_eq!(chat_questions(&json!([])), None);
    }
}
