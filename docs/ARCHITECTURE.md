# Orkivo — Architecture

Status: Agreed architectural direction. Detailed contracts and implementation remain subject to phase approval.

## Decisions
Rust core + Tauri 2 desktop, React frontend, SQLite local store. Modular monolith, no cloud dependency for MVP. No rewrite by default. Cargo workspace with modules first, extract crates only when meaningful.

```mermaid
flowchart TD
 UI[React UI] --> IPC[Tauri typed commands and events]
 IPC --> APP[Application services]
 APP --> WS[Workspace and profile service]
 APP --> SESSION[Session supervisor]
 SESSION --> ADAPTER[Provider capability registry and adapters]
 ADAPTER --> PTY[PTY byte stream]
 PTY --> CLI[Provider-native CLI]
 ADAPTER --> CHAT[Structured conversation events]
 CHAT --> API[Official provider interfaces]
 APP --> DB[(SQLite)]
 APP --> KEY[OS credential store]
 APP --> EXT[Extension registry]
 APP --> USAGE[Local usage adapters]
```

## Proposed layout
```
orkivo/
  apps/desktop/{src,src-tauri}/
  crates/orkivo-core/src/{workspace,provider,session,storage,security,extension,usage}/
  docs/adr/
  tests/fixtures/
  .github/workflows/
  Cargo.toml
  Cargo.lock
  AGENTS.md
  CLAUDE.md
```
Start with desktop and one core crate. UI depends on typed IPC only; core has no Tauri dependency. No speculative empty crates. Future CLI and Host can share the core.

## Boundaries and contracts
Provider adapter: detect/version, capabilities, validated launch specification, optional auth status, supported resume/usage/config adapters. Unknown capability is explicit. Do not assume all providers support account switching or structured chat. Use native auth; never capture tokens. Resolve executable using OS-aware paths, validate identity and pass argument arrays, not shell interpolation. No arbitrary command IPC.

The developer workspace uses the shared Session and connection profile services. The local profile registry stores stable IDs, provider kind, labels, default selection and nonsecret configuration references. One provider can have several profiles. The provider adapter produces the validated launch specification and supplies the supported native authentication and inventory operations. The session records the resolved profile and model at launch. Changing a default affects future sessions. Each authenticated profile uses its own validated provider state and credential scope. Credentials stay with the provider CLI or its supported store.

For Claude Code, use a profile-specific `CLAUDE_CONFIG_DIR`. For Codex, validate separate `CODEX_HOME` directories and the configured credential store through the PTY path. See [ADR 0013](adr/0013-open-source-provider-profiles.md).

Workspace service: stable UUID, display name, optional canonical local directory, optional category/Git metadata. Validate existence/access at launch; directory selection is not a sandbox. Never auto-delete files. Profile service stores references to instructions and capability-specific settings; no plaintext secrets.

Session supervisor: states CREATED -> STARTING -> RUNNING -> STOPPING -> EXITED/FAILED; interrupted records become INTERRUPTED on next startup. Per-session PTY, bounded buffers, sequence numbers, resize, input, cancel, exit code. Use OS process groups/job objects where supported; handle timeouts, concurrent close and child cleanup. Closing app requires explicit policy (MVP stop sessions with confirmation). Do not advertise detached sessions. Concurrent agents writing same folder may conflict; warn, later support explicit isolation/worktrees.

IPC proposed commands: list/create/update/delete_workspace, list_providers, detect_provider, start_session, write_session_input, resize_session, stop_session, list_sessions, list_profiles, save_profile, list_extensions, preview_extension_change, apply_extension_change, get_usage_summary, get_settings, update_settings. Implement incrementally. Typed request/result with stable error code and message; session output streamed as bounded chunks through channels/events with session ID and sequence. Never expose generic shell execution or broad filesystem IPC. One exception: a Codex chat runs a `!` command the user typed through Codex's `thread/shellCommand`, with the limits in [ADR 0024](adr/0024-provider-engine.md).

