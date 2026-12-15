// Typed IPC contract. Mirrors DTOs in src-tauri/src/lib.rs and crates/orkivo-core.
import { Channel, invoke } from "@tauri-apps/api/core";

export type ErrorCode =
  | "INVALID_INPUT"
  | "NOT_FOUND"
  | "CONFLICT"
  | "EXECUTABLE_UNTRUSTED"
  | "EXECUTABLE_CHANGED"
  | "INPUT_BUSY"
  | "NOT_RUNNING"
  | "STORAGE"
  | "IO"
  | "CREDENTIAL_STORE_UNAVAILABLE"
  | "BUSY"
  /** The CLI is older than Orkivo supports (docs/provider-engine.md §14): offer the update. */
  | "UNSUPPORTED";

export interface IpcError {
  code: ErrorCode;
  message: string;
}

export interface Workspace {
  id: string;
  name: string;
  rootPath: string | null;
  category: string | null;
  createdAt: string;
  updatedAt: string;
}

export type ProviderKind = "claudeCode" | "codex";
export type Support = "supported" | "unsupported" | "unknown";
export interface Capabilities {
  ptyLaunch: Support;
  structuredChat: Support;
  resume: Support;
  usage: Support;
  multipleProfiles: Support;
}
export type Detection =
  | { status: "found"; path: string; version: string | null }
  | { status: "missing" };
export interface ProviderStatus {
  kind: ProviderKind;
  detection: Detection;
  capabilities: Capabilities;
  /** The provider's own login folder (~/.claude, ~/.codex) when it exists; never read. */
  defaultHome?: string | null;
}

export interface ConnectionProfile {
  id: string;
  providerKind: ProviderKind;
  label: string;
  executablePath: string;
  /** Set when PATH now resolves elsewhere (e.g. after a provider update); re-confirm to switch. */
  pathNow?: string | null;
  createdAt: string;
  updatedAt: string;
}

/** A named provider login: Orkivo stores only its home folder (CLAUDE_CONFIG_DIR / CODEX_HOME) and, for Claude, a default model. */
export interface Account {
  id: string;
  providerKind: ProviderKind;
  name: string;
  configDir: string;
  model: string | null;
  isDefault: boolean;
}
/** A chat (ADR 0020): one provider CLI run per message, with the account's login. */
export interface ChatStep { kind: "read" | "edit" | "search" | "web" | "command" | "tool" | "compact"; label: string }
/** Claude only: where the time before a reply's first output went. */
export interface ChatWait { startMs: number; modelMs: number; mcp: string[]; retries: number; reason: string | null }
/** How much a chat's agent may do without asking (ADR 0024); Codex chats follow it. */
export type RuntimeMode = "approval-required" | "auto-accept-edits" | "auto" | "full-access";
/** Whether a login is signed in (no email: Orkivo shows only the kind of login and the plan). */
export interface AccountStatus { signedIn: boolean; kind: string | null; plan: string | null }
/** A command or task still running for a chat; `id` stops it. */
export type ChatTask = { id: string; label: string };
/** Tokens one reply used (Codex reports them). */
export interface TokenUsage { input: number; cachedInput: number; output: number; reasoning: number }
export interface ChatMsg { role: "user" | "assistant"; text: string; steps: ChatStep[]; error: string | null; attachments?: string[]; wait?: ChatWait; usage?: TokenUsage;
  /** Where the provider can revert or fork to (Codex turn id, Claude message uuid). */
  turnId?: string;
  /** The user stopped this reply: it ended early, nothing failed. */
  stopped?: boolean }
export interface CliChat {
  id: string;
  provider: ProviderKind;
  accountId: string | null;
  model: string;
  folder: string;
  title: string;
  session: string | null;
  /** Claude: the message the next start resumes at, after going back or a fork. */
  resumeAt?: string | null;
  /** Claude replies skip the account's MCP servers. */
  mcpOff?: boolean;
  /** Missing in chats saved before ADR 0024: "approval-required". */
  runtimeMode?: RuntimeMode;
  /** Reasoning effort; "" or missing = the model's default. */
  effort?: string;
  /** The AI plans and changes nothing until this is off. */
  plan?: boolean;
  updatedAt: number;
  messages: ChatMsg[];
}
export interface CliChatSummary { id: string; title: string; provider: ProviderKind; accountId: string | null; updatedAt: number }
export type CliChatEvent =
  | { kind: "text"; text: string }
  /** What the reply waits for; null = the model. */
  | { kind: "waiting"; text: string | null }
  | { kind: "step"; step: ChatStep }
  /** The AI asks to do something; answer with `chatPermission`. */
  | { kind: "permission"; id: string; tool: string; step: ChatStep; detail: string; questions?: AgentQuestion[] }
  /** A message sent with `chatSteer` reached the AI: the reply so far ends, the message follows, a new reply starts. */
  | { kind: "steer"; text: string };
