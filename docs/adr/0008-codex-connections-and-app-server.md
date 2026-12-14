# ADR 0008: Multiple Codex connections and the Codex app-server adapter

Status: Superseded by [ADR 0024](0024-provider-engine.md) (2026-12-14); was Proposed (Phase 05 evaluation) · Date: 2026-12-06

Current profile and installed inventory direction is recorded in [ADR 0013](0013-open-source-provider-profiles.md).

## Context
- The Phase 05 gate asks for an evaluation of multiple connections per provider (Codex first), and for validation of a second structured adapter before Simple Mode covers more than Anthropic.
- Today `connection_profiles` exists, but each provider has one connection, and Codex runs only in the terminal (PTY).
- In Phase 03 (§6), the Codex app-server was not adopted because of F1: its processes outlive Stop.

## Findings

### From the official docs (learn.chatgpt.com, which developers.openai.com/codex redirects to)
- **Where Codex keeps its state:** under `CODEX_HOME` (default `~/.codex`): `config.toml`, `auth.json` or the OS credential store, and history.
- **Where the login is stored:** set by `cli_auth_credentials_store` (`file | keyring | auto | ephemeral`).
- **Separate accounts:** the docs **do not say** that a separate `CODEX_HOME` gives a separate account. With `file` storage it should, because each folder gets its own `auth.json`. With `keyring` it is unknown whether keyring entries are keyed by folder.
- **How the app-server runs:** it talks newline-delimited JSON-RPC over stdio by default, and the client starts it as a child process. The docs do not describe how long it keeps running, or which processes it starts.

### From the spike: Linux, codex-cli 0.174.0, empty scratch `CODEX_HOME`, no login, no turn
- **Setup.**
  - `codex app-server` was started under `setsid` with a dummy MCP server (`sleep`) in `config.toml`.
  - `initialize` and `thread/start` succeeded.
  - `config.toml` was honoured, and the reply reported `codexHome` as the scratch folder.
- **Side effects, even without a login:**
  - it git-cloned `github.com/openai/plugins`;
  - it tried to connect to the OpenAI Responses WebSocket;
  - it wrote session files under `CODEX_HOME`.
- **Process tree.**
  - The MCP server is put in **its own process group**, but it stays in the app-server's **session**.
  - Git helpers stay in the app-server's group.
- **Graceful stop** (SIGTERM to the group and closing stdin): every process, including the MCP server, exited. **PASS.**
- **Crash** (SIGKILL to the group): the MCP server **survived**, reparented to the init process, with its session id unchanged. **FAIL.** This is F1, reproduced.
- **What Orkivo could do about it:** after the app-server exits, kill every process whose session id equals the app-server's pid. On Linux and macOS this would catch the orphan, but it is **not implemented or tested**. Windows would need a Job Object.
- The user's own Codex daemon (`--managed-daemon`) was not touched. A dedicated stdio instance does not use it.

## Decision (proposed)
1. **Multiple Codex connections:** one connection = one Orkivo-owned `CODEX_HOME` folder, with the login stored as a file (`cli_auth_credentials_store = "file"`). The user signs in with Codex's own `codex login`, run with that `CODEX_HOME`. Orkivo never reads `auth.json`.
   - Not built in Phase 05: there is no pilot need yet, and keyring separation is unverified.
2. **Codex app-server adapter: not validated.**
   - Graceful cleanup works.
   - Crash cleanup does not work without a session-wide kill.
   - No real turn was run (that needs approval for quota use).
   - Simple Mode therefore stays Anthropic-only, and F1 stays open, now with a known fix path.
3. **Before an app-server adapter is built:**
   - implement and test the session-wide cleanup on Linux and macOS (and a Job Object on Windows);
   - run one approved real turn;
   - make the plugin clone and the network calls visible to the user, or turn them off.

## Alternatives
- **Keep Codex in the PTY only.** This is the current state and the safe default.
- **Use the user's shared daemon (`app-server proxy`).** Rejected: Orkivo would not own the daemon's lifetime, which is F1 again.

## Consequences
- The Phase 05 gate item "validate an additional structured adapter" is **NOT met**.
- No data-model change is made now. `connection_profiles` can later hold a per-connection `CODEX_HOME` path.
