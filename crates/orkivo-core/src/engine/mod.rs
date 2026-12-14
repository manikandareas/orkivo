//! Provider engine (ADR 0024, docs/provider-engine.md): long-lived Codex app-server and
//! Claude Code processes, spoken to over their own stdio protocols as T3 Code does.
//! Phase P0: transport, JSON-RPC, version floor and replay tests; drivers come in P1 and P2.
#[cfg(test)]
pub(crate) mod replay;
pub mod rpc;
pub mod version;
pub mod wire;