/** An MCP server of the chat's running CLI and its state as the CLI names it. */
export interface McpServerStatus { name: string; status: string }
/** One question of Claude's AskUserQuestion tool. */
export interface AgentQuestion { question: string; header?: string; multiSelect?: boolean; options?: { label: string; description?: string }[] }
/** One provider login: an Orkivo account, or (accountId null) the provider's own default login. */
export interface Login {
  provider: ProviderKind;
  /** null = the provider's default login. */
  accountId: string | null;
}
export type DbhubTarget = Login;
/** One string per login, e.g. a map key or a select value. */
export const loginKey = (l: Login) => `${l.provider}/${l.accountId ?? ""}`;
/** The last part of a file or folder path, with either separator. */
export const baseName = (path: string) => path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;
export interface DbhubConnection {
  name: string;
  engine: string;
  readonly: boolean;
  targets: DbhubTarget[];
}
/** A connection from an export file; the password reads PASSWORD. */
/** How this copy of Orkivo is removed: its files, the Windows uninstaller, or instructions. */
export interface UninstallInfo {
  method: "remove" | "uninstaller" | "manual";
  detail: string;
}

export interface McpServer {
  name: string;
  transport: string;
  address: string;
  envKeys: string[];
  headerKeys: string[];
}

export interface McpAccount {
  target: DbhubTarget;
  servers: McpServer[];
  error: string | null;
}

export type McpSpec =
  | { type: "stdio"; command: string; args: string[]; env: [string, string][] }
  | { type: "http"; url: string; headers: [string, string][] };

export interface DbhubShared {
  name: string;
  dsn: string;
}
export interface DbhubOutcome {
  target: DbhubTarget;
  ok: boolean;
  message: string;
}
export interface ExtensionSupport {
  installed: Support;
  available: Support;
  details: Support;
  skills: Support;
}
export interface InstalledPlugin {
  id: string;
  version: string | null;
  scope: string | null;
  enabled: boolean;
  lastUpdated: string | null;
}
export interface Skill {
  name: string;
  description: string | null;
  source: "account" | "plugin" | "project";
  /** Plugin id or workspace name. */
  origin: string | null;
}
export interface Inventory {
  home: string;
  plugins: InstalledPlugin[];
  pluginsError: string | null;
  skills: Skill[];
}
export interface SkillPreview {
  name: string;
  description: string | null;
  files: number;
  bytes: number;
  skillMd: string;
}
export interface OpenedPackage {
  path: string;
  preview: {
    skills: { name: string; description: string | null; files: string[]; bytes: number; skillMd: string }[];
    plugins: { id: string; marketplaceSource: string | null }[];
  };
}
export type PluginAction = "install" | "uninstall" | "enable" | "disable" | "update";
export interface AvailablePlugin {
  id: string;
  name: string;
  description: string | null;
  marketplace: string | null;
  installCount: number | null;
}
export const PROVIDERS: { kind: ProviderKind; label: string; home: string }[] = [
  { kind: "claudeCode", label: "Claude Code", home: "~/.claude" },
  { kind: "codex", label: "Codex CLI", home: "~/.codex" },
];
/** An SSH host shown under Spaces; login and host keys are handled by the system `ssh`. */
export interface SshHost {
  id: string;
  name: string;
  destination: string;
  port: number | null;
}

/** A model offered by the provider itself (Codex `model/list`, Anthropic Models API). */
export interface ModelInfo {
  id: string;
  displayName: string;
  description: string | null;
  isDefault: boolean;
  /** Reasoning effort levels the model offers; empty when the CLI lists none. */
  efforts: { id: string; description: string | null }[];
  defaultEffort: string | null;
}

