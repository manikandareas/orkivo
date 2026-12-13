# ADR 0020: Chats through the provider CLIs

Status: Accepted · Date: 2026-12-07 · Supersedes [ADR 0007](0007-structured-chat-anthropic-api.md)

## Context
Users who are not developers want a plain chat window, like the Claude or ChatGPT desktop apps, using the Claude Code or Codex accounts they already signed in to. The earlier chat (ADR 0007) called the Anthropic Messages API with a paid API key, was Claude-only and was hidden from the UI.

## Decision
- **Chats** is a sidebar page with tabs. The home screen is a composer like Claude Desktop; Claude Code's default login is preselected and the user can switch account (Claude Code or Codex, named or default login), a model and a folder, required before the first message (it starts as the user's Documents folder, from Tauri's `documentDir`, and can be changed), because files the AI creates are saved there (chats created before this keep their private folder).
- **The provider's own CLI**, through each CLI's documented non-interactive mode, with the account's `CLAUDE_CONFIG_DIR` / `CODEX_HOME` and the confirmed executable (fingerprint re-checked):
  - Claude Code: `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --append-system-prompt <chart hint> --permission-mode default --mcp-config <helper> --permission-prompt-tool mcp__orkivo_permissions__approve [--model m] [--resume <session_id>]`. Files can be attached with a button or by drag and drop; they are copied (max 10, 25 MiB each) into the chat's private folder.
  - Codex: `codex exec --json --skip-git-repo-check --sandbox workspace-write -C <folder> [--model m] [resume <thread_id>] -`.
  - The message goes on stdin, never on the command line. The provider session or thread id from the output continues the conversation.
- **A Claude process stays up between messages** (2026-12-13; before, every message ran a new one). Starting Claude also starts the account's MCP servers, which delayed every reply: 1.4–1.9 s with three servers (0.3 s without), 4 s with an HTTP server that takes 1 s per request and 30 s with one that hardly answers (Linux; starting processes is slower on Windows). Messages are JSON lines on stdin (`--input-format stream-json`) and a `result` line ends each reply; the second message then took 0.08 s to reach the API.
  - A process waits at most 5 minutes, at most three wait at once, and they end with Orkivo. A stopped, failed or timed-out reply ends its process. The next message then starts a new one with `--resume`.
  - Before reuse, Orkivo compares what the process read at start: arguments (model, MCP on or off, folders), account, executable, `CLAUDE.md`, settings, sign-in file and MCP servers. Any change starts a new process. Not noticed until the process ends: a sign-in kept in the macOS keychain, and edits to plugins or skills that leave those files unchanged.
  - `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1` keeps a waiting process from starting work nobody asked for. Background tasks ended with the reply before, too.
  - Codex still runs once per message.
- **MCP servers per chat.** A chat can turn the account's MCP servers off (**MCP on / MCP off**, on by default): Claude then gets `--strict-mcp-config`, which keeps only Orkivo's approval helper. The last choice on the home screen is kept for new chats. Codex has no such switch here.
- **Charts.** Replies may contain a ` ```chart ` block holding a plain JSON Chart.js config; the app renders it with Chart.js (MIT, 4.6.3, loaded on demand) after checking the chart type, the data shape and at most 5,000 points, and shows anything else as code. JSON cannot carry functions, so no AI-written code runs. Claude is told about this with `--append-system-prompt`; Codex has no such flag, so it is not told and draws charts only when asked.
- **Files in replies.** Images (`![alt](path)`) and file names of pages, images and PDFs (`` `report.html` ``, `[x](report.html)`) in a reply open a preview when they are inside the chat's folder. `chat_file_preview` checks the type and that the path resolves inside that folder (no links), then serves it through the existing `orkivo-preview` scheme: pages in an `allow-scripts` iframe without same-origin, so they cannot reach Orkivo or its IPC. Anything else stays text.
- **Questions from the AI.** Claude's `AskUserQuestion` reaches the approval helper like any tool. The chat shows its questions with their options and an "Other" field, and Submit allows the call with `updatedInput.answers` (question → chosen labels, comma-joined, or the typed text), as the Agent SDK does; Skip denies it. "Allow in this session" never answers questions. Codex has no such tool.
- **Switching account in a chat.** A running chat can move to another account or provider (`chat_set_account`, refused while a reply runs). Sessions live in each account's own config folder and cannot be resumed elsewhere, so the conversation restarts there: the stored session is cleared and the next message starts with a plain-text recap of the latest messages (at most 24 KB). Switching provider also resets the model to the account default.
- **Project memory.** Chats in one folder share its `CLAUDE.md` (Claude) or `AGENTS.md` (Codex), which the CLIs read on every turn; conversations themselves stay separate. A chat's "Project memory" button edits that one file (at most 256 KB, not through a link); nothing else in the folder is written.
- **What the AI may do.** The user asked for file and database access for non-engineers. Claude can read and edit files in the chat folder, use web search and fetch and the account's MCP servers (such as DBHub, read-only per ADR 0019), and run shell commands. Every action that needs permission (such as editing a file or running a command) is shown in the chat with Allow / Deny: Orkivo's own executable runs as a small MCP server (`--chat-permission-mcp`) and forwards each request over loopback with a per-process token to the app. No answer, Stop or closing the app is a deny. Codex runs commands only inside its `workspace-write` sandbox.
- **Streaming and steps.** Text deltas (Claude) and agent messages (Codex) stream to the UI. Tool calls are shown as plain steps ("Read notes.txt", "Searched the web: …", "Used execute_sql (dbhub)"). Each line is capped at 4 MiB, a reply at 2 MiB and 200 steps, and a turn at 30 minutes. Stop kills the process.
- **Storage.** Each chat is a JSON file in `<app data>/chats` holding messages, steps, errors and the provider session id. "Delete all Orkivo data" removes these files. Files in folders the user chose are never removed.
- The API-key chat, the Anthropic client, the agent library and the API-key settings are removed. Claude models in pickers are Claude Code's aliases (opus, sonnet, haiku, fable).

## Alternatives
- Keep the Anthropic API chat: it needs a paid key, covers Claude only and does not use the user's subscription.
- One Claude run per message: simpler, and the first version of this ADR, but every reply waited for the MCP servers to start.

## Consequences
- Usage counts against the account's plan limits, like using the CLI directly.
- Migration 0014 drops the old API-key conversation and library tables. A previously saved API key is deleted from the system password store once on first start.
- Event shapes the docs leave unspecified are parsed leniently. Unknown events are ignored.
