# Architecture Decision Records

Create numbered ADRs as decisions are validated. Each ADR records context, decision, alternatives, consequences, status and date. Initial candidates: Tauri/Rust, local-first storage, provider adapter, PTY lifecycle, privacy and distribution. Proposed decisions in the architecture document are not proof of implementation feasibility.

[ADR 0013](0013-open-source-provider-profiles.md) records the current MIT, provider profile, and installed extension direction. [ADR 0010](0010-session-first-claude-accounts.md) records the Session-first decision. [ADR 0011](0011-accounts-via-external-cli.md) and [ADR 0012](0012-external-cli-gui.md) record an earlier external CLI integration, since removed.

[ADR 0014](0014-signed-desktop-updates.md) records the GitHub release check and signed AppImage update path.

[ADR 0017](0017-overview-account-usage.md) records the sources and platform scope for the Overview usage summary.
[ADR 0018](0018-ssh-spaces.md) adds SSH hosts under Spaces using the system `ssh` client; Orkivo stores no SSH credentials.
[ADR 0019](0019-dbhub-databases.md) gives agents database access through DBHub, read-only by default; the connection string stays in a private file.
[ADR 0020](0020-chats-through-provider-clis.md) adds Chats for everyday users through the Claude Code and Codex CLIs, replacing the API-key chat of ADR 0007.
[ADR 0021](0021-first-run-onboarding.md) adds first-run onboarding: detect or install Claude Code / Codex with their official installers, sign in through the CLI, pick a login and a first project.
[ADR 0022](0022-mcp-servers-in-settings.md) adds Settings → MCP: list each account's MCP servers and install one into several accounts through the provider CLI.
[ADR 0023](0023-system-notifications.md) adds system notifications while Orkivo is not the active window, for every notice that shows a toast.
[ADR 0024](0024-provider-engine.md) (accepted, implemented; Windows not yet validated) talks to `codex app-server` and Claude Code's control protocol directly, as T3 Code does; the plan is in [provider-engine.md](../provider-engine.md).