/** configDir selects the provider home, and model becomes --model when provided. */
export interface LaunchOptions {
  collectClaudeUsage?: boolean;
  accountId?: string;
  configDir?: string;
  model?: string;
  /** Absolute folder to start in instead of the workspace folder. */
  cwd?: string;
}

export type SessionState =
  | "CREATED"
  | "STARTING"
  | "RUNNING"
  | "STOPPING"
  | "EXITED"
  | "FAILED"
  | "INTERRUPTED";

export interface SessionLaunchInfo {
  workspaceFolder: string;
  profileLabel: string;
  accountName: string | null;
  configDir: string | null;
  model: string | null;
}

export interface SessionRecord {
  id: string;
  workspaceId: string;
  connectionProfileId: string;
  state: SessionState;
  startedAt: string;
  endedAt: string | null;
  exitCode: number | null;
  launch?: SessionLaunchInfo;
}

export type SessionEvent =
  | { kind: "state"; state: SessionState }
  | { kind: "exit"; state: SessionState; exitCode: number | null; signal: string | null };

/** A text file shown in the Files viewer. */
export interface TextPreview {
  path: string;
  name: string;
  size: number;
  sha256: string;
  content: string;
}

export const isIpcError = (e: unknown): e is IpcError =>
  typeof e === "object" && e !== null && "code" in e && "message" in e;

/** The confirmed CLI is gone or was replaced (e.g. after an update): confirm it again. */
export const needsReconfirm = (e: unknown) =>
  isIpcError(e) && (e.code === "EXECUTABLE_CHANGED" || e.code === "EXECUTABLE_UNTRUSTED");

export const errorMessage = (e: unknown) => (isIpcError(e) ? e.message : String(e));

/** The CLI is older than Orkivo supports: updating it (its official installer) fixes that. */
export const needsUpdate = (e: unknown) => isIpcError(e) && e.code === "UNSUPPORTED";

/** Each CLI's official installer (macOS and Linux), as orkivo_core::setup::installer runs it; shown before it runs. */
export const INSTALL_COMMAND: Record<ProviderKind, string> = {
  claudeCode: "curl -fsSL https://claude.ai/install.sh | bash",
  codex: "curl -fsSL https://chatgpt.com/codex/install.sh | sh",
};

/** Provider failures in plain language, each with one next step. */
/** Error text for people who do not use a terminal. */
export function friendlyError(e: unknown): string {
  if (!isIpcError(e)) return String(e);
  switch (e.code) {
    case "CREDENTIAL_STORE_UNAVAILABLE":
      return "Your computer's password store is not available, so the key cannot be saved or read. Unlock or set up the system keyring, then try again.";
    case "BUSY":
      return "A reply or session is still running. Wait for it, or press Stop.";
    default:
      return e.message;
  }
}

/** Output frames are `[seq: u64 LE][bytes]`; everything else is a JSON event. */
function sessionChannel(onOutput: (seq: number, data: Uint8Array) => void, onEvent: (e: SessionEvent) => void) {
  const ch = new Channel<ArrayBuffer | SessionEvent>();
  ch.onmessage = (m) => {
    if (m instanceof ArrayBuffer) {
      const view = new DataView(m);
      onOutput(Number(view.getBigUint64(0, true)), new Uint8Array(m, 8));
    } else {
      onEvent(m);
    }
  };
  return ch;
}

export type WorkspaceDirectory = {
  entries: { name: string; kind: "directory" | "link" | "file" }[];
  truncated: boolean;
};
export type WorkspaceChange = { path: string; status: string };

export type HostDevice = { id: string; name: string; canStop: boolean; createdAt: string };
export type HostStatus = { address: string | null; fingerprint: string | null; devices: HostDevice[] };
export type AuditEntry = {
  id: number;
  at: string;
  event: string;
  deviceId: string | null;
  deviceName: string | null;
  address: string | null;
  sessionId: string | null;
};
export type RemoteHost = { id: string; address: string; fingerprint: string; deviceId: string; createdAt: string };
export type RemoteSession = { id: string; workspace: string; provider: string; startedAt: string };
export type RemoteWatchEvent =
  | { kind: "lagged" }
  | { kind: "ended"; exitCode: number | null }
  | { kind: "stop"; ok: boolean; message: string | null };