## Data model
| Table | Key fields |
|---|---|
| workspaces | id, name, root_path nullable, category, created_at, updated_at |
| provider_profiles | id, provider_kind, label, config_json (nonsecret), credential_ref nullable |
| agent_profiles | id, workspace_id nullable, provider_profile_id, name, instructions_ref, options_json |
| agent_sessions | id, workspace_id, provider_profile_id, selected model, agent_profile_id nullable, state, started_at, ended_at, exit_code |
| extensions | id, kind, source, version, checksum, config_scope |
| extension inventory (derived) | provider, profile ID, extension identity, version, source, scope, enabled state, observation status |
| usage_events | id, provider, session_id nullable, source_event_key, model, token_fields nullable, observed_at, source, coverage |
| app_settings | key, value_json |
| audit_events | id, action, target_type, target_id, outcome, created_at |

UUIDs, UTC timestamps, foreign keys, indexes on session/workspace/time and usage source identity. Unique source event keys scoped by provider/source for idempotency; avoid double-counting overlapping sources. Use migration files and foreign key enforcement. Retention configurable (proposal: usage/session metadata 90 days, audit 90 days); no raw transcript persistence by default. Conversation history and artifact metadata are local. Store attachment references and the approved content version. Keep history readable when a file is missing or inaccessible and require renewed approval before sending changed content. Provider thread IDs are optional resume references. Export and deletion document which Orkivo-managed records and files they cover. Exact schema follows phase-specific design review.

## Extension management
Inventory adapters query supported provider interfaces or documented installation metadata without reading credentials. The typed result groups installations by provider and profile, with explicit empty, unavailable, unsupported and partial results. Keep provider-wide or workspace-wide scope visible. Catalog entries and cached observations do not establish installation. Report when inventory was observed and refresh after apply. Inventory is read-only.

Apply accepts an explicit set of compatible profile IDs and returns a result per profile. Serialize changes on the same profile. Treat unknown hook status as requiring approval. Curated manifests describe provider support, source, version, checksum where available, requested permissions, changes and uninstall strategy. Preview and explicit approval before side effects. Stage, validate, backup, apply atomically where feasible, verify, rollback. Do not claim checksum establishes publisher trust; review publisher and distribution mechanism. Preserve user edits; detect concurrent changes. Credentials stay in provider-supported stores. Avoid registry entries that require executing unreviewed remote scripts.

## Security and privacy
Trust boundaries: UI↔IPC, app↔local filesystem/process, app↔provider, future remote host↔client. Tauri least-privilege capabilities, restrictive CSP, no untrusted remote content in privileged webview, validate all IPC input. Treat terminal output and agent-generated files as untrusted; disable unsafe terminal hyperlink/action integration by default. Redact logs; never serialize credentials into events. OS Keychain only when needed; no silent insecure fallback. Provider permissions and actual OS sandboxing determine effective access; prompt policies are not enforcement. Require approval before install/update or destructive Orkivo actions. Do not bypass native provider approvals. No telemetry upload by default.

## Future architecture (not implemented in MVP)
Host: authenticated device pairing, encrypted connection, scoped session access, explicit remote approval and revocation, reconnect, audit, quotas. Start with private Tailscale network for pilot, still authenticate application requests. Cloud: Go modular monolith, PostgreSQL, optional Redis, Nginx; tenant isolation and metadata-only sync, idempotency, retention, billing. Flow: bounded workflow steps, cancellation and human approval. Hub: signed/verified manifests, review, revocation, supply-chain threat model.

## Testing and observability
Unit: adapter args, lifecycle, path validation, migrations, usage deduplication. Integration: fake CLI fixtures, actual PTY resize/input/cancel, malformed data, extension rollback, IPC permission tests. Frontend: component tests and browser UI tests with mocked IPC; native end-to-end separately. Structured redacted logs with correlation IDs, local diagnostics opt-in export. No external service required in CI tests; paid-provider native UAT manual and explicitly recorded.
