# ADR 0024: Provider engine on the CLIs' own protocols (T3 Code style)

Status: Accepted by the human (2026-12-14); implemented on Linux and macOS, not yet validated on Windows (open items in [provider-engine.md](../provider-engine.md)) · Date: 2026-12-14 · Supersedes [ADR 0008](0008-codex-connections-and-app-server.md) · Amends [ADR 0020](0020-chats-through-provider-clis.md), [ADR 0021](0021-first-run-onboarding.md)

## Context
Chats run `codex exec` once per message and Claude Code in `-p` stream-json mode with an MCP helper for approvals (ADR 0020). That leaves out features the CLIs have: Codex approvals and permission modes, steering, background terminals and tasks, interrupt without killing the process, fork, revert, compact and in-band sign-in state. The maintainer wants these to work in Orkivo, stable, and the same way for both providers.

Three options were tried on 2026-12-14 (macOS arm64, codex-cli 0.177.4, Claude Code 2.1.332): copying the nuphos / ngertiin engine, ACP adapters, and T3 Code's direct protocols written in Rust. Results are in [provider-engine.md](../provider-engine.md), section 13.

## Decision
- Orkivo talks to `codex app-server` (JSON-RPC over stdio) and to `claude` with stream-json and the control protocol, as T3 Code does, in a new `orkivo-core::engine` module. No Node, ACP adapter or Agent SDK.
- Claude approvals use `--permission-prompt-tool=stdio` and `can_use_tool`, as T3 Code does; the MCP approval helper (`chat_permission.rs`) is removed.
- Four runtime modes from T3 Code (Ask first, Accept edits, Auto, Full access) plus Plan, always sent explicitly.
- Background terminals (Codex, experimental API) and background tasks (Claude) are supported, listed and stoppable. Both CLIs start tools in a session of their own, so on Unix Orkivo tracks the engine's descendants by parent pid and start time, kills them with the engine, and records them for a sweep after a crash; on Windows a Job Object with kill-on-close covers the tree.
- Codex sign-in moves from `codex login` on a PTY to `account/login/start`; Claude keeps `claude auth login`.
- Supported CLI versions: from codex-cli 0.174.0 and Claude Code 2.1.332, the versions Orkivo has been checked with; below that the chat asks for an update.
- User shell commands through Codex's `thread/shellCommand` (`!` in the composer) are left out (decided 2026-12-14).
- The chat composer is one box with one chip for account, model and reasoning; rarely used settings are `/` commands (`/plan`, `/mcp`, `/compact`, `/mcp-status`, `/memory`) listed with the account's Skills, and `@` mentions a file of the chat folder. The bar under the box keeps the folder, the Permissions chip (where Full access shows) and Tasks; Plan and MCP off show there only while they are on (built 2026-12-15).
- Delivered in phases P0–P5 with gates, as described in [provider-engine.md](../provider-engine.md).

## Alternatives
- **nuphos / ngertiin engine:** about 121,000 lines of vendored Rust (openab) plus Node scripts and patched adapters; nuphos and ngertiin read or write credential files; the local runtime registers with their backend.
- **ACP adapters:** worked in the spike, but need Node, and Claude's adapter runs the Agent SDK ("All rights reserved"), so it cannot be bundled with an MIT app.
- **Keep ADR 0020 as is:** no approvals for Codex, interrupt kills the process, no background work.

## Consequences
- The Claude path depends on `--permission-prompt-tool=stdio` and `control_request`, which the Agent SDK uses but the CLI does not document. Replay fixtures at the floor and newest versions, and a drift check before each release, catch changes.
- Codex background terminals need `experimentalApi: true`; when a build rejects them the panel falls back to the turn's commands.
- `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1` is removed in phase P3; idle Claude processes with live tasks are not reaped.
- `orkivo-core` gains `windows-sys` as a direct dependency for the Job Object.
- Ported T3 Code logic carries its MIT notice.
