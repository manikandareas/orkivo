---
title: Provider engine
---

[Home](index.md) · [Install](install.md) · [User guide](guide.md) · [Development](development.md)

# Provider engine (Codex app-server and Claude Code control protocol)

Status: **Accepted** plan (human, 2026-12-14), see [ADR 0024](adr/0024-provider-engine.md). P0 to P5 are built (§10); each phase is checked natively on macOS only so far. Decisions on the open questions are in §14.

This document describes how Orkivo talks to Codex and Claude Code the way [T3 Code](https://github.com/pingdotgg/t3code) (MIT) does, rewritten in Rust inside `orkivo-core`, so that the CLIs' own features keep working in Orkivo: permission modes, approvals, interrupt, steering, background terminals and tasks, resume, fork, revert, compact, models, usage and sign-in state.

## 1. Goals and non-goals

Goals
- One long-lived engine per provider that speaks the CLI's own structured protocol, with no Node, no adapter and no SDK between Orkivo and the CLI.
- Feature parity with T3 Code for the basic Codex and Claude Code features listed in §6.
- The user's installed CLI and existing sign-in are used as they are; Orkivo never reads or stores credentials.
- Everything the agent starts is stopped when the user interrupts, closes the chat or quits Orkivo (§8).
- Protocol changes are caught by replay tests, not by users (§11).

Non-goals (not adopted from T3 Code)
- Remote control, mobile, pairing, cloud, realtime voice, projects, plugin marketplace, Codex `fs/*`, user verification, gateway OAuth, environments.
- ACP adapters (`codex-acp`, `claude-agent-acp`) and the Claude Agent SDK. They need Node, and the SDK is "© Anthropic PBC. All rights reserved" (§12).

## 2. How T3 Code does it (studied 2026-12-14)

| | Codex | Claude Code |
|---|---|---|
| Process | `codex app-server` (stdio) | `claude` started by the Agent SDK's `query()` |
| Framing | newline-delimited JSON-RPC 2.0 without the `"jsonrpc"` field | newline-delimited JSON (`stream-json` in and out) |
| T3 Code module | `packages/effect-codex-app-server`, `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts` | `@anthropic-ai/claude-agent-sdk`, `apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts` |
| Turn | `turn/start`, then `item/*` notifications until `turn/completed` | a `user` line, then `stream_event` / `assistant` / `user` lines until `result` |
| Approval | server requests `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/permissions/requestApproval` | control request `can_use_tool` |
| Interrupt | `turn/interrupt` | control request `interrupt` |
| Recorded wire tests | `apps/server/testkit/fixtures/*/codex_transcript.ndjson` | `apps/server/testkit/fixtures/*/claude_transcript.ndjson` |

T3 Code's four runtime modes, used as Orkivo's modes (§5): `approval-required`, `auto-accept-edits`, `auto`, `full-access`. Plan is a separate interaction mode.

## 3. Architecture

```mermaid
flowchart LR
 UI[React Chats] -- typed IPC + Channel --> CMD[Tauri chat_* commands]
 CMD --> ENG[engine::Engine]
 ENG --> CX[engine::codex\nCodexDriver]
 ENG --> CL[engine::claude\nClaudeDriver]
 CX -- JSON-RPC stdio --> APP[codex app-server\none per Codex account]
 CL -- stream-json + control --> CLI[claude\none per chat]
 ENG --> TREE[wire: session, descendant tracking\nand Windows Job Object]
 ENG --> STORE[(chat JSON files)]
```

### 3.1 Modules (`crates/orkivo-core/src/engine/`)

| File | Owns |
|---|---|
| `mod.rs` | `Engine` (one per app), `EngineEvent`, `RuntimeMode`, `InteractionMode`, `Decision`, `Question`, `TaskInfo`; routes a chat to its driver |
| `wire.rs` | spawn with an argv array, env and cwd; own OS session (`setsid`) plus descendant tracking and a crash registry (Unix), or a Job Object (Windows); reader task with a 4 MiB line cap; bounded write queue; stderr tail; transcript recorder (built in P0) |
| `rpc.rs` | JSON-RPC client for Codex: id allocation, pending map of `oneshot` senders, timeouts, server-request dispatch, notification fan-out |
| `codex.rs` | `CodexDriver`: one `codex app-server` per Codex account (`CODEX_HOME`), many threads in it; maps §6 features |
| `claude.rs` (built in P2) | `Session`: one `claude` process per chat, kept idle between replies (ADR 0020); control request/response correlation by `request_id`; maps §6 features |
| `replay.rs` (`#[cfg(test)]`) | runs a driver against a recorded `*.ndjson` transcript instead of a process |

`cli_chat.rs` keeps chat storage, attachments, project memory, previews and charts. Its process and parsing code moved into `engine/` (Claude in P2). `chat_permission.rs` (the MCP approval helper) was removed in P2: approvals use the `stdio` path, as T3 Code does (§14). The one-shot `codex app-server` client in `usage.rs` (ADR 0017: `model/list`, `account/rateLimits/read`, `account/usage/read`) moves onto the engine in P1. Process cleanup is in `wire.rs` (§8).

Protocol types are hand-written `serde` structs for the methods Orkivo uses, with unknown fields ignored and unknown notifications logged at debug level and dropped. They are not generated from the whole schema (110 client methods for Codex 0.177.4).

## 4. Wire protocols

### 4.1 Codex: `codex app-server`

Start: `<confirmed codex> app-server` with `CODEX_HOME=<account folder>` (or unset for the default login), cwd = Orkivo's data dir. The fingerprint is re-checked as today (ADR 0005).

Handshake (verified in the spike):
```json
-> {"id":1,"method":"initialize","params":{"clientInfo":{"name":"orkivo","title":"Orkivo","version":"<v>"},"capabilities":{"experimentalApi":true,"optOutNotificationMethods":["turn/diff/updated","item/commandExecution/outputDelta","item/fileChange/outputDelta","process/outputDelta"]}}}
<- {"id":1,"result":{"userAgent":"…","codexHome":"/Users/…/.codex","platformFamily":"unix","platformOs":"macos"}}
-> {"method":"initialized"}
-> {"id":2,"method":"account/read","params":{}}
<- {"id":2,"result":{"account":{"type":"chatgpt","planType":"prolite",…},"requiresOpenaiAuth":true}}
```
`experimentalApi: true` is required for background terminals (§6.6).

Thread and turn:
```json
-> {"id":3,"method":"thread/start","params":{"cwd":"<chat folder>","model":"<model>"}}
<- {"id":3,"result":{"thread":{"id":"<threadId>",…}}}
-> {"id":4,"method":"turn/start","params":{"threadId":"…","input":[{"type":"text","text":"…"}],"cwd":"…","approvalPolicy":"untrusted","approvalsReviewer":"user","sandboxPolicy":{"type":"readOnly"},"effort":"low","summary":"auto"}}
<- {"id":4,"result":{"turn":{"id":"<turnId>","status":"inProgress"}}}
<- {"method":"turn/started",…} … {"method":"item/agentMessage/delta","params":{"delta":"…"}} … {"method":"turn/completed","params":{"turn":{"status":"completed|interrupted|failed"}}}
```
The `turn/start` response only acknowledges the turn. The turn ends with `turn/completed`.

Approval (server → client request, answered with the same `id`):
```json
<- {"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":"…","turnId":"…","itemId":"…","command":"…","reason":null,"availableDecisions":[…]}}
-> {"id":7,"result":{"decision":"accept|acceptForSession|decline|cancel"}}
```
`decline` lets the turn continue and Codex explains; `cancel` ends the turn (spike, §13).

### 4.2 Claude Code: stream-json with the control protocol

Start (the argv the Agent SDK uses, tapped in the spike, without its hooks):
```
<confirmed claude> --output-format stream-json --verbose --input-format stream-json
  --permission-prompt-tool=stdio --setting-sources=user,project,local
  --permission-mode=<mode> --include-partial-messages
  [--allow-dangerously-skip-permissions]   (only when full-access is allowed)
  [--model <m>] [--effort <level>] [--resume <session_id> [--fork-session]]
  [--resume-session-at <message uuid>]   (used by the Agent SDK, not in `claude --help`)
  [--add-dir <dir>]… [--append-system-prompt <render hint>] [--mcp-config … --strict-mcp-config]
```
Env: `CLAUDE_CONFIG_DIR=<account folder>` (or unset), with `CLAUDECODE`, `CLAUDE_CODE_SESSION_ID` and `CLAUDE_CODE_ENTRYPOINT` removed so a Claude Code that launched Orkivo does not leak into the child (T3 Code does the same in `ClaudeHome.ts`).

Control messages (client → CLI), correlated by `request_id`:
```json
-> {"type":"control_request","request_id":"o-1","request":{"subtype":"initialize","hooks":{}}}
<- {"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"account":{"subscriptionType":"Claude Pro","apiProvider":"firstParty",…},"models":[…],"commands":[…],"current_permission_mode":"default","claude_code_version":"2.1.332"}}}
```
Subtypes used: `initialize`, `interrupt`, `set_permission_mode {mode}` (built in P2); later phases: `stop_task {task_id}`, `rewind_files {user_message_id, dry_run}`, `mcp_status`, `mcp_reconnect {serverName}`, `mcp_toggle {serverName, enabled}`, `rename_session {title, session_id}`, `get_context_usage`. `set_model {model}` and `apply_flag_settings {settings}` are not used: another model or effort starts a new process with `--resume` (as ADR 0020), because `set_model` is not in the Agent SDK's documented control types and the `apply_flag_settings` shape was not verified.

User message:
```json
-> {"type":"user","message":{"role":"user","content":"…"},"parent_tool_use_id":null}
```
Content may be an array of blocks for images and attachments.

Permission (CLI → client request), answered with the Agent SDK's documented `PermissionResult`:
```json
<- {"type":"control_request","request_id":"r9","request":{"subtype":"can_use_tool","tool_name":"Write","input":{…},"permission_suggestions":[…],"tool_use_id":"…"}}
-> {"type":"control_response","response":{"subtype":"success","request_id":"r9","response":{"behavior":"allow","updatedInput":{…},"updatedPermissions":[…]}}}
-> {"type":"control_response","response":{"subtype":"success","request_id":"r9","response":{"behavior":"deny","message":"The user declined this action in Orkivo.","interrupt":false}}}
```
Other CLI → client requests: `elicitation` (MCP form), `hook_callback` (only if Orkivo registers hooks; it does not), `mcp_message` (SDK MCP servers; not used). Anything else is answered with `{"subtype":"error"}`.

Output lines handled: `system` (`init`, `status`, `compact_boundary`, `api_retry`, `task_started`, `task_progress`, `task_notification`), `stream_event` (`content_block_delta` with `text_delta` / `thinking_delta`), `assistant` (`tool_use`), `user` (`tool_result`), `rate_limit_event`, `result`.

**Risk (accepted 2026-12-14):** `--permission-prompt-tool=stdio` and `control_request` are what the Agent SDK speaks, not a documented CLI interface. Orkivo follows T3 Code and uses them; replay fixtures and the drift check (§11) catch changes, and the version policy (§14) bounds what is supported.

## 5. Runtime modes

The chat stores `runtimeMode` and `plan`. Changing them mid-chat applies to the next turn: Codex gets them with `turn/start`, Claude's running process gets `set_permission_mode` before the next message. Switching into or out of full access starts a new Claude process (with `--resume`), since only a process started with `--allow-dangerously-skip-permissions` may bypass permissions.

| Orkivo mode | Codex `turn/start` | Claude permission mode |
|---|---|---|
| Ask first (`approval-required`, default) | `approvalPolicy:"untrusted"`, `sandboxPolicy:{type:"readOnly"}`, `approvalsReviewer:"user"` | `default` |
| Accept edits (`auto-accept-edits`) | `approvalPolicy:"on-request"`, `sandboxPolicy:{type:"workspaceWrite"}` | `acceptEdits` |
| Auto (`auto`) | `approvalPolicy:"on-request"`, `approvalsReviewer:"auto_review"`, `workspaceWrite` | `auto` |
| Full access (`full-access`) | granular `approvalPolicy` (`mcp_elicitations:true`, rest `false`), `sandboxPolicy:{type:"dangerFullAccess"}` | `bypassPermissions` (needs `--allow-dangerously-skip-permissions`) |
| Plan (`plan`, a toggle beside the mode) | `collaborationMode:{mode:"plan"\|"default",settings:{model,reasoning_effort}}` on every turn, so turning Plan off ends it; `settings.model` is the chat's model, or for "Account default" the model a new thread would get (`config/read` with the chat's folder, else `model/list`'s `isDefault`): the thread keeps the last model a turn named, so the thread's own model would stay after the user went back to the default; the plan streams as `item/plan/delta` (built) | `plan` (built); allowing `ExitPlanMode` answers with `updatedPermissions:[{type:"setMode",mode:<runtime mode>,destination:"session"}]` and turns the chat's Plan off |

Full access is off by default and needs an explicit confirmation per chat. Orkivo always sends a mode: the spike showed both CLIs otherwise follow the user's own settings (for example `defaultMode: auto` in `~/.claude/settings.json`).

## 6. Feature map

Status column: ✅ verified in the 2026-12-14 spikes, ◻ from the protocol and T3 Code but not yet run, ✗ not supported by that CLI.

### 6.1 Session, sign-in and models

| Feature | Codex | Claude Code | |
|---|---|---|---|
| Existing sign-in detected, no credential read | `account/read` | `initialize` → `account` | ✅ both |
| Plan / quota | `account/rateLimits/read`, `account/rateLimits/updated` | `rate_limit_event`, `get_context_usage` | ✅ both |
| Sign in | `account/login/start {type:"chatgpt"}` → `{authUrl, loginId}`; Orkivo opens `authUrl` (checked against the sign-in sites), then `account/login/completed {loginId, success, error}`; Cancel sends `account/login/cancel {loginId}` | `claude auth login` on a PTY (ADR 0021, unchanged) | ✅ Codex (built; cancel native, full browser sign-in not yet) / ✅ (existing) |
| Sign out | `account/logout` | `claude auth logout` | ◻ |
| Models and effort | `model/list` (`supportedReasoningEfforts`, `defaultReasoningEffort`); `model`, `effort` on `turn/start` | `initialize.models` (`supportedEffortLevels`); `--model`, `--effort` on a new process with `--resume` (built) | ✅ Codex, Claude `--effort` |
| Slash commands / skills | `skills/list` | `initialize.commands` | ◻ |

### 6.2 Turns

| Feature | Codex | Claude Code | |
|---|---|---|---|
| Send and stream | `turn/start`, `item/agentMessage/delta` | `user` line, `text_delta` | ✅ both |
| Reasoning display | `item/reasoning/summaryTextDelta` | `thinking_delta` | ◻ |
| Steer (message while a turn runs) | `turn/steer {threadId, expectedTurnId, input}` → `{turnId}`; Codex takes the message at its next step and records it as a `userMessage` item; output before that item still belongs to the reply that was running (codex-cli 0.177.4, verified natively), so the reply splits there | another `user` line: Claude queues it, ends the running reply with its own `result`, then answers it (a second `result`) | ✅ both (built) |
| Interrupt | `turn/interrupt {threadId, turnId}` → `status:"interrupted"` | `interrupt` → `result` `error_during_execution` | ✅ both (Codex 300 ms, Claude 59 ms mid-stream) |
| Token usage | `thread/tokenUsage/updated` | `result.usage`, `total_cost_usd` | ✅ both |
| Plan / todo updates | `turn/plan/updated` | `TodoWrite` tool input | ◻ |
| Images in prompt | `input` items | content blocks | ◻ |

### 6.3 Approvals and questions

| Feature | Codex | Claude Code | |
|---|---|---|---|
| Command / edit approval | `item/commandExecution/requestApproval`, `item/fileChange/requestApproval` (+ legacy `execCommandApproval`, `applyPatchApproval`) | `can_use_tool` | ✅ both |
| Allow once / for session / deny / stop turn | `accept` / `acceptForSession` / `decline` / `cancel` | `allow` / `allow` + `updatedPermissions` from `permission_suggestions` / `deny` / `deny` + `interrupt:true` | ✅ allow, deny |
| Extra permissions (network, paths) | `item/permissions/requestApproval` → `{permissions, scope}` | in `can_use_tool` (`blocked_path`) | ◻ |
| Questions from the agent | `item/tool/requestUserInput {questions}` → `{answers}` | `AskUserQuestion` via `can_use_tool` → `updatedInput.answers` (as today) | ◻ / ✅ (existing) |
| MCP form (elicitation) | `mcpServer/elicitation/request` → `{action, content}` | `elicitation` control request | ◻ |

UI rule (from T3 Code): one pending request per item; a request still open when the turn ends is resolved as `cancel`; Stop, closing the chat or quitting answers every open request with deny / `cancel` first.

### 6.4 Threads and history

| Feature | Codex | Claude Code | |
|---|---|---|---|
| Resume | `thread/resume {threadId}` | `--resume <id>` | ✅ Codex; Claude in production since ADR 0020 |
| Fork | `thread/fork {threadId, beforeTurnId?, excludeTurns}` → a new thread | `--resume <id> --resume-session-at <reply uuid> --fork-session` on the next process | ✅ both (built) |
| Revert to a message | `thread/revert {threadId, beforeTurnId}` (conversation only) | `rewind_files {user_message_id}` (files, only in the process that made the change) + the same truncating fork as Fork | ✅ both (built) |
| Compact | `thread/compact/start` → `{}`; Codex starts a turn with a `contextCompaction` item | `/compact` as a user message → `compact_boundary`, `result` | ✅ both (built) |
| Rename | `thread/name/set` → `thread/name/updated` | `rename_session {title, session_id}` | ✅ both (built, best effort) |
| Archive | `thread/archive` | Orkivo-side only | ◻ |
| History page | `thread/read`, `thread/turns/list` | Orkivo's chat file | ◻ |

### 6.5 MCP

| Feature | Codex | Claude Code | |
|---|---|---|---|
| Status | `mcpServerStatus/list {detail:"toolsAndAuthOnly"}` → `runtimeStatus` | `mcp_status` → `{mcpServers}` | ✅ both (built, while the CLI runs) |
| Reconnect / toggle | `config/mcpServer/reload` (all servers) | `mcp_reconnect {serverName}`; `mcp_toggle` not used | ✅ both (built) |
| MCP on / off per chat (ADR 0020) | not available | `--strict-mcp-config` (as today) | existing |

### 6.6 Background terminals and tasks

| Feature | Codex | Claude Code | |
|---|---|---|---|
| Start | the agent runs a command that keeps running: its `commandExecution` item stays `inProgress` after `turn/completed` | `Bash` with `run_in_background`, `Task` subagents → `system/task_started` | ✅ both |
| List | `thread/backgroundTerminals/list {threadId}` → `{data: [{itemId, processId, command, cwd, osPid}], nextCursor}` (**experimental API**, shipped by decision 2026-12-14) | `system/background_tasks_changed {tasks: [{task_id, description, task_type}]}`, the whole live list each time | ✅ both (built) |
| Output | `item/commandExecution/outputDelta`, `process/outputDelta` | `task_progress`, `task_notification.output_file` | not shown yet |
| Terminate one | `thread/backgroundTerminals/terminate {threadId, processId}` → `{terminated:true}` | `stop_task {task_id}` → `task_updated {patch:{status:"killed"}}`, `task_notification {status:"stopped"}` | ✅ both (built) |
| Terminate all | `thread/backgroundTerminals/clean {threadId}` → `{}` | `stop_task` for each listed task | ✅ both (built) |
| Task ends while the chat waits | nothing happens | **Claude starts a reply by itself** (`system/init` … `result`), which uses quota | ✅ Claude (spike) |

Built in P3: `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1` (ADR 0020) is removed. A waiting Claude process is read by a background reader (`claude::wait_idle`) that keeps the task list current, reads to its end any reply Claude starts by itself when a task ends, and denies that reply's requests, since nobody can answer them. Such a reply is saved in the chat as an assistant message before the user's next message (decision 2026-12-14). One that starts while a message goes out is told apart by its frames (Claude Code 2.1.332, verified natively): every reply to a message is `init`, then the message's echo (`user` with `isReplay`, also for `/compact`, as `<local-command-stdout>`, and when the API call fails), then output; a reply Claude starts by itself has no echo. Output before the echo is that reply's: it is saved before the message it preceded, its requests are denied; it is held in memory until then, so quitting Orkivo first loses it from the chat (Claude's session keeps it). The idle reaper and the three-idle limit never end a Claude process with live tasks or one writing a reply of its own; idle time counts from the last thing the process said. Changing the mode or Plan reaches a waiting process at once (`set_permission_mode`); one that refuses it is ended. The chat footer shows **Tasks n** while something runs, with Stop per task and Stop all; it polls `chat_tasks` every 3 s while the chat is visible. Codex terminals are listed only from an app-server that is already running and has the thread loaded; none is started for it. If a Codex build answers `thread/backgroundTerminals/*` with an error, the panel lists nothing (not the commands seen in the turn's items, as first planned) and Stop during a reply still ends that reply's commands.

### 6.7 Not supported

User shell commands (`thread/shellCommand`, Codex's `!` prompt): left out by decision (2026-12-14). Review mode (`review/start`), subagent trees beyond showing their steps, realtime, and goals.

## 7. Data model and IPC

### 7.1 Chat file (`<app data>/chats/<id>.json`)

Added fields, all `#[serde(default)]` so existing chats load unchanged:

| Field | Type | Meaning |
|---|---|---|
| `runtimeMode` | `"approval-required" \| "auto-accept-edits" \| "auto" \| "full-access"` | default `approval-required` |
| `plan` | `bool` | default `false`; both providers (Claude turns it off when the plan is allowed) |
| `effort` | `string` | "" = the model's default; one CLI argument, never starting with `-`; cleared when the model or account changes |
| `messages[].usage` | `{input, cachedInput, output, reasoning}?` | tokens of the reply, summed over its model calls (Codex `thread/tokenUsage/updated` → `last`) |
| `messages[].turnId` | `string?` | built: Codex turn id (both parts of a steered turn share it), or Claude message uuid (a reply's last assistant message; a user message's echo from `--replay-user-messages`), for revert and fork |
| `resumeAt` | `string?` | built, Claude only: after a revert or in a fork, the next process runs `--resume <session> --resume-session-at <resumeAt> --fork-session`; cleared once Claude reports the new session |
| `messages[].stopped` | `bool` | built: the user stopped the reply (no error is kept for it) |

Background tasks are not stored; they end with the process.

### 7.2 Commands (all inputs validated: UUID ids, bounded text, enums)

| Command | Change |
|---|---|
| `chat_send(id, text, attachments, onEvent)` | unchanged; refused while a turn runs |
| `chat_steer(id, text)` | built (instead of `chat_send` steering): sends the text to the running reply; resolves when the CLI took it. No attachments |
| `chat_stop(id)` | Codex (built): `turn/interrupt`, then `thread/backgroundTerminals/terminate` for the commands this turn started; the app-server stays. Claude (built): open requests denied, `interrupt`, then up to 5 s for the `result`; the process stays for the next message, or is ended when no `result` comes |
| `chat_permission(id, allow, answers?)` | unchanged (built): the id is Orkivo's, never the CLI's. "Allow for this session" stays in the chat view, which answers later requests of the same kind (`Command`, `Edit`, `Permissions`) itself |
| `chat_set_mode(id, mode, confirm)` | built for both providers; full access needs `confirm: true`, sent after a confirmation dialog |
| `chat_set_effort(id, effort)`, `chat_set_plan(id, plan)` | built; the model picker has an Effort group when the model lists levels, Plan is a toggle in every chat |
| `chat_tasks(id)` / `chat_task_stop(id, taskId?)` | built; no `taskId` = stop all; a Claude task id must be one Claude listed |
| `chat_delete(id)` | built: ends the chat's Codex terminals (`clean`) and its waiting Claude process with its tasks before the record is removed |
| `chat_fork(id, index)`, `chat_revert(id, index)` → `{chat, filesRestored}`, `chat_compact(id, onEvent)`, `chat_rename(id, title)`, `chat_mcp_status(id)` → servers or null, `chat_mcp_reconnect(id, name)` | built. `index` is a reply; revert removes the later messages. Without provider ids (older chats; Claude before a compaction) the next message starts a new session with a recap. Codex refuses a cut inside a steered turn. Revert and fork are refused while a reply runs |
| `account_status(accountId?)` | built for Codex: starts the account's app-server and returns `{signedIn, kind, plan}` from `account/read` (no email). The Accounts page shows it per Codex account. Claude: not built (its `initialize` needs a whole Claude process per account) |
| `provider_login(kind, accountId?, onLine)` / `setup_cancel(kind)` | unchanged commands: for Codex they now run the in-band sign-in above instead of `codex login`; the sign-in panel shows no code field for Codex. Claude keeps the PTY sign-in |

### 7.3 Events (`ChatEvent`, streamed on the chat's Channel)

Existing: `Waiting`, `Text`, `Step`, `Permission`. Built in P4: `Steer {text}` (the reply so far ends, the message follows, a new reply starts; Codex when the message's `userMessage` item starts, Claude when the queued message's turn begins). Planned: `Reasoning {text}`, `Turn {state: started|completed|interrupted|failed, error?}`, `Permission` gains `options` and `kind` (`command | edit | permissions | question | elicitation`), `Task` (not built: the panel polls `chat_tasks` instead), `Usage {input, output, cached, costUsd?}`, `Quota {…}` (also feeds Overview usage), `Plan {steps}`, `Notice {level, text}` for `warning`, `configWarning`, `deprecationNotice`, `api_retry`.

## 8. Process lifecycle and cleanup

- **Codex:** one app-server per Codex account, started on first use, kept while any chat of that account is open or for 5 minutes idle. A thread is unsubscribed (`thread/unsubscribe`) when its chat's tab closes, the chat is deleted or moves to another account; its background terminals keep running and listed (codex-cli 0.177.4, verified natively), so they still keep the app-server, and the next message resumes the thread. It runs in Orkivo's data folder, never `/tmp`.
- **Claude:** one process per chat, the same reuse rules as ADR 0020 (at most three idle, five minutes), plus "never reap with live tasks" (built in P3). Closing a waiting process stops its tasks with `stop_task` before stdin closes; `close_idle` (chat deleted, Orkivo quitting) drops the process at once, which kills its tree. The spike showed why the tree kill matters: a background `sleep` outlived a killed `claude`.
- **Stop order:** answer open requests → interrupt the turn → terminate background terminals / stop tasks → close stdin → wait 2 s → kill the tree.
- **Process tree (spike and G0 findings):** commands the agent runs leave the CLI's process group, and both CLIs start them in **a session of their own**: Codex every shell command (`sid` = the command's pid, parent = `codex`), Claude its background Bash. After `turn/interrupt`, Codex leaves a running command alive. A session kill (`pty::kill_session`) therefore misses them, and Codex only cleans them up itself when it exits normally. `wire.rs` (built in P0) handles this:
  - Unix: the engine starts in its own session (`setsid`). Every 2 s, and when `shutdown` starts, it reads the process table (`/proc` on Linux, `proc_listallpids` and `proc_pidinfo` on macOS) and adds the engine's descendants, by parent pid, with their start times to a known set. Drivers also call `Process::track_now()` whenever the CLI reports a tool or task starting (Codex `item/started`, Claude `tool_use` and `task_started`), so tracking does not wait for the timer. Stopping kills every known pid whose start time still matches, everything below it, and the engine's session. A pid that was reused has another start time and is left alone: start times are clock ticks on Linux and microseconds on macOS (an earlier `ps -o lstart` version had whole seconds, so a pid reused within the same second would have matched).
  - Unix crash recovery: the known set is written to `<app data>/engine-sessions.json` with the engine's pid and start time; Orkivo's `setup` takes the recorded engines out of the file (`registry::take`) before engines can record themselves, then kills them on a background thread (`registry::kill`): the recorded tools whose start times match and the engine's session unless its pid was reused. An engine started meanwhile is never among them. The file is written to a temporary file and renamed, so a crash never leaves half of it. A tool is recorded from the driver's `track_now()` call; one the CLI never reports is recorded by the next 2 s timer, so only an unreported tool started less than 2 s before a crash is missed.
  - Windows: the engine is assigned to a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, which ends every child when Orkivo closes the handle or exits. `orkivo-core` depends on `windows-sys` 0.61 for it (MIT or Apache-2.0, already in `Cargo.lock`). A tool that breaks away from the job is not covered; none was seen yet.
- MCP servers exited by themselves when their stdin closed in the spike (13 servers, macOS); one that ignores EOF is a descendant and is killed.
- Quitting Orkivo runs the stop order for every engine; on Unix it then sweeps the registry, which also ends the processes replies still hold. After a crash, Windows ends the Job, and on Unix the next start sweeps the registry.

## 9. Security and privacy

- Argument arrays only; executables are the confirmed ones with the fingerprint re-checked (ADR 0005).
- No credential files are read. Sign-in state comes from `account/read` and `initialize`.
- Approval requests shown in the UI are bounded (command 4 KiB, diff 256 KiB) and treated as untrusted text.
- Full access needs a per-chat confirmation, and is shown on the chat's Permissions chip under the message box (an open lock), where the settings bar moved with the composer redesign.
- Logs never include prompts, outputs or account email; `account` is reduced to plan and provider before it reaches the UI.
- Line cap 4 MiB, reply cap 2 MiB, 200 steps, 30-minute turn limit (as ADR 0020); task output keeps the last 64 KiB per task.

## 10. Phases and gates

Each phase ends with QA, native smoke on macOS, Linux and Windows, and human approval before the next.

| Phase | Scope | Gate |
|---|---|---|
| **P0 Foundations** (built 2026-12-14) | `wire.rs` (session, descendant tracking, crash registry swept at app start, Windows Job Object, transcript recorder), `rpc.rs`, `replay.rs`, `version.rs`, `examples/record_transcript.rs` | G0: an agent's `sleep 300` is gone after interrupt, chat close and an Orkivo crash, on all three systems, for both CLIs |
| **P1 Codex engine** (built 2026-12-14, `engine/codex.rs`) | app-server per account, thread per chat, turns, streaming, approvals, questions, interrupt, resume, models, usage, quota; remove `codex exec`; move `usage.rs`'s app-server calls onto the engine; runtime mode picker, effort, Plan, tokens per reply | G1: replay fixtures pass in CI; native turn, deny, interrupt, resume on all three systems |
| **P2 Claude engine** (built 2026-12-14, `engine/claude.rs`) | control protocol on the persistent process: `initialize`, `set_permission_mode`, `interrupt` (instead of kill); model and effort by restart with `--resume` (§4.2), `can_use_tool` over stdio replacing the MCP helper, plan mode and `ExitPlanMode` | G2: allow, allow for session, deny, question and plan exit work natively on all three systems; `chat_permission.rs` removed |
| **P3 Background work** (built 2026-12-14) | Codex background terminals (experimental API), Claude tasks and `stop_task`, task panel, reaper rule | G3: every started task or terminal is listed and stoppable, and none survives chat close |
| **P4 Thread operations** (built 2026-12-14) | steer, fork, revert, compact, rename, MCP status and reconnect | G4: replay fixtures per operation |
| **P5 Sign-in in-band** (built 2026-12-15) | onboarding and accounts use `account/read` / `initialize`; Codex sign-in through `account/login/start` / `account/login/completed` / `account/login/cancel` instead of `codex login` on a PTY | G5: Codex sign-in, cancel and a pasted-code-free browser flow on all three systems; Claude sign-in unchanged (`claude auth login`) |

Files touched per phase (expected): `crates/orkivo-core/src/engine/*` (new), `cli_chat.rs`, `chat_permission.rs` (P2, maybe removed), `lib.rs` exports, `apps/desktop/src-tauri/src/lib.rs` (commands), `apps/desktop/src/Chats.tsx` and new components for mode picker, approvals, task panel, `usage.rs` (quota source), docs and ADRs.

## 11. Testing

- **Unit:** framing, line cap, id correlation, every `EngineEvent` mapping, mode → parameter tables (§5), decision mapping (§6.3), input validation.
- **Replay (CI, no CLI, no quota):** transcripts in `crates/orkivo-core/tests/fixtures/engine/{codex,claude}/<scenario>.ndjson`, same shape as T3 Code's (`expect_outbound` / `emit_inbound`; `runtime_exit` closes the CLI there). A replay fails on a frame the client sends after the transcript ends, an unknown entry type, or an expected frame that does not come within 10 s. Scenarios: simple, deny, allow, allow-for-session, question, interrupt mid-stream, interrupt during command, steer, resume, fork, revert, compact, background terminal list and terminate, Claude task stop, plan mode exit, MCP elicitation, unauthenticated account.
- **Recording:** `cargo run -p orkivo-core --example record_transcript -- <out.ndjson> <cli> [args…]` sends JSON lines typed on stdin and records both directions; manual, with approval for quota, at the floor and the newest tested CLI versions (§14); personal data (emails, paths, organization names) replaced before commit.
- **Schema drift (built):** `python3 scripts/codex_schema_check.py [--codex PATH] [--update]` runs `codex app-server generate-json-schema --experimental` and diffs the methods and fields Orkivo uses against `tests/fixtures/engine/codex/schema-<version>.json`. For Claude, a drift check compares the tapped argv and `initialize` response keys.
- **Native:** macOS, Linux and Windows smoke per phase; browser tests with mocked IPC do not replace them.

## 12. Licensing

- T3 Code is MIT (© 2026 T3 Tools Inc.). Porting its logic to Rust is a derived work: ported modules carry a header naming the source file, and the MIT notice goes into `THIRD_PARTY_LICENSES.md`. Recorded transcripts are Orkivo's own recordings, not copies of T3 Code's fixtures.
- No Claude Agent SDK code is copied or bundled. The Claude protocol is implemented from the observed wire and the SDK's public `PermissionResult` contract.
- No Node runtime is bundled.

## 13. Spike evidence (2026-12-14, macOS arm64, codex-cli 0.177.4, Claude Code 2.1.332)

Spike code lived in Orkivo's scratch folder and is not committed.

| Check | Codex app-server | Claude control protocol |
|---|---|---|
| Existing sign-in, no credential read | `account/read`: chatgpt, plan prolite | `initialize`: Claude Pro, firstParty |
| Quota | `account/rateLimits/read` | `rate_limit_event` |
| Deny | `status:"declined"`, turn continued, no file written | `tool_result is_error`, turn continued, no file written |
| Allow | command ran | — |
| Interrupt | `interrupted` in 300 ms while `sleep 30` ran | mid-stream after 42 deltas, `result` in 59 ms |
| Resume | `thread/resume` returned the thread with 1 turn | `--resume` process started; history not checked without a turn |
| Leftover processes | `sleep 30` survived interrupt and group kill | background `sleep 30` survived group kill |
| Process group | clean | clean |

The same checks through ACP adapters (codex-acp 2.14.1, claude-agent-acp 0.117.1) also passed, but needed Node and the Agent SDK, and Codex's deny ended the turn instead of continuing.

### G0 (P0 gate), 2026-12-14, macOS arm64

Unit tests (`cargo test -p orkivo-core engine::`; Unix only, so CI runs them on Linux, and Windows CI only builds the Job Object code) start a fake CLI whose tool sits in its own process group or calls `setsid`, and check that shutdown, drop and a crash plus sweep end it. Native check through `engine::wire` and `engine::rpc` with the real CLIs, the agent running `sleep 300`:

| Engine end | Codex 0.177.4 (approval accepted, then) | Claude Code 2.1.332 (background Bash) |
|---|---|---|
| `turn/interrupt`, then `shutdown` | command still alive after interrupt; gone after shutdown | not run (interrupt is P2) |
| drop (no grace) | gone | gone |
| crash (engine SIGKILLed, no Drop), then sweep | alive after crash; gone after sweep | alive after crash; gone after sweep |

Version check read `0.177.4` from Codex's `initialize` user agent and `2.1.332` from Claude's `initialize`. Linux and Windows native runs: not run.

### G1, 2026-12-14, macOS arm64

Replay tests (`cargo test -p orkivo-core engine::codex`, in CI): a reply with steps and summed tokens, Plan with effort and leaving Plan, declined and allowed approvals, a question, an MCP form, a request for another thread, Stop with only this turn's command terminated, resume with the chat's mode and model, a failed turn, and a Codex below the floor. Native (`native_codex`, ignored by default; `ORKIVO_NATIVE_CODEX=$(which codex) cargo test -p orkivo-core native_codex -- --ignored`), codex-cli 0.177.4: reply with `low` effort and its tokens, declined command (file not written), Plan (no file written), Stop during `sleep 300` (gone after Stop), and resume in a new app-server (the thread remembered the first reply): all passed in 32.6 s. Linux and Windows native: not run.

### G2, 2026-12-14, macOS arm64

Native, no quota (no model call), Claude Code 2.1.332: the argv of §4.2 without `-p`, with `--mcp-config {"mcpServers":{}} --strict-mcp-config`, answered `initialize` (`claude_code_version`, `current_permission_mode:"default"`), `set_permission_mode {mode:"plan"}` and `interrupt` with `success`. Replay tests (`cargo test -p orkivo-core engine::claude`, in CI): a reply with steps and its session, deny / allow / question / MCP form / unknown request, Plan switched in place and left by allowing `ExitPlanMode`, Stop that interrupts and keeps the process, a failed reply that closes it, a Claude below the floor; plus a fake CLI on Unix that checks process reuse, restart on changed settings, Stop and failure. Native turns (`native_claude`, ignored by default; `ORKIVO_NATIVE_CLAUDE=$(which claude) cargo test -p orkivo-core native_claude -- --ignored`: Claude Code 2.1.332 with `haiku`): Write denied (file not written), Write allowed (file written), `AskUserQuestion` answered (reply used the answer), Plan left by allowing `ExitPlanMode` (chat's Plan turned off), Stop mid-stream (process kept and answered the next message): all passed in 33.8 s. Linux and Windows native: not run.

### G3, 2026-12-14, macOS arm64

Review fixes (2026-12-15, quota approved): the native tests (`native_codex*` with codex-cli 0.177.4 and the floor 0.174.0, `native_claude*` with Claude Code 2.1.332) pass; `codex_schema_check.py` finds all 44 methods Orkivo uses in both Codex versions (`schema-0.174.0.json`, `schema-0.177.4.json`). Probes with the real CLIs settled the steer split, the echo that tells Claude's own replies apart, and what `thread/unsubscribe` keeps.

Spike (quota approved), Claude Code 2.1.332 with `haiku` and codex-cli 0.177.4: the frames in §6.6 were seen as listed; `stop_task` and `terminate` ended the commands; a Claude background task that ended while the process waited made Claude reply by itself; closing Claude's stdin with a live task did not end Claude within 10 s, and the task outlived a kill of `claude` alone. Replay tests (in CI): Claude tasks listed, only a listed task stopped, a reply Claude started while waiting kept and its tool request denied (`claude/tasks.ndjson`); Codex list, terminate, clean and a Codex without the API (`codex/terminals.ndjson`); the fake Claude CLI on Unix saves a self-started reply before the next message. Native through Orkivo's code (ignored by default, use quota): `native_claude_tasks` (Claude Code 2.1.332, `haiku`): a background `sleep` listed, ended by `stop_task` with the list following, another one ended by closing the chat's waiting process, passed in 19.8 s; `native_codex_terminals` (codex-cli 0.177.4): a `sleep` left running listed, ended by `terminate`, another one ended with the engine, passed in 26.6 s; no `sleep` was left afterwards. Linux and Windows native: not run.

### G4, 2026-12-14, macOS arm64

Decisions (human, 2026-12-14): all of P4 in one batch; revert restores Claude's file changes too (Codex: conversation only); a message sent while a reply runs joins it. Spike (quota approved), Claude Code 2.1.332 with `haiku` and codex-cli 0.177.4: the frames in §6.2, §6.4 and §6.5 were seen as listed. Claude's streamed message uuids are the session transcript's; `rewind_files` restored `a.txt` in the running process and answered "No file checkpoint found" after a restart; a truncating fork resumed at the right reply; it failed with "No message found" after a `/compact`, which is why Orkivo falls back to a recap there. File checkpoints need `CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING=true`, set on every Claude process. Replay tests (in CI): `codex/thread_ops.ndjson` (resume, steer, compact, fork, revert, name, MCP status and reload), `claude/steer_compact.ndjson` (queued message, uuids, `/compact`), a scripted Claude for `rename_session`, `mcp_status`, `mcp_reconnect` and `rewind_files` through a waiting process, and `cli_chat` tests for revert and fork (ids, recap fallback, compaction, steered Codex turns). UI: Fork and Go back on replies, a send button to the running reply, Compact, MCP status with Reconnect, Rename on the chat tab. Native through Orkivo's code (ignored by default, use quota): `native_claude_thread_ops` (Claude Code 2.1.332, `haiku`): a queued message answered after the running reply, `rewind_files` restoring `a.txt` from "two" to "one", a fork resumed at the first reply (it remembered "done1", new session id), and `/compact`, passed in 21.5 s; `native_codex_thread_ops` (codex-cli 0.177.4): steer, fork before the second turn (remembered "one"), revert before the steered turn (remembered "two"), compaction, rename and MCP status, passed in 36.3 s. Linux and Windows native: not run.

### G5, 2026-12-15, macOS arm64

Replay (`codex/login.ndjson`, in CI): `account/read` signed out and in (the email is dropped), a sign-in that opens the link and ends on its own `account/login/completed` (another login's completion is ignored), a denied sign-in, and Cancel sending `account/login/cancel`. UI tests: a Codex account shows "not signed in" / "signed in · plus", and its sign-in panel has the link but no code field. Native, no quota (`native_codex_sign_in_cancel`, codex-cli 0.177.4, a new `CODEX_HOME`): signed out, the link is on `auth.openai.com`, Cancel ends it twice in a row; passed in 1.1 s. Full browser sign-in (by the human, 2026-12-15): a Codex account signed in through the browser without a code and the Accounts page showed "signed in · prolite". **Not run:** Linux and Windows.

## 14. Decisions (human, 2026-12-14)

1. **Claude approvals follow T3 Code:** `--permission-prompt-tool=stdio` and `can_use_tool`. The MCP approval helper is removed in P2.
2. **Codex background terminals ship** on the experimental API (`experimentalApi: true`), with the fallback in §6.6.
3. **User shell commands are left out.** An earlier decision the same day included them; the maintainer withdrew it.
4. **Supported CLI versions are the ones Orkivo supports today.** Orkivo enforces no range yet (ADR 0003); the versions it has been checked with are codex-cli 0.174.0 (ADR 0003, 0008, 0015) and 0.177.4, and Claude Code 2.1.332 and 2.1.337. So:
   - floor: codex-cli **0.174.0**, Claude Code **2.1.332**; replay fixtures are recorded at the floor and at the newest tested version;
   - the engine reads the version from `initialize` (Codex `userAgent`, Claude `claude_code_version`); below the floor the message is not sent (`UNSUPPORTED`): the chat says which version is needed and offers **Update**, which runs the official installer of onboarding (ADR 0021) after showing it, then confirms the new executable;
   - newer versions are allowed; a feature whose method or control request is rejected is hidden for that chat (for example background terminals), and the drift check (§11) is run before each Orkivo release.
5. **Codex sign-in moves to `account/login/start`** in P5.

These change ADR 0020 and 0021 as listed in ADR 0024.