export type PairingCode = { code: string; expiresInSecs: number };


export type AppRelease = { version: string; canInstall: boolean };

export interface CodexUsage {
  lifetimeTokens: number | null;
  dailyTokens: { startDate: string; tokens: number }[];
  limits: { usedPercent: number; windowDurationMins: number | null; resetsAt: number | null }[];
}

export interface UsageSnapshot {
  accountId: string;
  data: CodexUsage;
  observedAtMs: number;
  refreshFailed: boolean;
}

export const api = {
  codexUsage: (accountId: string) => invoke<void>("codex_usage", { accountId }),
  accountUsageSnapshots: () => invoke<UsageSnapshot[]>("account_usage_snapshots"),
  checkAppUpdate: () => invoke<AppRelease | null>("check_app_update"),
  openAppReleases: () => invoke<void>("open_app_releases"),
  uninstallInfo: () => invoke<UninstallInfo>("uninstall_info"),
  uninstallApp: (deleteData: boolean) => invoke<void>("uninstall_app", { deleteData }),
  installAppUpdate: (version: string) => invoke<void>("install_app_update", { version }),
  listWorkspaces: () => invoke<Workspace[]>("list_workspaces"),
  createWorkspace: (name: string, rootPath: string | null) =>
    invoke<Workspace>("create_workspace", { input: { name, rootPath, category: null } }),
  renameWorkspace: (id: string, name: string) => invoke<Workspace>("rename_workspace", { id, name }),
  deleteWorkspace: (id: string) => invoke<void>("delete_workspace", { id }),
  listAccounts: () => invoke<Account[]>("list_accounts"),
  dbhubList: () => invoke<DbhubConnection[]>("dbhub_list"),
  /** Commands that would run; they carry the config file path, never the DSN. */
  dbhubPreview: (name: string, targets: DbhubTarget[], removed?: DbhubTarget[]) => invoke<string[]>("dbhub_preview", { name, targets, removed: removed ?? null }),
  /** Always read-only. */
  dbhubAdd: (name: string, dsn: string, targets: DbhubTarget[]) =>
    invoke<DbhubOutcome[]>("dbhub_add", { name, dsn, targets }),
  /** Saved path, or null when the dialog was cancelled. Passwords are removed. */
  dbhubExport: (names: string[]) => invoke<string | null>("dbhub_export", { names }),
  dbhubOpenImport: () => invoke<DbhubShared[] | null>("dbhub_open_import"),
  dbhubSetTargets: (name: string, targets: DbhubTarget[]) =>
    invoke<DbhubOutcome[]>("dbhub_set_targets", { name, targets }),
  dbhubRemove: (name: string) => invoke<DbhubOutcome[]>("dbhub_remove", { name }),
  mcpInstalled: () => invoke<McpAccount[]>("mcp_installed"),
  mcpPreview: (name: string, spec: McpSpec, targets: DbhubTarget[]) => invoke<string[]>("mcp_preview", { name, spec, targets }),
  mcpInstall: (name: string, spec: McpSpec, targets: DbhubTarget[]) => invoke<DbhubOutcome[]>("mcp_install", { name, spec, targets }),
  mcpRemove: (name: string, target: DbhubTarget) => invoke<void>("mcp_remove", { name, target }),
  /** `configDir` null creates a new empty folder in Orkivo's data folder. */
  addAccount: (provider: ProviderKind, name: string, configDir: string | null) =>
    invoke<Account>("add_account", { provider, name, configDir }),
  // Read-only Skills/plugins; `accountId` null = the provider's own default login.
  extensionSupport: (provider: ProviderKind) => invoke<ExtensionSupport>("extension_support", { provider }),
  installedExtensions: (provider: ProviderKind, accountId: string | null) =>
    invoke<Inventory>("installed_extensions", { provider, accountId }),
  availablePlugins: (provider: ProviderKind, accountId: string | null) =>
    invoke<AvailablePlugin[]>("available_plugins", { provider, accountId }),
  /** Changes one plugin in one account (user scope). Install/enable need `approveCode`. */
  changePlugin: (provider: ProviderKind, accountId: string | null, action: PluginAction, pluginId: string, approveCode: boolean) =>
    invoke<string>("change_plugin", { provider, accountId, action, pluginId, approveCode }),
  /** Saves a share package (dialog); null if cancelled. */
  exportSharePackage: (provider: ProviderKind, accountId: string | null, skills: string[], plugins: string[]) =>
    invoke<string | null>("export_share_package", { provider, accountId, skills, plugins }),
  /** Picks a package and returns its contents for review; null if cancelled. */
  openSharePackage: () => invoke<OpenedPackage | null>("open_share_package"),
  importSharePackage: (provider: ProviderKind, accountId: string | null, path: string, skills: string[], plugins: string[], approveCode: boolean) =>
    invoke<string>("import_share_package", { provider, accountId, path, skills, plugins, approveCode }),
  previewSkill: (sourceDir: string) => invoke<SkillPreview>("preview_skill", { sourceDir }),
  /** Copies a skill folder into one account; refuses if the account already has a skill with that name. */
  installSkill: (provider: ProviderKind, accountId: string | null, sourceDir: string) =>
    invoke<string>("install_skill", { provider, accountId, sourceDir }),
  pluginDetails: (provider: ProviderKind, accountId: string | null, pluginId: string) =>
    invoke<string>("plugin_details", { provider, accountId, pluginId }),
  removeAccount: (id: string) => invoke<void>("remove_account", { id }),
  setDefaultAccount: (id: string) => invoke<void>("set_default_account", { id }),
  listModels: (provider: ProviderKind, accountId: string | null) =>
    invoke<ModelInfo[]>("list_models", { provider, accountId }),
  setAccountModel: (id: string, model: string | null) => invoke<Account>("set_account_model", { id, model }),
  listProviders: () => invoke<ProviderStatus[]>("list_providers"),
  listConnectionProfiles: () => invoke<ConnectionProfile[]>("list_connection_profiles"),
  confirmExecutable: (kind: ProviderKind) => invoke<ConnectionProfile>("confirm_executable", { kind }),
  /** Runs the official installer (ADR 0021); its output lines stream to `onLine`. Resolves with fresh detection. */
  installProvider: (kind: ProviderKind, onLine: (line: string) => void) => {
    const ch = new Channel<string>();
    ch.onmessage = onLine;
    return invoke<ProviderStatus>("install_provider", { kind, onLine: ch });
  },
  /** Runs the confirmed CLI's own sign-in for an account (null = the provider's default login); resolves when it succeeds. */
  providerLogin: (kind: ProviderKind, accountId: string | null, onLine: (line: string) => void) => {
    const ch = new Channel<string>();
    ch.onmessage = onLine;
    return invoke<void>("provider_login", { kind, accountId, onLine: ch });
  },
  providerLoginInput: (kind: ProviderKind, text: string) => invoke<void>("provider_login_input", { kind, text }),
  /** A Codex login's sign-in state from its app-server; `accountId` null = Codex's own login. */
  accountStatus: (accountId: string | null) => invoke<AccountStatus>("account_status", { accountId }),
  /** Opens a provider sign-in link (https, provider site only) in the default browser. */
  openLink: (url: string) => invoke<void>("open_link", { url }),
  openSignInPage: (url: string) => invoke<void>("open_sign_in_page", { url }),
  /** Stops the install or sign-in running for `kind`. */
  setupCancel: (kind: ProviderKind) => invoke<void>("setup_cancel", { kind }),
  startSession: (
    workspaceId: string,
    profileId: string,
    rows: number,
    cols: number,
    onOutput: (seq: number, data: Uint8Array) => void,
    onEvent: (e: SessionEvent) => void,
    launch?: LaunchOptions,
  ) =>
    invoke<SessionRecord>("start_session", {
      workspaceId,
      profileId,
      launch: launch ?? null,
      rows,
      cols,
      onEvent: sessionChannel(onOutput, onEvent),
    }),
  /** Re-attaches to a live session; returns the ack offset and the bounded scrollback. */
  attachSession: async (
    id: string,
    onOutput: (seq: number, data: Uint8Array) => void,
    onEvent: (e: SessionEvent) => void,
  ) => {
    const buf = await invoke<ArrayBuffer>("attach_session", { id, onEvent: sessionChannel(onOutput, onEvent) });
    return { sent: Number(new DataView(buf).getBigUint64(0, true)), scrollback: new Uint8Array(buf, 8) };
  },
  /** Starts a plain shell for a split pane in `cwd` (or the workspace folder); returns its session id. */
  startShell: (
    workspaceId: string,
    cwd: string | null,
    rows: number,
    cols: number,
    onOutput: (seq: number, data: Uint8Array) => void,
    onEvent: (e: SessionEvent) => void,
    hostId: string | null = null,
  ) => invoke<string>("start_shell", { workspaceId, cwd, hostId, rows, cols, onEvent: sessionChannel(onOutput, onEvent) }),
  listSshHosts: () => invoke<SshHost[]>("list_ssh_hosts"),
  addSshHost: (name: string, destination: string, port: number | null) =>
    invoke<SshHost>("add_ssh_host", { name, destination, port }),
  removeSshHost: (id: string) => invoke<void>("remove_ssh_host", { id }),
  stopOrphanShells: (keep: string[]) => invoke<number>("stop_orphan_shells", { keep }),
  sessionBranch: (id: string) => invoke<string | null>("session_branch", { id }),
  sessionCwd: (id: string) => invoke<string>("session_cwd", { id }),
  /** Types `cd` into a shell pane; returns the folder (must exist). */
  sessionCd: (id: string, dir: string) => invoke<string>("session_cd", { id, dir }),
  /** Folder names inside an absolute folder. */
  listSubfolders: (dir: string) => invoke<string[]>("list_subfolders", { dir }),
  workspaceBranch: (workspaceId: string) => invoke<string | null>("workspace_branch", { workspaceId }),
  writeSessionInput: (id: string, data: string) => invoke<void>("write_session_input", { id, data }),
  resizeSession: (id: string, rows: number, cols: number) =>
    invoke<void>("resize_session", { id, rows, cols }),
  ackSessionOutput: (id: string, total: number) => invoke<void>("ack_session_output", { id, total }),
  stopSession: (id: string) => invoke<void>("stop_session", { id }),
  pickFolder: () => invoke<string | null>("pick_folder"),
  chatList: () => invoke<CliChatSummary[]>("chat_list"),
  chatGet: (id: string) => invoke<CliChat>("chat_get", { id }),
  /** `folder` null: a private empty folder for this chat. */
  /** Creates the chat with its settings in one step: if one fails, no chat is left behind. */
  /** The chat's tab closed; the chat and what it left running are kept. */
  chatClose: (id: string) => invoke<null>("chat_close", { id }),
  chatCreate: (provider: ProviderKind, accountId: string | null, model: string, folder: string | null, settings: { effort?: string; mcpOff?: boolean } = {}) =>
    invoke<CliChat>("chat_create", { provider, accountId, model, folder, effort: settings.effort ?? null, mcpOff: settings.mcpOff ?? null }),
  /** Resolves with the saved chat once the reply ends (also when it failed or was stopped). */
  /** `attachments`: absolute file paths, copied into the chat's private folder. */
  chatSend: (id: string, text: string, attachments: string[], onEvent: (e: CliChatEvent) => void) => {
    const ch = new Channel<CliChatEvent>();
    ch.onmessage = onEvent;
    return invoke<CliChat>("chat_send", { id, text, attachments, onEvent: ch });
  },
  chatPickFiles: () => invoke<string[]>("chat_pick_files"),
  /** Skills a chat of this account can invoke; `folder` adds Claude Code's project Skills there. */
  chatSkills: (provider: ProviderKind, accountId: string | null, folder: string | null) =>
    invoke<Skill[]>("chat_skills", { provider, accountId, folder }),
  /** Files in `folder` whose path contains `query`, relative to it (at most 50). */
  chatFiles: (folder: string, query: string) => invoke<string[]>("chat_files", { folder, query }),
  /** `answers` (question → answer) replies to AskUserQuestion. */
  chatPermission: (id: string, allow: boolean, answers?: Record<string, string>) => invoke<void>("chat_permission", { id, allow, answers: answers ?? null }),
  chatStop: (id: string) => invoke<void>("chat_stop", { id }),
  /** Sends a message to the chat's running reply. */
  chatSteer: (id: string, text: string) => invoke<void>("chat_steer", { id, text }),
  /** Compacts the conversation in the provider, streamed like a reply. */
  chatCompact: (id: string, onEvent: (e: CliChatEvent) => void) => {
    const ch = new Channel<CliChatEvent>();
    ch.onmessage = onEvent;
    return invoke<CliChat>("chat_compact", { id, onEvent: ch });
  },
  /** Goes back to reply `index`; `filesRestored` (Claude) says whether its file changes were undone. */
  chatRevert: (id: string, index: number) => invoke<{ chat: CliChat; filesRestored: boolean | null }>("chat_revert", { id, index }),
  /** A new chat continuing from reply `index`. */
  chatFork: (id: string, index: number) => invoke<CliChat>("chat_fork", { id, index }),
  chatRename: (id: string, title: string) => invoke<CliChat>("chat_rename", { id, title }),
  /** null while no CLI runs for the chat. */
  chatMcpStatus: (id: string) => invoke<McpServerStatus[] | null>("chat_mcp_status", { id }),
  chatMcpReconnect: (id: string, name: string) => invoke<void>("chat_mcp_reconnect", { id, name }),
  /** Preview URL of a page, image or PDF in a chat's folder (relative, or absolute inside it). */
  chatFilePreview: (id: string, path: string) => invoke<string>("chat_file_preview", { id, path }),
  /** The chat folder's CLAUDE.md / AGENTS.md: instructions every chat in that folder reads. */
  chatMemoryGet: (id: string) => invoke<{ file: string; content: string }>("chat_memory_get", { id }),
  /** `read`: the file and text the editor showed; refused if either changed since. */
  chatMemorySet: (id: string, read: { file: string; content: string }, content: string) =>
    invoke<{ file: string; content: string }>("chat_memory_set", { id, read, content }),
  /** Another account or provider for the chat; the conversation restarts there with a recap. */
  chatSetAccount: (id: string, provider: ProviderKind, accountId: string | null) =>
    invoke<CliChat>("chat_set_account", { id, provider, accountId }),
  chatSetModel: (id: string, model: string) => invoke<CliChat>("chat_set_model", { id, model }),
  chatSetEffort: (id: string, effort: string) => invoke<CliChat>("chat_set_effort", { id, effort }),
  chatSetPlan: (id: string, plan: boolean) => invoke<CliChat>("chat_set_plan", { id, plan }),
  /** `confirm` must be true for "full-access", after the user confirmed it. */
  chatSetMode: (id: string, mode: RuntimeMode, confirm = false) => invoke<CliChat>("chat_set_mode", { id, mode, confirm }),
  /** A system notification, only while Orkivo is not the active window; true when it was shown. */
  notifyAway: (title: string, body: string, target: string | null) =>
    invoke<boolean>("notify_away", { title, body, target }).catch(() => false),
  chatSetMcpOff: (id: string, off: boolean) => invoke<CliChat>("chat_set_mcp_off", { id, off }),
  /** Background terminals (Codex) or tasks (Claude) the chat's AI left running. */
  chatTasks: (id: string) => invoke<ChatTask[]>("chat_tasks", { id }),
  /** Stops one task, or all of the chat's tasks when `taskId` is omitted. */
  chatTaskStop: (id: string, taskId?: string) => invoke<void>("chat_task_stop", { id, taskId: taskId ?? null }),
  chatDelete: (id: string) => invoke<void>("chat_delete", { id }),
  // `sessionId`: inspect that pane's current folder instead of the workspace folder.
  /** Opens a workspace file (office, audio, video, HTML) in its default app, or reveals it in the file manager. */
  openExternally: (workspaceId: string, path: string, reveal: boolean, sessionId?: string) =>
    invoke<void>("open_externally", { workspaceId, path, reveal, ...(sessionId ? { sessionId } : {}) }),
  /** URL serving an .html file and its folder's assets for the sandboxed in-app preview. */
  listArchiveEntries: (workspaceId: string, path: string, sessionId?: string) =>
    invoke<{ entries: { name: string; size: number; compressedSize: number; dir: boolean }[]; total: number }>(
      "list_archive_entries", { workspaceId, path, ...(sessionId ? { sessionId } : {}) }),
  openFilePreview: (workspaceId: string, path: string, sessionId?: string) =>
    invoke<string>("open_file_preview", { workspaceId, path, ...(sessionId ? { sessionId } : {}) }),
  createWorkspaceEntry: (workspaceId: string, parent: string, name: string, directory: boolean, sessionId?: string) =>
    invoke<string>("create_workspace_entry", { workspaceId, parent, name, directory, ...(sessionId ? { sessionId } : {}) }),
  deleteWorkspaceEntry: (workspaceId: string, path: string, sessionId?: string) =>
    invoke<void>("delete_workspace_entry", { workspaceId, path, ...(sessionId ? { sessionId } : {}) }),
  copyWorkspaceEntry: (from: { workspaceId: string; sessionId?: string; path: string }, workspaceId: string, parent: string, sessionId?: string) =>
    invoke<string>("copy_workspace_entry", {
      fromWorkspaceId: from.workspaceId, fromPath: from.path, ...(from.sessionId ? { fromSessionId: from.sessionId } : {}),
      workspaceId, parent, ...(sessionId ? { sessionId } : {}),
    }),
  listWorkspaceFiles: (workspaceId: string, path: string, sessionId?: string) =>
    invoke<WorkspaceDirectory>("list_workspace_files", { workspaceId, path, ...(sessionId ? { sessionId } : {}) }),
  workspaceHasGit: (workspaceId: string, sessionId?: string) =>
    invoke<boolean>("workspace_has_git", { workspaceId, ...(sessionId ? { sessionId } : {}) }),
  previewWorkspaceAttachment: (workspaceId: string, path: string, sessionId?: string) =>
    invoke<TextPreview>("preview_workspace_attachment", { workspaceId, path, ...(sessionId ? { sessionId } : {}) }),
  listWorkspaceChanges: (workspaceId: string, sessionId?: string) =>
    invoke<WorkspaceChange[] | null>("list_workspace_changes", { workspaceId, ...(sessionId ? { sessionId } : {}) }),
  workspaceChangeDiff: (workspaceId: string, path: string, sessionId?: string) =>
    invoke<string>("workspace_change_diff", { workspaceId, path, ...(sessionId ? { sessionId } : {}) }),
  listSessions: () => invoke<SessionRecord[]>("list_sessions"),
  dataFolder: () => invoke<string>("data_folder"),
  /** `confirm` must be the word DELETE. */
  deleteAllData: (confirm: string) => invoke<void>("delete_all_data", { confirm }),
  hostStatus: () => invoke<HostStatus>("host_status"),
  /** `address` is one address of this machine and a port, e.g. its Tailscale IP. */
  hostStart: (address: string) => invoke<HostStatus>("host_start", { address }),
  hostStop: () => invoke<void>("host_stop"),
  hostPairingCode: (canStop: boolean) => invoke<PairingCode>("host_pairing_code", { canStop }),
  hostRevoke: (id: string) => invoke<void>("host_revoke", { id }),
  /** Newest first. */
  hostAudit: () => invoke<AuditEntry[]>("host_audit"),
  /** Lets paired devices watch a running session; false ends their views at once. */
  setSessionShared: (id: string, shared: boolean) => invoke<void>("set_session_shared", { id, shared }),
  sharedSessions: () => invoke<string[]>("shared_sessions"),
  /** Client side: pairs with another computer's Host using the code and fingerprint shown there. */
  remotePair: (address: string, fingerprint: string, code: string, name: string) =>
    invoke<RemoteHost>("remote_pair", { address, fingerprint, code, name }),
  remoteHosts: () => invoke<RemoteHost[]>("remote_hosts"),
  remoteForget: (id: string) => invoke<void>("remote_forget", { id }),
  remoteSessions: (id: string) => invoke<RemoteSession[]>("remote_sessions", { id }),
  /** Read-only stream: raw output bytes, plus `lagged` and `ended` events. */
  remoteWatch: (id: string, session: string, onOutput: (data: Uint8Array) => void, onEvent: (e: RemoteWatchEvent) => void) => {
    const ch = new Channel<ArrayBuffer | RemoteWatchEvent>();
    ch.onmessage = (m) => (m instanceof ArrayBuffer ? onOutput(new Uint8Array(m)) : onEvent(m));
    return invoke<void>("remote_watch", { id, session, onEvent: ch });
  },
  remoteUnwatch: () => invoke<void>("remote_unwatch"),
  /** Asks the Host to stop the watched session; the answer arrives as a `stop` event. */
  remoteStop: () => invoke<void>("remote_stop"),
};
