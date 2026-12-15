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

/// Ends every CLI Orkivo keeps between replies: waiting Claude processes, the Codex sign-in and
/// every Codex app-server (Quit, Delete all data, Uninstall). Chat replies are stopped first.
pub fn close_all() {
    claude::close_idle(None);
    codex::cancel_sign_in();
    codex::close_all();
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
