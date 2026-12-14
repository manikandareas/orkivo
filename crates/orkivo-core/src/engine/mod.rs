//! Provider engine (ADR 0024, docs/provider-engine.md): long-lived Codex app-server and
//! Claude Code processes, spoken to over their own stdio protocols as T3 Code does.
pub mod claude;
pub mod codex;
#[cfg(test)]
pub(crate) mod replay;
pub mod rpc;
pub mod version;
pub mod wire;

use serde::{Deserialize, Serialize};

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
