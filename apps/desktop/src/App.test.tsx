import { StrictMode } from "react";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import App from "./App";
import type { ConnectionProfile, LaunchOptions, SessionRecord, UsageSnapshot, Workspace } from "./ipc";

// xterm needs a real browser; a fake records what the UI writes to the terminal.
const written: string[] = [];
let fittedRows = 24;
const terminalInputs = new Map<Element, (data: string) => void>();
vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    rows = 24;
    cols = 80;
    loadAddon(addon: { activate(terminal: { rows: number }): void }) { addon.activate(this); }
    host?: Element;
    open(host: Element) { this.host = host; }
    resize() {}
    lines: string[] = [];
    buffer = { active: {
      baseY: 0,
      getLine: (row: number) => {
        const line = this.lines[row];
        return line === undefined ? undefined : { translateToString: () => line };
      },
    } };
    write(d: string | Uint8Array, cb?: () => void) {
      const text = typeof d === "string" ? d : new TextDecoder().decode(d);
      this.lines = text.split("\n");
      written.push(text);
      cb?.();
    }
    reset() {}
    focus() {}
    dispose() {}
    onData = (handler: (data: string) => void) => {
      const host = this.host!;
      terminalInputs.set(host, handler);
      return { dispose: () => terminalInputs.delete(host) };
    };
    onResize = () => ({ dispose() {} });
  },
}));
vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class {
    activate(terminal: { rows: number }) { this.terminal = terminal; }
    terminal?: { rows: number };
    fit() { if (this.terminal) this.terminal.rows = fittedRows; }
  },
}));

let workspaces: Workspace[];
let profiles: ConnectionProfile[];
const caps = { ptyLaunch: "supported", structuredChat: "unknown", resume: "unknown", usage: "unknown", multipleProfiles: "unknown" };
let calls: { cmd: string; args: unknown }[];
let sessions: SessionRecord[];
let startError: unknown;
let appRelease: { version: string; canInstall: boolean } | null;
let updateError: unknown;
let usageSnapshots: UsageSnapshot[];
let usageError: unknown;
let chatTasks: { id: string; label: string }[];
let codexSignedIn = false;
// The running reply's events, for a message sent to it (chat_steer).
let steerTo: ((e: unknown) => void) | null = null;
const profile = { id: "p1", providerKind: "claudeCode", label: "Claude Code", executablePath: "/real/claude", createdAt: "", updatedAt: "" } as ConnectionProfile;
const folderWs = { id: "w1", name: "Repo", rootPath: "/src/repo", category: null, createdAt: "", updatedAt: "" };
const rec = (id: string, state: SessionRecord["state"], exitCode: number | null = null): SessionRecord => ({
  id, workspaceId: "w1", connectionProfileId: "p1", state, startedAt: "2026-12-06T10:00:00.000Z", endedAt: null, exitCode,
});

/** Accounts, Plugins and Skills are tabs inside Settings. */
async function openSettings(tab: "Accounts" | "Plugins" | "Skills" | "General") {
  await userEvent.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Settings" }));
  await userEvent.click(screen.getByRole("tab", { name: tab }));
}

let dbhubConnections: unknown[] = [];
let documentsDir: string | null = null;
let mockConfirmError: unknown = null;
let accounts: unknown[] = [];
let sshHosts: { id: string; name: string; destination: string; port: number | null }[] = [];
// The confirmed CLI is gone (e.g. removed by its updater) until it is confirmed again.
let cliGone = false;
let cliOld = false;
// Holds `chat_skills` until released; `chat_permission` fails this many times first.
let skillsGate: Promise<void> | null = null;
let permissionFailures = 0;
let permissionsRefused = 0;
// The Codex sign-in waits for the browser until the test ends.
let codexSignInWaits = false;
const cliGoneError = { code: "EXECUTABLE_UNTRUSTED", message: "/old/claude: cannot be resolved" };

beforeEach(() => {
  documentsDir = null;
  chatTasks = [];
  codexSignedIn = false;
  sessionStorage.clear();
  localStorage.setItem("orkivo.mode", "developer");
  localStorage.setItem("orkivo.onboarding", "done");
  mockConfirmError = null;
  accounts = [
    { id: "a1", providerKind: "claudeCode", name: "work", configDir: "/home/u/claude-work", model: "opus", isDefault: true },
    { id: "a2", providerKind: "claudeCode", name: "home", configDir: "/home/u/claude-home", model: null, isDefault: false },
    { id: "c1", providerKind: "codex", name: "cx", configDir: "/home/u/codex-cx", model: null, isDefault: true },
  ];
  sshHosts = [];
  cliGone = false;
  cliOld = false;
  skillsGate = null;
  permissionFailures = 0;
  permissionsRefused = 0;
  codexSignInWaits = false;
  workspaces = [];
  profiles = [];
  calls = [];
  dbhubConnections = [];
  sessions = [];
  startError = null;
  appRelease = null;
  updateError = null;
  usageSnapshots = [];
  usageError = null;
  written.length = 0;
  fittedRows = 24;
  mockIPC((cmd, args) => {
    calls.push({ cmd, args });
    switch (cmd) {
      case "plugin:app|version":
        return "0.0.1";
      case "account_usage_snapshots":
        return usageSnapshots;
      case "codex_usage": {
        const { accountId } = args as { accountId: string };
        if (usageError) {
          usageSnapshots = usageSnapshots.map((row) => row.accountId === accountId
            ? { ...row, refreshFailed: true } : row);
          throw usageError;
        }
        usageSnapshots = [{
          accountId,
          observedAtMs: Date.now(),
          refreshFailed: false,
          data: {
            lifetimeTokens: 12345,
            dailyTokens: [{ startDate: "2026-12-06", tokens: 300 }],
            limits: [{ usedPercent: 23, windowDurationMins: 300, resetsAt: 2_000_000_000 }],
          },
        }];
        return null;
      }
      case "check_app_update":
        if (updateError) throw updateError;
        return appRelease;
      case "install_app_update":
      case "open_app_releases":
        return null;
      case "uninstall_info":
        return { method: "remove", detail: "/home/u/.local/bin/orkivo" };
      case "uninstall_app":
      case "delete_all_data":
        return null;
      case "list_providers":
        return [
          { kind: "claudeCode", detection: { status: "found", path: "/bin/claude", version: "1.0.0" }, capabilities: caps },
          { kind: "codex", detection: { status: "missing" }, capabilities: caps },
        ];
      case "list_connection_profiles":
        return profiles;
      case "host_status":
        return { address: null, fingerprint: null, devices: [] };
      case "host_audit":
      case "remote_hosts":
      case "shared_sessions":
        return [];
      case "install_provider":
        cliOld = false;
        (args as { onLine: { onmessage: (l: string) => void } }).onLine.onmessage("Installing the latest version");
        return { kind: "claudeCode", detection: { status: "found" } };
      case "confirm_executable":
        if (mockConfirmError) throw mockConfirmError;
        cliGone = false;
        profiles = [profile];
        return profile;
      case "list_workspace_files":
        return {
          entries: (args as { path: string }).path
            ? [{ name: "note.md", kind: "file" }, { name: "page.html", kind: "file" }, { name: "logo.png", kind: "file" }, { name: "pack.zip", kind: "file" }, { name: "song.mp3", kind: "file" }, { name: "clip.mp4", kind: "file" }, { name: "data.xlsx", kind: "file" }, { name: "src.tar.gz", kind: "file" }, { name: "deck.pptx", kind: "file" }]
            : [{ name: "docs", kind: "directory" }],
          truncated: false,
        };
      case "list_workspace_changes":
        return [{ path: "docs/note.md", status: " M" }];
      case "session_cwd":
        return "/repo/sub";
      case "list_subfolders":
        return ["src", "docs"];
      case "session_cd":
        return (args as { dir: string }).dir;
      case "start_shell":
        return `shell-${calls.filter((c) => c.cmd === "start_shell").length}`;
      case "workspace_branch":
        return "main";
      case "session_branch":
        return (args as { id: string }).id.startsWith("shell-") ? "feature" : "main";
      case "workspace_change_diff":
        return "-old\n+new";
      case "preview_workspace_attachment":
        if ((args as { path: string }).path.endsWith(".html"))
          return { path: "x", name: "page.html", size: 40, sha256: "", content: "<h1>Hi</h1><script>alert(1)</script>" };
        return { path: "x", name: "note.md", size: 12, sha256: "", content: "# Note\nhello" };
      case "list_sessions":
        return sessions;
      case "attach_session": {
        const buf = new Uint8Array(8 + 5);
        new DataView(buf.buffer).setBigUint64(0, 100n, true);
        buf.set(new TextEncoder().encode("hello"), 8);
        return buf.buffer;
      }
      case "start_session": {
        if (startError) throw startError;
        const { workspaceId, profileId, launch } = args as { workspaceId: string; profileId: string; launch: LaunchOptions };
        fittedRows = 20;
        return {
          ...rec("s9", "RUNNING"),
          workspaceId,
          connectionProfileId: profileId,
          launch: {
            workspaceFolder: workspaces.find((w) => w.id === workspaceId)?.rootPath,
            profileLabel: profiles.find((p) => p.id === profileId)?.label,
            accountName: launch.accountId === "a1" ? "work" : launch.accountId === "c1" ? "cx" : null,
            configDir: launch.configDir || null,
            model: launch.model || null,
          },
        };
      }
      case "rename_workspace": {
        const { id, name } = args as { id: string; name: string };
        workspaces = workspaces.map((w) => (w.id === id ? { ...w, name } : w));
        return null;
      }
      case "delete_workspace":
        workspaces = workspaces.filter((w) => w.id !== (args as { id: string }).id);
        return null;
      case "list_workspaces":
        return workspaces;
      case "create_workspace": {
        const { input } = args as { input: { name: string; rootPath: string | null } };
        if (input.rootPath !== null && !input.rootPath.startsWith("/")) throw { code: "INVALID_INPUT", message: "root path must be absolute" };
        workspaces.push({ id: String(workspaces.length + 1), name: input.name, rootPath: input.rootPath, category: null, createdAt: "", updatedAt: "" });
        return workspaces.at(-1);
      }
      case "has_api_key":
        return calls.some((c) => c.cmd === "set_api_key");
      case "set_api_key":
      case "check_api_key":
        return null;
      case "list_profiles":
        return [];
      case "list_conversations":
        return [];
      case "list_accounts":
        return accounts;
      case "extension_support": {
        const s = (args as { provider: string }).provider === "claudeCode" ? "supported" : "unknown";
        return { installed: s, available: s, details: s, skills: "supported" };
      }
      case "installed_extensions": {
        // Only account a1 ("work") has the lint plugin; a2 and the login have nothing.
        const work = (args as { accountId: string | null }).accountId === "a1";
        return {
          home: "/home/u/claude-work",
          plugins: work ? [{ id: "lint@market", version: "1.0.0", scope: "user", enabled: false, lastUpdated: null }] : [],
          pluginsError: null,
          skills: [
            { name: "grill-me", description: "Ask", source: "account", origin: null },
            { name: "review", description: null, source: "plugin", origin: "lint@market" },
          ],
        };
      }
      case "pick_folder":
        return "/home/u/skills/tidy";
      case "preview_skill":
        return { name: "tidy", description: "Tidies code", files: 2, bytes: 2048, skillMd: "---\nname: tidy\n---" };
      case "install_skill":
        return "tidy";
      case "available_plugins":
        return [
          { id: "lint@market", name: "lint", description: "Lints", marketplace: "market", installCount: 9 },
          { id: "docs@market", name: "docs", description: "Writes docs", marketplace: "market", installCount: 3 },
        ];
      case "open_share_package":
        return { path: "/tmp/shared.zip", preview: {
          skills: [{ name: "tidy", description: "Tidies", files: ["SKILL.md"], bytes: 20, skillMd: "---\nname: tidy\n---" }],
          plugins: [{ id: "docs@market", marketplaceSource: "o/market" }],
        } };
      case "import_share_package":
        return "skill tidy: installed\nplugin docs@market: installed";
      case "export_share_package":
        return "/tmp/out.zip";
      case "change_plugin":
        return '{"ok":true}';
      case "plugin_details":
        return "Component inventory\n  Hooks (1)";
      case "add_account": {
        const { provider, name, configDir } = args as { provider: string; name: string; configDir: string | null };
        return { id: "new1", providerKind: provider, name, configDir: configDir ?? `/data/${name}`, model: null, isDefault: false };
      }
      case "account_status":
        return { signedIn: codexSignedIn, kind: codexSignedIn ? "chatgpt" : null, plan: codexSignedIn ? "plus" : null };
      case "provider_login": {
        // Codex signs in through its app-server: Orkivo opens the page, Codex reports the end.
        if ((args as { kind: string }).kind === "codex") {
          (args as { onLine: { onmessage: (line: string) => void } }).onLine.onmessage("Sign in in your browser: https://auth.openai.com/oauth/authorize?state=t");
          if (codexSignInWaits) return new Promise(() => {});
          return new Promise((resolve) => setTimeout(() => { codexSignedIn = true; resolve(null); }, 300));
        }
        // The CLI prints its sign-in link, then finishes once the browser page was opened.
        (args as { onLine: { onmessage: (line: string) => void } }).onLine.onmessage("Opening https://claude.ai/oauth/authorize?state=t in your browser");
        return new Promise((resolve) => {
          const timer = setInterval(() => {
            if (!calls.some((c) => c.cmd === "open_sign_in_page")) return;
            clearInterval(timer);
            resolve(null);
          }, 10);
        });
      }
      case "open_sign_in_page":
        return null;
      case "remove_account":
      case "list_ssh_hosts":
        return sshHosts;
      case "create_workspace_entry": {
        const a = args as { parent: string; name: string };
        return a.parent ? `${a.parent}/${a.name}` : a.name;
      }
      case "delete_workspace_entry":
        return null;
      case "copy_workspace_entry":
        return "docs copy";
      case "open_externally":
        return null;
      case "list_archive_entries":
        return { entries: [{ name: "src/", size: 0, compressedSize: 0, dir: true }, { name: "src/main.rs", size: 42, compressedSize: 30, dir: false }], total: 2 };
      case "open_file_preview":
        return `orkivo-preview://localhost/t0k3n/${(args as { path: string }).path}`;
      case "chat_list":
        return [];
      case "chat_create":
        return { id: "c1", provider: (args as { provider: string }).provider, accountId: (args as { accountId: string | null }).accountId, model: "", folder: "/data/chats/files/c1", title: "New chat", session: null, updatedAt: 1, messages: [] };
      case "chat_get":
        return { id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "New chat", session: null, updatedAt: 1, messages: [] };
      case "plugin:path|resolve_directory":
        return documentsDir;
      case "chat_memory_get":
        return { file: "/home/u/skills/tidy/CLAUDE.md", content: "" };
      case "chat_memory_set":
        return { file: "/home/u/skills/tidy/CLAUDE.md", content: (args as { content: string }).content };
      case "chat_set_account":
        return { id: "c1", provider: (args as { provider: string }).provider, accountId: (args as { accountId: string | null }).accountId, model: "", folder: "/home/u/skills/tidy", title: "What is the budget?", session: null, updatedAt: 4, messages: [] };
      case "chat_set_model":
        return { id: "c1", provider: "claudeCode", accountId: null, model: (args as { model: string }).model, folder: "/data/chats/files/c1", title: "What is the budget?", session: "s1", updatedAt: 3, messages: [] };
      case "chat_set_effort":
        return { id: "c1", provider: "codex", accountId: null, model: "", effort: (args as { effort: string }).effort, folder: "/home/u/skills/tidy", title: "What is the budget?", session: null, updatedAt: 5, messages: [] };
      case "chat_set_plan":
        return { id: "c1", provider: "codex", accountId: null, model: "", plan: (args as { plan: boolean }).plan, folder: "/home/u/skills/tidy", title: "What is the budget?", session: null, updatedAt: 5, messages: [] };
      case "chat_set_mode":
        return { id: "c1", provider: "codex", accountId: null, model: "", runtimeMode: (args as { mode: string }).mode, folder: "/home/u/skills/tidy", title: "What is the budget?", session: null, updatedAt: 5, messages: [] };
      case "chat_tasks":
        return chatTasks;
      case "chat_task_stop":
        chatTasks = chatTasks.filter((t) => (args as { taskId: string | null }).taskId !== null && t.id !== (args as { taskId: string }).taskId);
        return null;
      case "chat_set_mcp_off":
        return { id: "c1", provider: "claudeCode", accountId: null, model: "", mcpOff: (args as { off: boolean }).off, folder: "/data/chats/files/c1", title: "What is the budget?", session: "s1", updatedAt: 3, messages: [] };
      case "open_link":
        return null;
      case "notify_away":
        return !document.hasFocus();
      case "chat_pick_files":
        return ["/home/u/notes.txt"];
      case "chat_skills": {
        const skills = [{ name: "tidy", description: "Tidy the folder", source: "plugin", origin: "tidy@market" }, { name: "compact", description: "A skill named like a command", source: "account", origin: null }];
        return skillsGate ? skillsGate.then(() => skills) : skills;
      }
      case "chat_permission":
        if (permissionFailures > 0) {
          permissionFailures -= 1;
          permissionsRefused += 1;
          throw { code: "INVALID_INPUT", message: "The answer is too long." };
        }
        return null;
      case "chat_files":
        return ["src/App.tsx", "docs/my notes.md"];
      case "chat_steer":
        steerTo?.({ kind: "steer", text: (args as { text: string }).text });
        return null;
      case "chat_revert":
        return { chat: { id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t", session: "s1", resumeAt: "a1", updatedAt: 4,
          messages: [{ role: "user", text: "count", steps: [], error: null, turnId: "u1" }, { role: "assistant", text: "1 2", steps: [], error: null, turnId: "a1" }] }, filesRestored: false };
      case "chat_fork":
        return { id: "c2", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t (fork)", session: "s1", resumeAt: "a1", updatedAt: 4, messages: [] };
      case "chat_compact":
        return { id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t", session: "s1", updatedAt: 5,
          messages: [{ role: "assistant", text: "", steps: [{ kind: "compact", label: "Compacted the conversation" }], error: null }] };
      case "chat_mcp_status":
        return [{ name: "docs", status: "connected" }, { name: "db", status: "failed" }];
      case "chat_mcp_reconnect":
        return null;
      case "chat_rename":
        return { id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: (args as { title: string }).title, session: "s1", updatedAt: 6, messages: [] };
      case "chat_send": {
        if (cliGone) throw cliGoneError;
        const { text, onEvent } = args as { text: string; onEvent: { onmessage: (e: unknown) => void } };
        if (text.startsWith("old:") && cliOld) throw { code: "UNSUPPORTED", message: "Claude Code 1.0.0 is older than 2.1.332, the oldest version Orkivo supports. Update it, then try again." };
        if (text === "count") {
          onEvent.onmessage({ kind: "text", text: "1 2" });
          steerTo = (e) => onEvent.onmessage(e);
          // Ends once a message was sent to it, as a steered turn does.
          return new Promise((resolve) => {
            const timer = setInterval(() => {
              if (!calls.some((c) => c.cmd === "chat_steer")) return;
              clearInterval(timer);
              onEvent.onmessage({ kind: "text", text: "STEERED" });
              setTimeout(() => resolve({ id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t", session: "s1", updatedAt: 3, messages: [
                { role: "user", text: "count", steps: [], error: null, turnId: "u1" }, { role: "assistant", text: "1 2", steps: [], error: null, turnId: "a1" },
                { role: "user", text: "stop", steps: [], error: null, turnId: "u2" }, { role: "assistant", text: "STEERED", steps: [], error: null, turnId: "a2" }] }), 50);
            }, 10);
          });
        }
        if (text === "slow") {
          onEvent.onmessage({ kind: "waiting", text: "Claude is trying again (overloaded, 529)" });
          return new Promise((resolve) => setTimeout(() => resolve({ id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t", session: "s1", updatedAt: 3,
            messages: [{ role: "user", text, steps: [], error: null }, { role: "assistant", text: "Done", steps: [], error: null, wait: { startMs: 31_000, modelMs: 95_000, mcp: ["hub"], retries: 3, reason: "overloaded, 529" } }] }), 300));
        }
        if (text.startsWith("exit-plan:")) {
          onEvent.onmessage({ kind: "permission", id: "p1", tool: "ExitPlanMode", step: { kind: "tool", label: "Leave Plan and start" }, detail: "1. Do it" });
          onEvent.onmessage({ kind: "permission", id: "p2", tool: "Bash", step: { kind: "command", label: "Run ls" }, detail: "ls" });
          return new Promise((resolve) => {
            const timer = setInterval(() => {
              if (calls.filter((c) => c.cmd === "chat_permission").length < 3) return;
              clearInterval(timer);
              resolve({ id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t", session: "s1", updatedAt: 3, messages: [] });
            }, 10);
          });
        }
        if (text.startsWith("ask:")) {
          onEvent.onmessage({ kind: "permission", id: "q1", tool: "AskUserQuestion", step: { kind: "tool", label: "Used AskUserQuestion" }, detail: "{}",
            questions: [{ question: "Which database?", header: "DB", options: [{ label: "Postgres", description: "main" }, { label: "MySQL" }] },
              { question: "Which tables?", multiSelect: true, options: [{ label: "users" }, { label: "orders" }] }] });
          // The reply waits for the answer, as the real turn does.
          return new Promise((resolve) => {
            const timer = setInterval(() => {
              // Waits for an answer the app accepted.
              if (calls.filter((c) => c.cmd === "chat_permission").length <= permissionsRefused) return;
              clearInterval(timer);
              resolve({ id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: "t", session: "s1", updatedAt: 3, messages: [] });
            }, 10);
          });
        }
        onEvent.onmessage({ kind: "step", step: { kind: "read", label: "Read notes.txt" } });
        onEvent.onmessage({ kind: "text", text: "The **budget** is 120." });
        return { id: "c1", provider: "claudeCode", accountId: null, model: "", folder: "/data/chats/files/c1", title: text, session: "s1", updatedAt: 2,
          messages: [{ role: "user", text, steps: [], error: null }, { role: "assistant", text: "The **budget** is `120`.", steps: [{ kind: "read", label: "Read notes.txt" }], error: null, usage: { input: 12000, cachedInput: 10000, output: 86, reasoning: 0 } }] };
      }
      case "mcp_installed":
        return [
          { target: { provider: "claudeCode", accountId: null }, error: null,
            servers: [{ name: "mintegra-hub", transport: "http", address: "http://127.0.0.1:8080/mcp", envKeys: [], headerKeys: ["Authorization"] }] },
          { target: { provider: "codex", accountId: null }, error: null, servers: [] },
        ];
      case "mcp_preview":
        return ["claude mcp add --scope user --transport http docs https://docs.example/mcp --header Authorization: ••••"];
      case "mcp_install":
        return (args as { targets: { provider: string; accountId: string | null }[] }).targets.map((target) => ({ target, ok: true, message: "" }));
      case "mcp_remove":
        return null;
      case "dbhub_list":
        return dbhubConnections;
      case "dbhub_export":
        return "/home/u/orkivo-databases.json";
      case "dbhub_open_import":
        return [{ name: "shared-db", dsn: "postgres://ro:PASSWORD@db.example/app" }];
      case "dbhub_preview":
        if ((args as { removed: unknown[] | null }).removed) return ["codex mcp add prod-db -- npx -y @bytebase/dbhub@latest --transport stdio --config /data/dbhub/prod-db.toml"];
        return ["claude mcp add --scope user --transport stdio prod-db -- npx -y @bytebase/dbhub@latest --transport stdio --config /data/dbhub/prod-db.toml"];
      case "dbhub_add": {
        const a = args as { name: string; targets: { provider: string; accountId: string | null }[] };
        dbhubConnections = [...dbhubConnections, { name: a.name, engine: "postgres", readonly: true, targets: a.targets }];
        return a.targets.map((target) => ({ target, ok: true, message: "" }));
      }
      case "dbhub_set_targets": {
        const a = args as { name: string; targets: unknown[] };
        dbhubConnections = dbhubConnections.map((c) => (c as { name: string }).name === a.name ? { ...(c as object), targets: a.targets } : c);
        return a.targets.map((target) => ({ target, ok: true, message: "" }));
      }
      case "add_ssh_host": {
        const { name, destination, port } = args as { name: string; destination: string; port: number | null };
        const host = { id: `h${sshHosts.length + 1}`, name, destination, port };
        sshHosts = [...sshHosts, host];
        return host;
      }
      case "list_models":
        if (cliGone) throw cliGoneError;
        return (args as { provider: string }).provider === "codex"
          ? [{ id: "gpt-test", displayName: "GPT Test", description: null, isDefault: true,
            efforts: [{ id: "low", description: "Fast" }, { id: "high", description: "Thorough" }], defaultEffort: "low" }]
          : ["opus", "sonnet", "haiku"].map((id) => ({ id, displayName: id, description: id === "sonnet" ? "Everyday tasks" : null, isDefault: false,
            efforts: id === "opus" ? [{ id: "low", description: null }, { id: "high", description: null }, { id: "xhigh", description: null }] : [] }));
      case "set_account_model":
        return null;
    }
  }, { shouldMockEvents: true });
});
afterEach(() => {
  // A timed-out test never reaches its own `finally`; real timers here keep later tests unaffected.
  vi.useRealTimers();
  cleanup();
  clearMocks();
  localStorage.clear();
});

test("simple mode is the default and hides Spaces and Agents; the choice is remembered", async () => {
  localStorage.removeItem("orkivo.mode");
  localStorage.setItem("mode", "developer"); // the old Phase 04 key is ignored
  workspaces = [folderWs];
  const user = userEvent.setup();
  const first = render(<App />);
  let nav = screen.getByRole("navigation", { name: "Main" });
  expect(within(nav).queryByRole("button", { name: "Spaces" })).toBeNull();
  expect(screen.queryByRole("region", { name: "Agents" })).toBeNull();
  await user.click(within(nav).getByRole("button", { name: "Workspaces" }));
  expect(screen.queryByRole("button", { name: /^Open terminal in/ })).toBeNull();
  expect(screen.queryByRole("button", { name: /^New agent in/ })).toBeNull();
  await user.click(await screen.findByRole("button", { name: "New chat in Repo" }));
  expect(screen.getByRole("tab", { name: "New chat" })).toHaveAttribute("aria-selected", "true");
  expect(screen.getByTitle("/src/repo")).toBeVisible();
  await user.click(within(nav).getByRole("button", { name: "Switch to developer mode" }));
  expect(within(nav).getByRole("button", { name: "Spaces" })).toBeVisible();
  expect(localStorage.getItem("orkivo.mode")).toBe("developer");
  first.unmount();
  render(<App />);
  nav = screen.getByRole("navigation", { name: "Main" });
  expect(within(nav).getByRole("button", { name: "Spaces" })).toBeVisible();
  await user.click(within(nav).getByRole("button", { name: "Spaces" }));
  await user.click(within(nav).getByRole("button", { name: "Switch to simple mode" }));
  expect(within(nav).queryByRole("button", { name: "Spaces" })).toBeNull();
  expect(within(nav).getByRole("button", { name: "Overview" })).toHaveAttribute("aria-current", "page");
});

test.each([null, "simple"])("opens the developer workspace with any legacy mode preference (%s)", async (mode) => {
  if (mode) localStorage.setItem("mode", mode);
  const user = userEvent.setup();
  render(<App />);
  const nav = screen.getByRole("navigation", { name: "Main" });
  expect(within(nav).getByRole("button", { name: "Overview" })).toHaveAttribute("aria-current", "page");
  expect(within(nav).getByRole("button", { name: "Spaces" })).toBeVisible();
  expect(within(nav).queryByRole("button", { name: /Switch to (Simple|Advanced) Mode/ })).toBeNull();
  expect(within(nav).queryByRole("button", { name: "Chat" })).toBeNull();

  const settings = within(nav).getByRole("button", { name: "Settings" });
  const theme = within(nav).getByRole("button", { name: "Switch to light mode" });
  // Usage lives on Overview; there is no separate Usage page.
  expect(within(nav).queryByRole("button", { name: "Usage" })).toBeNull();
  expect(settings.parentElement).toBe(theme.parentElement);

  await user.click(settings);
  await user.click(screen.getByRole("tab", { name: "General" }));
  expect(screen.getByText("Remote sessions")).toBeVisible();
  await user.click(theme);
  expect(within(nav).getByRole("button", { name: "Switch to dark mode" })).toBeInTheDocument();
});

test("account setup shows found and missing providers without fake data", async () => {
  render(<App />);
  await openSettings("Accounts");
  expect(await screen.findByText("Installed")).toBeInTheDocument();
  expect(screen.getByText("Not found")).toBeInTheDocument();
  expect(screen.getByText(/1\.0\.0 · \/bin\/claude/)).toBeInTheDocument();
});

test("confirming an executable shows the confirmed path and capabilities", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Accounts");
  expect(await screen.findAllByText(/Terminal launch: supported. Other capabilities unknown: 4/)).toHaveLength(2);
  await user.click(screen.getByRole("button", { name: "Confirm executable" }));
  expect(await screen.findByText("Confirmed executable: /real/claude")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Re-confirm executable" })).toBeInTheDocument();
  expect(calls.find((c) => c.cmd === "confirm_executable")?.args).toEqual({ kind: "claudeCode" });
});

test("workspace without a folder is allowed", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  await user.type(screen.getByLabelText("Workspace name"), "Notes");
  await user.click(screen.getByRole("button", { name: "Create" }));
  expect(await screen.findByText("No folder")).toBeInTheDocument();
  expect(calls.find((c) => c.cmd === "create_workspace")?.args).toEqual({
    input: { name: "Notes", rootPath: null, category: null },
  });
});

test("workspace create round-trips through typed IPC and surfaces errors", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  expect(await screen.findByText(/No workspaces yet/)).toBeInTheDocument();

  await user.type(screen.getByLabelText("Workspace name"), "Demo");
  await user.type(screen.getByLabelText("Folder path"), "relative");
  await user.click(screen.getByRole("button", { name: "Create" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("root path must be absolute");

  await user.clear(screen.getByLabelText("Folder path"));
  await user.type(screen.getByLabelText("Folder path"), "/tmp/demo");
  await user.click(screen.getByRole("button", { name: "Create" }));
  expect(await screen.findByText("/tmp/demo")).toBeInTheDocument();
  expect(calls.find((c) => c.cmd === "create_workspace")?.args).toEqual({
    input: { name: "Demo", rootPath: "relative", category: null },
  });
});

test("Overview shows named usage without credentials and Usage preserves the refreshed account metrics", async () => {
  const user = userEvent.setup();
  render(<App />);
  const summary = screen.getByRole("region", { name: "Usage per account" });
  expect(await within(summary).findByText("work")).toBeVisible();
  expect(within(summary).getAllByText("Usage unavailable").length).toBeGreaterThanOrEqual(2);
  expect(screen.queryByLabelText("Anthropic API key")).toBeNull();
  expect(calls.some((call) => call.cmd === "codex_usage")).toBe(false);
  await user.click(within(summary).getByRole("button", { name: "Refresh usage for cx" }));
  expect(await within(summary).findByRole("progressbar", { name: "5h usage" })).toBeVisible();
  expect(calls).toContainEqual({ cmd: "codex_usage", args: { accountId: "c1" } });
  const nav = screen.getByRole("navigation", { name: "Main" });
  expect(within(nav).queryByRole("button", { name: "Skills" })).toBeNull();
  usageError = { code: "IO", message: "Codex usage refresh timed out." };
  await user.click(screen.getByRole("button", { name: "Refresh usage for cx" }));
  expect(await screen.findByText("Stale")).toBeVisible();
  expect(screen.getByRole("progressbar", { name: "5h usage" })).toBeVisible();
  await user.click(within(nav).getByRole("button", { name: "Overview" }));
  expect(await screen.findByText("Stale")).toBeVisible();
  expect(screen.getByRole("progressbar", { name: "5h usage" })).toBeVisible();
  await openSettings("General");
  expect(screen.queryByLabelText("Anthropic API key")).toBeNull();
});

test("workspace rows scroll independently of the page title and create form", async () => {
  workspaces = [folderWs];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));

  const page = screen.getByRole("main");
  const list = await within(page).findByRole("list", { name: "Workspaces" });
  expect(page).toHaveClass("overflow-hidden");
  expect(list).toHaveClass("overflow-y-auto");
  expect(list).not.toContainElement(within(page).getByRole("heading", { name: "Workspaces" }));
  expect(list).not.toContainElement(within(page).getByRole("form", { name: "Create workspace" }));
});

test("rename and remove use inline controls; removal states that files are kept", async () => {
  workspaces = [{ ...folderWs }];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  await user.click(await screen.findByRole("button", { name: "Rename" }));
  await user.clear(screen.getByLabelText("New name"));
  await user.type(screen.getByLabelText("New name"), "Repo 2");
  await user.click(screen.getByRole("button", { name: "Save" }));
  expect(await screen.findByText("Repo 2")).toBeInTheDocument();

  await user.click(screen.getByRole("button", { name: "Remove" }));
  expect(screen.getByRole("alertdialog")).toHaveTextContent("Files in /src/repo are not touched.");
  expect(calls.some((c) => c.cmd === "delete_workspace")).toBe(false);
  await user.click(screen.getByRole("button", { name: "Remove workspace" }));
  expect(await screen.findByText(/No workspaces yet/)).toBeInTheDocument();
});

test("sessions page re-attaches to a live session and shows history", async () => {
  workspaces = [{ ...folderWs }];
  profiles = [profile];
  sessions = [{
    ...rec("s2", "RUNNING"),
    launch: { workspaceFolder: "/src/real-repo", profileLabel: "Claude Code", accountName: "session-account", configDir: null, model: "haiku" },
  }, rec("s1", "INTERRUPTED", null), rec("s0", "EXITED", 0)];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  expect(await screen.findByRole("button", { name: "Stop" })).toBeInTheDocument();
  expect(screen.queryByText("No active terminal")).toBeNull();
  expect(written).toContain("hello");
  expect(calls.find((c) => c.cmd === "attach_session")?.args).toMatchObject({ id: "s2" });
  const details = screen.getByRole("banner", { name: "Session details" });
  // Folder, profile, account and model details are no longer shown in Spaces.
  expect(within(details).queryByText("/src/real-repo")).toBeNull();
  const terminal = screen.getByLabelText("Terminal output");
  await user.click(screen.getByRole("button", { name: "History" }));
  expect(screen.getByText("Interrupted (app closed unexpectedly)")).toBeVisible();
  expect(screen.getByRole("dialog", { name: "Session history" })).toBeVisible();
  expect(terminal).toBeInTheDocument();
  await user.keyboard("{Escape}");
  expect(screen.queryByRole("dialog", { name: "Session history" })).toBeNull();
  expect(screen.getByRole("button", { name: "History" })).toHaveFocus();
  expect(screen.getByLabelText("Terminal output")).toBe(terminal);
  expect(terminal).toBeVisible();
  expect(calls.filter((c) => c.cmd === "attach_session")).toHaveLength(1);
  // Active choice is full-contrast text while running, not disabled selects.
  expect(screen.getByRole("tab", { name: "Claude Code · Repo" })).toBeInTheDocument();
  expect(within(screen.getByRole("main")).queryByRole("combobox")).toBeNull();
  expect(screen.getByRole("button", { name: /Stop/ })).toBeEnabled();
  // The running session stays visible from other pages and links back to Sessions.
  await user.click(screen.getByRole("button", { name: "Overview" }));
  const indicator = screen.getByRole("button", { name: "Idle, last active <1m ago · Claude Code · session-account · Repo" });
  await user.click(indicator);
  expect(screen.getByRole("button", { name: "Spaces" })).toHaveAttribute("aria-current", "page");
});

test("reports agent activity and sends one completion toast while another page is open", async () => {
  workspaces = [folderWs];
  profiles = [profile];
  sessions = [{
    ...rec("s2", "RUNNING"),
    launch: { workspaceFolder: "/src/repo", profileLabel: "Claude Code", accountName: "work", configDir: null, model: "opus" },
  }];
  const user = userEvent.setup();
  render(<App />);
  const agents = screen.getByRole("region", { name: "Agents" });
  await within(agents).findByRole("button", { name: "Idle, last active <1m ago · Claude Code · work · Repo" });

  const attach = calls.find((call) => call.cmd === "attach_session")!.args as { onEvent: { onmessage: (message: unknown) => void } };
  function screenOutput(text: string) {
    const bytes = new TextEncoder().encode(text);
    const frame = new Uint8Array(8 + bytes.length);
    frame.set(bytes, 8);
    act(() => attach.onEvent.onmessage(frame.buffer));
  }
  screenOutput("❯ ");
  expect(screen.queryByRole("region", { name: "Agent completion" })).toBeNull();

  screenOutput("✻ Thinking… (2s · esc to interrupt)\n❯ ");
  expect(within(agents).getByRole("button", { name: "Working · Claude Code · work · Repo" })).toBeVisible();
  screenOutput("Would you like to run this command?\n❯ ");
  expect(screen.queryByRole("region", { name: "Agent completion" })).toBeNull();
  screenOutput("✻ Thinking… (4s · esc to interrupt)\n❯ ");
  screenOutput("Done.\n❯ ");
  const toast = await screen.findByRole("region", { name: "Agent completion" });
  expect(within(toast).getByText("Claude Code finished a turn")).toBeVisible();
  expect(within(toast).getByText("Repo · work")).toBeVisible();
  expect(within(agents).getByRole("button", { name: "Idle, last active <1m ago · Claude Code · work · Repo" })).toBeVisible();
  screenOutput("Done.\n❯ ");
  expect(screen.getAllByRole("region", { name: "Agent completion" })).toHaveLength(1);
  await user.click(within(toast).getByRole("button", { name: "Open session" }));
  expect(screen.getByRole("button", { name: "Spaces" })).toHaveAttribute("aria-current", "page");
  expect(screen.queryByRole("region", { name: "Agent completion" })).toBeNull();

  screenOutput("✻ Thinking… (2s · esc to interrupt)\n❯ ");
  const terminal = screen.getByLabelText("Terminal output");
  act(() => terminalInputs.get(terminal)?.("\x03"));
  screenOutput("❯ ");
  await within(agents).findByRole("button", { name: "Idle, last active <1m ago · Claude Code · work · Repo" });
  expect(screen.queryByRole("region", { name: "Agent completion" })).toBeNull();

  screenOutput("✻ Thinking… (3s · esc to interrupt)\n❯ ");
  screenOutput("❯ ");
  act(() => attach.onEvent.onmessage({ kind: "exit", state: "EXITED", exitCode: 0 }));
  expect(within(agents).getByText("No active agents")).toBeVisible();
  expect(screen.queryByRole("region", { name: "Agent completion" })).toBeNull();
});

test("a new terminal tab opens a plain shell; starting an agent keeps the shell beside it", async () => {
  workspaces = [{ ...folderWs }];
  profiles = [profile];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  await screen.findByRole("region", { name: "Split terminal pane" });
  // A plain tab starts in the home folder, not in the first workspace.
  await waitFor(() => expect(calls.find((c) => c.cmd === "start_shell")?.args).toMatchObject({ workspaceId: "", cwd: null }));
  // The sidebar lists the tab under Local.
  expect(screen.queryByText("No active terminal")).toBeNull();
  expect(await screen.findByRole("tab", { name: "sub" })).toBeInTheDocument();
  const local = within(screen.getByRole("navigation", { name: "Main" })).getByRole("list", { name: "Terminals" });
  expect(await within(local).findByRole("button", { name: "sub" })).toHaveAttribute("aria-current", "true");

  // The path bar shows the active shell's folder; clicking a parent folder sends `cd` to that shell.
  const crumbs = await screen.findByRole("navigation", { name: "Current folder" });
  expect(within(crumbs).getByRole("button", { name: "sub" })).toBeDisabled(); // the current folder
  await user.click(within(crumbs).getByRole("button", { name: "repo" }));
  expect(calls).toContainEqual({ cmd: "session_cd", args: { id: "shell-1", dir: "/repo" } });
  // Chevrons open the folders inside a part, Explorer style; a click goes there.
  await user.click(within(crumbs).getByRole("button", { name: "Folders in /repo" }));
  await user.click(within(await screen.findByRole("menu", { name: "Folders in /repo" })).getByRole("menuitem", { name: "src" }));
  expect(calls).toContainEqual({ cmd: "session_cd", args: { id: "shell-1", dir: "/repo/src" } });

  await user.click(screen.getByRole("button", { name: "Start agent" }));
  const dialog = await screen.findByRole("dialog", { name: "Start session" });
  // The agent starts in the active terminal's folder by default; the workspace folder stays one click away.
  expect(within(dialog).getByRole("radio", { name: /Current terminal folder/ })).toBeChecked();
  expect(within(dialog).getByRole("radio", { name: "Workspace folder" })).not.toBeChecked();
  await waitFor(() => expect(within(dialog).getByRole("button", { name: "Start" })).toBeEnabled());
  await user.click(within(dialog).getByRole("button", { name: "Start" }));
  expect(await screen.findByRole("button", { name: "Stop" })).toBeVisible();
  expect(calls.find((c) => c.cmd === "start_session")?.args).toMatchObject({ launch: { cwd: "/repo/sub" } });
  expect(screen.getByRole("region", { name: "Split terminal pane" })).toBeInTheDocument();
  expect(screen.getByRole("separator", { name: "Resize panes" })).toHaveAttribute("aria-orientation", "vertical");
  expect(calls.filter((c) => c.cmd === "start_shell")).toHaveLength(1);
  expect(calls).not.toContainEqual({ cmd: "stop_session", args: { id: "shell-1" } });
});

test("shells re-attach after a webview reload instead of starting again", async () => {
  workspaces = [{ ...folderWs }];
  profiles = [profile];
  const first = render(<App />);
  await userEvent.setup().click(screen.getByRole("button", { name: "Spaces" }));
  await waitFor(() => expect(sessionStorage.getItem("orkivo.shells.first")).toContain('"sid":"shell-1"'));
  // A reload keeps sessionStorage but runs no React cleanup; simulate it by restoring the snapshot after unmount.
  const snapshot = Object.fromEntries(Object.keys(sessionStorage).map((key) => [key, sessionStorage.getItem(key)!]));
  first.unmount();
  for (const [key, value] of Object.entries(snapshot)) sessionStorage.setItem(key, value);
  calls = [];

  render(<App />);
  await userEvent.setup().click(screen.getByRole("button", { name: "Spaces" }));
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "attach_session", args: expect.objectContaining({ id: "shell-1" }) })));
  expect(calls.some((c) => c.cmd === "start_shell")).toBe(false);
  expect(screen.getByRole("region", { name: "Split terminal pane" })).toBeInTheDocument();
});

test("SSH hosts appear under Spaces and open remote shell tabs", async () => {
  workspaces = [{ ...folderWs }];
  const user = userEvent.setup();
  render(<App />);
  const spaces = screen.getByRole("list", { name: "Spaces" });
  await user.click(within(spaces).getByRole("button", { name: "Add host" }));
  const dialog = await screen.findByRole("dialog", { name: "SSH hosts" });
  await user.type(within(dialog).getByLabelText("Host name"), "vps");
  await user.type(within(dialog).getByLabelText("SSH destination"), "me@vps.example");
  await user.type(within(dialog).getByLabelText("Port"), "2222");
  await user.click(within(dialog).getByRole("button", { name: "Add host" }));
  expect(calls).toContainEqual({ cmd: "add_ssh_host", args: { name: "vps", destination: "me@vps.example", port: 2222 } });
  await user.keyboard("{Escape}");

  await user.click(await within(spaces).findByRole("button", { name: "vps" }));
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "start_shell", args: expect.objectContaining({ hostId: "h1" }) })));
  expect(await screen.findByRole("tab", { name: "vps" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Start agent" })).toBeNull();
  // Local keeps its own tabs.
  await user.click(within(spaces).getByRole("button", { name: "Local" }));
  expect(screen.queryByRole("tab", { name: "vps" })).toBeNull();
});

test("sidebar search finds pages, settings and workspaces", async () => {
  workspaces = [{ ...folderWs }];
  const user = userEvent.setup();
  render(<App />);
  const search = screen.getByRole("combobox", { name: "Search" });
  await user.click(search);
  await user.type(search, "plug");
  await user.keyboard("{Enter}");
  expect(screen.getByRole("tab", { name: "Plugins" })).toHaveAttribute("aria-selected", "true");
  await user.type(search, "repo");
  expect(await screen.findByRole("option", { name: /Repo/ })).toBeInTheDocument();
  await user.keyboard("{Enter}");
  expect(screen.getByRole("button", { name: "Spaces" })).toHaveAttribute("aria-current", "page");
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "start_shell", args: expect.objectContaining({ workspaceId: "w1" }) })));
});

test("changed executable on start offers re-confirmation", async () => {
  workspaces = [{ ...folderWs }];
  profiles = [profile];
  startError = { code: "EXECUTABLE_CHANGED", message: "executable changed since it was confirmed; confirm it again" };
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  const startBtn = await screen.findByRole("button", { name: "Start agent" });
  await vi.waitFor(() => expect(startBtn).toBeEnabled());
  await user.click(startBtn);
  const dialog = await screen.findByRole("dialog", { name: "Start session" });
  await waitFor(() => expect(within(dialog).getByRole("button", { name: "Start" })).toBeEnabled());
  await user.click(within(dialog).getByRole("button", { name: "Start" }));
  expect(await screen.findByText(/Failed: executable changed/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Re-confirm executable" }));
  expect(await screen.findByText("Re-confirmed /real/claude. Start the session again.")).toBeInTheDocument();
  expect(calls.filter((c) => c.cmd === "confirm_executable")).toHaveLength(1);
});

test("provider update on PATH is surfaced and can be adopted", async () => {
  workspaces = [{ ...folderWs }];
  profiles = [{ ...profile, executablePath: "/v/1", pathNow: "/v/2" }];
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Accounts");
  expect(await screen.findByText(/PATH now resolves to \/v\/2 \(likely an update\). Re-confirm/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  await user.click(await screen.findByRole("button", { name: "Use new version" }));
  expect(await screen.findByText("Re-confirmed /real/claude. Start the session again.")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Use new version" })).toBeNull();
});

test("rename dialog is keyboard usable and returns focus to its trigger", async () => {
  workspaces = [{ ...folderWs }];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  const trigger = await screen.findByRole("button", { name: "Rename" });
  await user.click(trigger);
  const dialog = await screen.findByRole("dialog", { name: "Rename workspace" });
  await user.keyboard("{Escape}");
  await vi.waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  await vi.waitFor(() => expect(trigger).toHaveFocus());

  trigger.focus();
  await user.keyboard("{Enter}");
  expect(await screen.findByRole("dialog", { name: "Rename workspace" })).toBeInTheDocument();
  expect(dialog).not.toBeInTheDocument();
  const input = screen.getByLabelText("New name");
  await user.click(input);
  await user.clear(input);
  await user.keyboard("Keyboard{Enter}");
  expect(await screen.findByText("Keyboard")).toBeInTheDocument();
  await vi.waitFor(() => expect(screen.getByRole("button", { name: "Rename" })).toHaveFocus());
});

test("sessions show details and state without inline selectors", async () => {
  workspaces = [{ ...folderWs }];
  profiles = [profile];
  sessions = [rec("s0", "FAILED")];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  const details = screen.getByRole("banner", { name: "Session details" });
  expect(await within(details).findByRole("button", { name: "Start agent" })).toBeVisible();
  expect(within(details).queryByText("Claude Code")).toBeNull();
  const setup = screen.getByRole("region", { name: "Session setup" });
  expect(within(setup).queryByText("Not started")).toBeNull();
  expect(within(setup).queryByRole("combobox")).toBeNull();
  // No agent yet: the tab is a plain shell.
  expect(await screen.findByRole("region", { name: "Split terminal pane" })).toBeInTheDocument();
  expect(screen.queryByText(/Will start|Folder: \/src\/repo|Executable: \/real\/claude/)).toBeNull();
  await user.click(screen.getByRole("button", { name: "History" }));
  expect(screen.getByText("Failed")).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Close history" }));
  expect(screen.getByRole("button", { name: "Start agent" })).toBeEnabled();
  expect(screen.queryByRole("button", { name: "New session" })).toBeNull();
  expect(calls.some((c) => c.cmd === "start_session")).toBe(false);
  expect(screen.getByRole("button", { name: "Spaces" })).toHaveAttribute("aria-current", "page");
});

const ws2 = { id: "w2", name: "Other", rootPath: "/src/other", category: null, createdAt: "", updatedAt: "" };

test("shows the running version and installs an available update only on request", async () => {
  appRelease = { version: "0.1.0", canInstall: true };
  const user = userEvent.setup();
  render(<App />);
  const header = screen.getByRole("banner", { name: "Page header" });
  expect(await within(header).findByText("v0.0.1")).toBeVisible();
  const toast = await screen.findByRole("region", { name: "Orkivo update" });
  expect(header).not.toContainElement(toast);
  expect(within(toast).getByText("Orkivo v0.1.0 available")).toBeVisible();
  expect(calls.some((call) => call.cmd === "install_app_update")).toBe(false);
  await user.click(screen.getByRole("button", { name: "Update now" }));
  expect(calls).toContainEqual({ cmd: "install_app_update", args: { version: "0.1.0" } });
  expect(await screen.findByText("Update installed. Close and reopen Orkivo to use it.")).toBeVisible();
});

test("checks for updates every 6 hours and does not repeat a dismissed version", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  try {
    render(<App />);
    const checks = () => calls.filter((call) => call.cmd === "check_app_update").length;
    await waitFor(() => expect(checks()).toBe(1));
    appRelease = { version: "0.1.0", canInstall: false };
    await act(() => vi.advanceTimersByTimeAsync(6 * 60 * 60 * 1000));
    expect(checks()).toBe(2);
    const toast = await screen.findByRole("region", { name: "Orkivo update" });
    fireEvent.click(within(toast).getByRole("button", { name: /dismiss|close/i }));
    await act(() => vi.advanceTimersByTimeAsync(6 * 60 * 60 * 1000));
    expect(checks()).toBe(3);
    expect(screen.queryByRole("region", { name: "Orkivo update" })).toBeNull();
    // Dismissed, the update stays marked beside the version and the marker brings the toast back.
    fireEvent.click(screen.getByRole("button", { name: "Orkivo v0.1.0 available: show update" }));
    fireEvent.click(within(await screen.findByRole("region", { name: "Orkivo update" })).getByRole("button", { name: /dismiss|close/i }));
    appRelease = { version: "0.2.0", canInstall: false };
    await act(() => vi.advanceTimersByTimeAsync(6 * 60 * 60 * 1000));
    expect(await screen.findByText("Orkivo v0.2.0 available")).toBeVisible();
  } finally {
    vi.useRealTimers();
  }
// Three 6-hour jumps re-render the whole app; slow CI runners (macOS) need more than 5 s.
}, 20_000);

test("opens Orkivo Releases when the package cannot update in place", async () => {
  appRelease = { version: "0.1.0", canInstall: false };
  const user = userEvent.setup();
  render(<App />);
  await user.click(await screen.findByRole("button", { name: "Open releases" }));
  expect(calls.some((call) => call.cmd === "open_app_releases")).toBe(true);
  expect(screen.queryByRole("button", { name: "Update now" })).toBeNull();
});

test.each([null, { code: "UPDATE_FAILED", message: "No public Orkivo release is available." }])(
  "keeps the release check quiet when there is no newer release (%j)",
  async (error) => {
    updateError = error;
    render(<App />);
    await act(async () => {});
    expect(screen.getByText("v0.0.1")).toBeVisible();
    expect(screen.queryByRole("region", { name: "Orkivo update" })).toBeNull();
    expect(screen.queryByText(/No public Orkivo|Open releases|Check for updates/)).toBeNull();
    expect(screen.queryByRole("button", { name: /available: show update/ })).toBeNull();
  },
);

test("Office switches at local day and night boundaries independently of the app theme", async () => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date(2026, 11, 6, 17, 59, 59));
  try {
    render(<App />);
    await act(async () => {});
    expect(screen.getByRole("region", { name: "Day Office" })).toHaveAttribute("data-office-period", "day");
    expect(screen.getByText(/2026-12-06 17:59:59$/)).toHaveAttribute("datetime", "2026-12-06T17:59:59");
    expect(document.documentElement).toHaveClass("dark");

    await act(() => vi.advanceTimersByTimeAsync(1000));
    expect(screen.getByRole("region", { name: "Night Office" })).toHaveAttribute("data-office-period", "night");
    expect(screen.getByText(/2026-12-06 18:00:00$/)).toBeVisible();
    expect(document.documentElement).toHaveClass("dark");

    fireEvent.click(screen.getByRole("button", { name: "Switch to light mode" }));
    expect(screen.getByRole("region", { name: "Night Office" })).toBeVisible();
    expect(document.documentElement).not.toHaveClass("dark");

    vi.setSystemTime(new Date(2026, 11, 7, 6));
    fireEvent(window, new Event("focus"));
    expect(screen.getByRole("region", { name: "Day Office" })).toBeVisible();
    expect(screen.getByText(/2026-12-07 06:00:00$/)).toBeVisible();
    expect(document.documentElement).not.toHaveClass("dark");
  } finally {
    cleanup();
    vi.useRealTimers();
  }
});

test("clicking a workspace in Office opens a terminal in that workspace, not an agent", async () => {
  workspaces = [folderWs, ws2];
  profiles = [profile];
  const user = userEvent.setup();
  render(<App />);
  await user.type(await screen.findByRole("searchbox", { name: "Find workspace" }), "other");
  expect(screen.queryByRole("button", { name: /^Repo/ })).toBeNull();
  await user.click(screen.getByRole("button", { name: /^Other/ }));
  expect(screen.getByRole("button", { name: "Spaces" })).toHaveAttribute("aria-current", "page");
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "start_shell", args: expect.objectContaining({ workspaceId: "w2" }) })));
  expect(screen.queryByRole("dialog", { name: "Start session" })).toBeNull();
  expect(calls.some((call) => call.cmd === "start_session")).toBe(false);
});

test("workspace session modal preselects the default account and model and launches on Start", async () => {
  workspaces = [{ ...folderWs }, { ...ws2 }, { id: "w3", name: "Notes", rootPath: null, category: null, createdAt: "", updatedAt: "" }];
  profiles = [profile];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  await screen.findByText("/src/other");
  expect(screen.getAllByRole("button", { name: /^New agent in/ })).toHaveLength(2);
  expect(screen.getByText(/Terminal sessions need a folder/)).toBeInTheDocument();

  await user.click(screen.getAllByRole("button", { name: /^New agent in/ })[1]);
  let modal = await screen.findByRole("dialog", { name: "Start session" });
  expect(await within(modal).findByLabelText("Account")).toHaveValue("a1");
  const model = within(modal).getByRole<HTMLSelectElement>("combobox", { name: "Model" });
  expect(model.selectedOptions[0]).toHaveTextContent("Account default (opus)");
  expect(calls.some((call) => call.cmd === "start_session")).toBe(false);
  await user.click(within(modal).getByRole("button", { name: "Cancel" }));
  expect(screen.queryByRole("dialog", { name: "Start session" })).toBeNull();
  expect(calls.some((call) => call.cmd === "start_session")).toBe(false);

  await user.click(screen.getAllByRole("button", { name: /^New agent in/ })[1]);
  modal = await screen.findByRole("dialog", { name: "Start session" });
  await user.click(await within(modal).findByRole("button", { name: "Start" }));
  expect(screen.getByRole("button", { name: "Spaces" })).toHaveAttribute("aria-current", "page");
  await waitFor(() => expect(calls.filter((call) => call.cmd === "start_session")).toHaveLength(1));
  expect(calls.find((call) => call.cmd === "start_session")?.args).toMatchObject({
    workspaceId: "w2", profileId: "p1", launch: { configDir: "/home/u/claude-work", model: "opus" },
  });
  const details = await screen.findByRole("banner", { name: "Session details" });
  // Pane and agent controls sit left of the icon-only Files, Changes and History buttons.
  const buttons = within(details).getAllByRole("button").map((button) => button.getAttribute("aria-label"));
  expect(buttons.indexOf("Stop")).toBeLessThan(buttons.indexOf("Files"));
  expect(buttons.indexOf("Split terminal right")).toBeLessThan(buttons.indexOf("Files"));
  for (const name of ["Files", "Changes"]) {
    expect(within(details).getByRole("button", { name })).toBeVisible();
  }
  // History sits at the right end of the tab bar, not in the pane header.
  expect(within(details).queryByRole("button", { name: "History" })).toBeNull();
  expect(screen.getByRole("button", { name: "History" })).toBeVisible();
  await waitFor(() => expect(calls).toContainEqual({ cmd: "resize_session", args: { id: "s9", rows: 20, cols: 80 } }));
  await user.click(await screen.findByRole("button", { name: "Stop" }));
  await user.click(await screen.findByRole("button", { name: "Stop agent" }));
  expect(calls.find((call) => call.cmd === "stop_session")?.args).toEqual({ id: "s9" });
});

test("workspace session modal passes a selected Codex profile and model to the terminal", async () => {
  workspaces = [folderWs];
  profiles = [profile, { ...profile, id: "p2", providerKind: "codex", label: "Codex CLI" }];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  await user.click(await screen.findByRole("button", { name: /^New agent in/ }));
  const modal = await screen.findByRole("dialog", { name: "Start session" });
  await user.selectOptions(await within(modal).findByLabelText("Provider"), "p2");
  expect(within(modal).getByLabelText("Account")).toHaveValue("c1");
  const model = within(modal).getByRole("combobox", { name: "Model" });
  await waitFor(() => expect(model).toBeEnabled());
  expect(within(model).getByRole("option", { name: "GPT Test · default" })).toBeInTheDocument();
  expect(calls).toContainEqual({ cmd: "list_models", args: { provider: "codex", accountId: "c1" } });
  await user.selectOptions(model, "gpt-test");
  await user.click(within(modal).getByRole("button", { name: "Start" }));
  await waitFor(() => expect(calls.find((call) => call.cmd === "start_session")?.args).toMatchObject({
    workspaceId: "w1", profileId: "p2", launch: { configDir: "/home/u/codex-cx", model: "gpt-test" },
  }));
  await user.click(screen.getByRole("button", { name: "Overview" }));
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  expect(calls.filter((call) => call.cmd === "start_session")).toHaveLength(1);
});

test("workspace session modal links to executable confirmation when no profile is available", async () => {
  workspaces = [folderWs];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  await user.click(await screen.findByRole("button", { name: /^New agent in/ }));
  const modal = await screen.findByRole("dialog", { name: "Start session" });
  expect(await within(modal).findByText("No provider confirmed yet.")).toBeVisible();
  expect(within(modal).getByRole("button", { name: "Start" })).toBeDisabled();
  await user.click(within(modal).getByRole("button", { name: "Confirm executable" }));
  expect(screen.getByRole("button", { name: "Settings" })).toHaveAttribute("aria-current", "page");
  expect(screen.getByRole("tab", { name: "Accounts" })).toHaveAttribute("aria-selected", "true");
  expect(calls.some((call) => call.cmd === "start_session")).toBe(false);
});

test("a start request for another workspace never interrupts the running session", async () => {
  workspaces = [{ ...folderWs }, { ...ws2 }];
  profiles = [profile];
  sessions = [rec("s2", "RUNNING")];
  const user = userEvent.setup();
  render(<StrictMode><App /></StrictMode>);
  await user.click(screen.getByRole("button", { name: "Workspaces" }));
  await user.click((await screen.findAllByRole("button", { name: /^New agent in/ }))[1]);
  const modal = await screen.findByRole("dialog", { name: "Start session" });
  await within(modal).findByLabelText("Account");
  expect(calls.some((call) => call.cmd === "stop_session" || call.cmd === "start_session")).toBe(false);

  await user.click(within(modal).getByRole("button", { name: "Start" }));
  await waitFor(() => expect(calls.find((call) => call.cmd === "start_session")?.args).toMatchObject({ workspaceId: "w2" }));
  await user.click(await screen.findByRole("tab", { name: "Claude Code · Repo" }));
  await user.click(screen.getByRole("button", { name: /Stop/ }));
  expect(calls.some((c) => c.cmd === "stop_session")).toBe(false); // asks first
  await user.click(await screen.findByRole("button", { name: "Stop agent" }));
  expect(calls.find((c) => c.cmd === "stop_session")?.args).toEqual({ id: "s2" });

  const attach = calls.find((c) => c.cmd === "attach_session")!.args as { onEvent: { onmessage: (m: unknown) => void } };
  attach.onEvent.onmessage({ kind: "exit", state: "EXITED", exitCode: 0, signal: null });
  expect(await screen.findByText("No active terminal")).toBeVisible();
  await user.click(screen.getByRole("tab", { name: "Claude Code · Other" }));
  expect(screen.getByRole("button", { name: /Stop/ })).toBeEnabled();
});

test("workspace drawers browse folders and load the selected Git diff", async () => {
  workspaces = [folderWs];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  await user.click(await screen.findByRole("button", { name: "Files" }));
  expect(await screen.findByRole("dialog", { name: "Workspace files" })).toBeVisible();
  // Right-click: copy a folder, paste it, delete a file after confirming; create a file from the toolbar.
  const dialog = screen.getByRole("dialog", { name: "Workspace files" });
  fireEvent.contextMenu(await within(dialog).findByRole("button", { name: "docs" }));
  expect(screen.getByRole("menuitem", { name: "Paste" })).toBeDisabled(); // nothing copied yet
  await user.click(screen.getByRole("menuitem", { name: "Copy" }));
  fireEvent.contextMenu(within(dialog).getByRole("button", { name: "docs" }));
  await user.click(screen.getByRole("menuitem", { name: "Paste docs into docs" }));
  expect(calls).toContainEqual({ cmd: "copy_workspace_entry", args: expect.objectContaining({ fromPath: "docs", parent: "docs", workspaceId: "w1" }) });
  await user.click(within(dialog).getByRole("button", { name: "New folder" }));
  await user.type(screen.getByRole("textbox", { name: "New folder name" }), "notes{Enter}");
  expect(calls).toContainEqual({ cmd: "create_workspace_entry", args: expect.objectContaining({ parent: "", name: "notes", directory: true }) });
  const handle = screen.getByRole("separator", { name: "Resize file list" });
  expect(handle).toHaveAttribute("aria-valuenow", "352");
  handle.focus();
  await user.keyboard("{ArrowRight}");
  expect(handle).toHaveAttribute("aria-valuenow", "352");
  for (let i = 0; i < 20; i++) await user.keyboard("{ArrowLeft}");
  expect(handle).toHaveAttribute("aria-valuenow", "176");
  await user.click(await screen.findByRole("button", { name: "docs" }));
  expect(await screen.findByText("note.md")).toBeVisible();
  // Paste on a file puts the copy beside it, in the listed folder.
  fireEvent.contextMenu(screen.getByText("note.md"));
  await user.click(screen.getByRole("menuitem", { name: "Paste docs" }));
  expect(calls).toContainEqual({ cmd: "copy_workspace_entry", args: expect.objectContaining({ fromPath: "docs", parent: "docs" }) });
  await user.type(screen.getByRole("searchbox", { name: "Search files" }), "zzz");
  expect(screen.getByText("No matches.")).toBeVisible();
  await user.clear(screen.getByRole("searchbox", { name: "Search files" }));
  await user.type(screen.getByRole("searchbox", { name: "Search files" }), "NOTE");
  expect(screen.getByText("note.md")).toBeVisible();
  // Files follow the active pane: the tab's plain shell.
  expect(calls).toContainEqual({ cmd: "list_workspace_files", args: expect.objectContaining({ workspaceId: "w1", path: "docs" }) });
  await user.click(screen.getByRole("button", { name: "View note.md" }));
  expect(await screen.findByLabelText("Contents of docs/note.md")).toHaveTextContent("1# Note2hello");
  expect(screen.queryByRole("button", { name: "Preview page" })).toBeNull();
  fireEvent.contextMenu(screen.getByRole("button", { name: "View note.md" }));
  await user.click(screen.getByRole("menuitem", { name: "Delete…" }));
  expect(calls.some((c) => c.cmd === "delete_workspace_entry")).toBe(false);
  await user.click(within(screen.getByRole("alertdialog", { name: "Delete note.md?" })).getByRole("button", { name: "Delete" }));
  expect(calls).toContainEqual({ cmd: "delete_workspace_entry", args: expect.objectContaining({ path: "docs/note.md" }) });
  await user.clear(screen.getByRole("searchbox", { name: "Search files" }));
  await user.click(screen.getByRole("button", { name: "View page.html" }));
  await user.click(await screen.findByRole("button", { name: "Preview page" }));
  const page = screen.getByTitle("Preview of docs/page.html");
  // Served with its assets over the preview scheme, scripts allowed but never same-origin with Orkivo.
  expect(page).toHaveAttribute("sandbox", "allow-scripts");
  expect(page).toHaveAttribute("src", "orkivo-preview://localhost/t0k3n/docs/page.html");
  expect(calls).toContainEqual({ cmd: "open_file_preview", args: expect.objectContaining({ workspaceId: "w1", path: "docs/page.html" }) });
  await user.click(screen.getByRole("button", { name: "Open in browser" }));
  expect(calls).toContainEqual({ cmd: "open_externally", args: expect.objectContaining({ workspaceId: "w1", path: "docs/page.html", reveal: false }) });
  await user.click(screen.getByRole("button", { name: "Show source" }));
  expect(await screen.findByLabelText("Contents of docs/page.html")).toBeVisible();
  await user.click(screen.getByRole("button", { name: "View logo.png" }));
  expect(await screen.findByRole("img", { name: "Preview of docs/logo.png" })).toHaveAttribute("src", "orkivo-preview://localhost/t0k3n/docs/logo.png");
  await user.click(screen.getByRole("button", { name: "View pack.zip" }));
  expect(await screen.findByRole("list", { name: "Contents of docs/pack.zip" })).toHaveTextContent("src/main.rs42 B");
  await user.click(screen.getByRole("button", { name: "View data.xlsx" }));
  await user.click(await screen.findByRole("button", { name: "Show in folder" }));
  expect(calls).toContainEqual({ cmd: "open_externally", args: expect.objectContaining({ path: "docs/data.xlsx", reveal: true }) });
  await user.click(screen.getByRole("button", { name: "View song.mp3" }));
  await user.click(await screen.findByRole("button", { name: "Open with default app" }));
  expect(calls).toContainEqual({ cmd: "open_externally", args: expect.objectContaining({ path: "docs/song.mp3", reveal: false }) });
  await user.click(screen.getByRole("button", { name: "View src.tar.gz" }));
  expect(await screen.findByRole("list", { name: "Contents of docs/src.tar.gz" })).toBeVisible();

  await user.keyboard("{Escape}");
  await user.click(screen.getByRole("button", { name: "Changes" }));
  expect(await screen.findByRole("dialog", { name: "Workspace changes" })).toBeVisible();
  await user.click(await screen.findByRole("button", { name: /docs\/note.md/ }));
  const diff = await screen.findByLabelText("Diff");
  expect(diff).toHaveTextContent(/-old/);
  expect(diff).toHaveTextContent(/\+new/);
  expect(calls).toContainEqual({ cmd: "workspace_change_diff", args: expect.objectContaining({ workspaceId: "w1", path: "docs/note.md" }) });
});

test("splits open new shells in the selected pane's folder, also from the right-click menu", async () => {
  workspaces = [folderWs, ws2];
  profiles = [profile];
  sessions = [rec("s2", "RUNNING")];
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Spaces" }));
  await screen.findByRole("button", { name: "Stop" });
  expect(screen.queryByText("Running")).toBeNull();
  expect(await screen.findByTitle("Git branch: main")).toBeVisible();

  await user.click(screen.getByRole("button", { name: "Split terminal right" }));
  await waitFor(() => expect(screen.getAllByRole("region", { name: "Split terminal pane" })).toHaveLength(1));
  expect(calls).toContainEqual({ cmd: "session_cwd", args: { id: "s2" } });
  // The branch follows the selected pane (the new shell).
  expect(await screen.findByTitle("Git branch: feature")).toBeVisible();
  await waitFor(() => expect(calls.find((c) => c.cmd === "start_shell")?.args).toMatchObject({ workspaceId: "w1", cwd: "/repo/sub" }));

  fireEvent.contextMenu(screen.getAllByRole("region", { name: "Split terminal pane" })[0]);
  await user.click(screen.getByRole("menuitem", { name: "Split down" }));
  await waitFor(() => expect(screen.getAllByRole("region", { name: "Split terminal pane" })).toHaveLength(2));
  expect(calls).toContainEqual({ cmd: "session_cwd", args: { id: "shell-1" } });
  // Splitting a shell pane keeps that shell running.
  expect(calls.filter((c) => c.cmd === "start_shell")).toHaveLength(2);
  expect(calls).not.toContainEqual({ cmd: "stop_session", args: { id: "shell-1" } });
  const divider = screen.getAllByRole("separator", { name: "Resize panes" })[0];
  divider.focus();
  await user.keyboard("{ArrowRight}");
  expect(divider).toHaveAttribute("aria-valuenow", "55");

  await user.click(screen.getByRole("button", { name: "Close split pane" }));
  expect(screen.getByRole("alertdialog", { name: "Close this terminal pane?" })).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Close pane" }));
  await waitFor(() => expect(screen.getAllByRole("region", { name: "Split terminal pane" })).toHaveLength(1));
  expect(calls).toContainEqual({ cmd: "stop_session", args: { id: "shell-2" } });
  expect(calls.filter((call) => call.cmd === "attach_session")).toHaveLength(1);
});

test("Accounts: adds, sets model and removes accounts", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Accounts");
  expect(await screen.findByText("/home/u/claude-work")).toBeInTheDocument();
  expect(screen.getByText("/home/u/codex-cx")).toBeInTheDocument();
  expect(screen.queryByLabelText("Model for cx")).toBeNull();
  await user.type(screen.getByLabelText("Account name"), "home");
  await user.click(screen.getByRole("button", { name: "Add and sign in" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "add_account", args: { provider: "claudeCode", name: "home", configDir: null } }));
  // A new account signs in right away: the provider's page opens in the browser from here.
  const panel = await screen.findByRole("region", { name: "Sign in to home" });
  expect(calls.find((c) => c.cmd === "provider_login")?.args).toMatchObject({ kind: "claudeCode", accountId: "new1" });
  await user.click(within(panel).getByRole("button", { name: /Open sign-in page/ }));
  expect(calls.find((c) => c.cmd === "open_sign_in_page")?.args).toEqual({ url: "https://claude.ai/oauth/authorize?state=t" });
  expect(await screen.findByText("Signed in to home.")).toBeVisible();
  await waitFor(() => expect(screen.getByLabelText("Model for work")).toBeEnabled());
  await user.selectOptions(screen.getByLabelText("Model for work"), "haiku");
  await waitFor(() => expect(calls).toContainEqual({ cmd: "set_account_model", args: { id: "a1", model: "haiku" } }));
  await user.click(screen.getByRole("button", { name: "Remove work" }));
  await user.click(screen.getByRole("button", { name: "Confirm remove" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "remove_account", args: { id: "a1" } }));
});

test("Accounts: a Codex login shows whether it is signed in, and signs in without a code", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Accounts");
  const codex = await screen.findByRole("list", { name: "Codex CLI accounts" });
  expect(await within(codex).findByText("not signed in")).toBeVisible();
  await user.click(within(codex).getByRole("button", { name: /Sign in/ }));
  const panel = await screen.findByRole("region", { name: "Sign in to cx" });
  expect(calls.find((c) => c.cmd === "provider_login")?.args).toMatchObject({ kind: "codex", accountId: "c1" });
  expect(within(panel).getByRole("button", { name: /Open sign-in page/ })).toBeVisible();
  expect(within(panel).queryByRole("textbox", { name: "Sign-in code" })).toBeNull();
  expect(await screen.findByText("Signed in to cx.")).toBeVisible();
  expect(await within(codex).findByText("signed in · plus")).toBeVisible();
});

test("Accounts: a sign-in reads again only the status of the account it signed in", async () => {
  accounts = [...accounts, { id: "c2", providerKind: "codex", name: "cy", configDir: "/home/u/codex-cy", model: null, isDefault: false }];
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Accounts");
  const codex = await screen.findByRole("list", { name: "Codex CLI accounts" });
  await waitFor(() => expect(within(codex).getAllByText("not signed in")).toHaveLength(2));
  const asked = (id: string) => calls.filter((c) => c.cmd === "account_status" && (c.args as { accountId: string }).accountId === id).length;
  const [cx, cy] = [asked("c1"), asked("c2")];
  await user.click(within(codex).getAllByRole("button", { name: /Sign in/ })[0]);
  expect(await screen.findByText(/Signed in to cx/)).toBeVisible();
  await waitFor(() => expect(asked("c1")).toBe(cx + 1));
  expect(asked("c2")).toBe(cy);
});

test("Accounts: leaving the page cancels a sign-in still waiting for the browser", async () => {
  codexSignInWaits = true;
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Accounts");
  const codex = await screen.findByRole("list", { name: "Codex CLI accounts" });
  await user.click(within(codex).getByRole("button", { name: /Sign in/ }));
  await screen.findByRole("region", { name: "Sign in to cx" });
  expect(calls.some((c) => c.cmd === "setup_cancel")).toBe(false);
  await user.click(screen.getByRole("tab", { name: "General" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "setup_cancel", args: { kind: "codex" } }));
});

test("Plugins: installed, details and searchable catalog per provider account", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Plugins");
  expect(await screen.findByText("lint@market")).toBeInTheDocument();
  expect(calls).toContainEqual({ cmd: "installed_extensions", args: { provider: "claudeCode", accountId: "a1" } });
  await user.click(screen.getByRole("button", { name: "Details" }));
  expect(await screen.findByLabelText("Details of lint@market")).toHaveTextContent("Hooks (1)");
  await user.click(screen.getByRole("tab", { name: "Available" }));
  await user.type(await screen.findByLabelText("Search plugins"), "docs");
  expect(await screen.findByText("Writes docs")).toBeInTheDocument();
  expect(screen.queryByText("Lints")).toBeNull();

  await user.click(screen.getByRole("tab", { name: "Codex CLI" }));
  expect(await screen.findByText(/cannot list Codex CLI plugins yet/)).toBeInTheDocument();
  expect(screen.queryByRole("tab", { name: "Available" })).toBeNull();
});

test("Skills: grouped by where they come from", async () => {
  render(<App />);
  await openSettings("Skills");
  const account = await screen.findByRole("list", { name: "Account Skills" });
  expect(within(account).getByText("grill-me")).toBeInTheDocument();
  expect(within(screen.getByRole("list", { name: "From plugins" })).getByText("lint@market")).toBeInTheDocument();
});

test("Plugins: changes need confirmation and chosen accounts, install needs code approval", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Plugins");
  await user.click(await screen.findByRole("button", { name: "Remove lint@market" }));
  let dialog = screen.getByRole("alertdialog", { name: "Confirm plugin change" });
  // The selected account is the default target; others can be added, missing ones are skipped.
  expect(within(dialog).getByRole("checkbox", { name: /work/ })).toBeChecked();
  await user.click(within(dialog).getByRole("button", { name: "All accounts" }));
  expect(within(dialog).getByRole("checkbox", { name: /home — not installed, skipped/ })).toBeChecked();
  expect(within(dialog).getByRole("checkbox", { name: /Claude Code login/ })).not.toBeChecked();
  expect(calls.some((c) => c.cmd === "change_plugin")).toBe(false);
  await user.click(within(dialog).getByRole("button", { name: "Remove (1)" }));
  await waitFor(() =>
    expect(calls).toContainEqual({
      cmd: "change_plugin",
      args: { provider: "claudeCode", accountId: "a1", action: "uninstall", pluginId: "lint@market", approveCode: false },
    }),
  );
  expect(await screen.findByRole("list", { name: "Results" })).toHaveTextContent("work");

  // Compare: install on the accounts that lack it, after approving code.
  await user.click(screen.getByRole("tab", { name: "Compare accounts" }));
  expect(await screen.findByLabelText("lint@market in work")).toHaveTextContent("off");
  expect(screen.getByLabelText("lint@market in home")).toHaveTextContent("–");
  await user.click(screen.getByRole("button", { name: "Install on missing (1)" }));
  dialog = screen.getByRole("alertdialog");
  expect(within(dialog).getByRole("checkbox", { name: /home/ })).toBeChecked();
  const confirm = within(dialog).getByRole("button", { name: "Install (1)" });
  expect(confirm).toBeDisabled();
  await user.click(within(dialog).getByRole("checkbox", { name: /may run code/ }));
  await user.click(confirm);
  await waitFor(() =>
    expect(calls).toContainEqual({
      cmd: "change_plugin",
      args: { provider: "claudeCode", accountId: "a2", action: "install", pluginId: "lint@market", approveCode: true },
    }),
  );
});

test("Skills: install a picked folder into chosen accounts", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Skills");
  await user.click(await screen.findByRole("button", { name: "Choose skill folder…" }));
  const dialog = await screen.findByRole("alertdialog", { name: "Confirm skill install" });
  expect(dialog).toHaveTextContent("Install tidy (2 files, 2 KiB)?");
  await user.click(within(dialog).getByRole("button", { name: "All accounts" }));
  await user.click(within(dialog).getByRole("button", { name: "Install (2)" }));
  await waitFor(() => expect(calls.filter((c) => c.cmd === "install_skill").map((c) => c.args)).toEqual([
    { provider: "claudeCode", accountId: "a1", sourceDir: "/home/u/skills/tidy" },
    { provider: "claudeCode", accountId: "a2", sourceDir: "/home/u/skills/tidy" },
  ]));
});

test("MCP lists each account's servers without values and installs one after review", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Settings" }));
  const tabs = within(screen.getByRole("tablist", { name: "Settings sections" })).getAllByRole("tab").map((t) => t.textContent);
  expect(tabs.indexOf("MCP")).toBe(tabs.indexOf("Accounts") + 1);
  await user.click(screen.getByRole("tab", { name: "MCP" }));
  const claude = await screen.findByRole("region", { name: "Claude Code · default login" });
  expect(claude).toHaveTextContent("mintegra-hub");
  expect(claude).toHaveTextContent("Authorization: ••••");
  expect(screen.getByRole("region", { name: "Codex CLI · default login" })).toHaveTextContent("No MCP servers.");
  const form = screen.getByRole("form", { name: "Install MCP server" });
  await user.click(within(form).getByRole("checkbox", { name: "Claude Code · default login" }));
  await user.type(within(form).getByRole("textbox", { name: "Name" }), "docs");
  await user.type(within(form).getByRole("textbox", { name: /^URL/ }), "https://docs.example/mcp");
  await user.click(within(form).getByRole("button", { name: "Add header" }));
  await user.type(within(form).getByRole("textbox", { name: "Header 1" }), "Authorization");
  await user.type(within(form).getByLabelText("Value 1 of Headers"), "Bearer s3cret");
  await user.click(within(form).getByRole("button", { name: "Review" }));
  const review = await screen.findByRole("region", { name: "Review MCP server" });
  expect(review).not.toHaveTextContent("s3cret");
  expect(calls.some((c) => c.cmd === "mcp_install")).toBe(false);
  await user.click(within(review).getByRole("button", { name: "Install" }));
  expect(calls.find((c) => c.cmd === "mcp_install")?.args).toMatchObject({
    name: "docs",
    spec: { type: "http", url: "https://docs.example/mcp", headers: [["Authorization", "Bearer s3cret"]] },
    targets: [{ provider: "claudeCode", accountId: null }],
  });
  expect(await screen.findByText("Claude Code · default login: installed")).toBeVisible();
  await user.click(await screen.findByRole("button", { name: "Remove mintegra-hub from Claude Code · default login" }));
  expect(calls.some((c) => c.cmd === "mcp_remove")).toBe(false);
  await user.click(within(await screen.findByRole("alertdialog")).getByRole("button", { name: "Remove" }));
  expect(calls.find((c) => c.cmd === "mcp_remove")?.args).toMatchObject({ name: "mintegra-hub", target: { provider: "claudeCode", accountId: null } });
  expect(await screen.findByText("Removed mintegra-hub from Claude Code · default login.")).toBeVisible();
});

test("databases are always added read-only after reviewing the commands, and the DSN is never echoed", async () => {
  const user = userEvent.setup();
  render(<App />);
  await userEvent.click(screen.getByRole("button", { name: "Settings" }));
  await userEvent.click(screen.getByRole("tab", { name: "Databases" }));
  const form = await screen.findByRole("form", { name: "Add database" });
  expect(within(form).queryByRole("checkbox", { name: /Read-only/ })).toBeNull();
  await user.type(within(form).getByRole("textbox", { name: "Name" }), "prod-db");
  await user.type(within(form).getByLabelText(/Connection string/), "postgres://ro:s3cret@localhost/app");
  await user.click(within(form).getByRole("checkbox", { name: "Claude Code · default login" }));
  await user.click(within(form).getByRole("button", { name: "Review" }));
  const review = await screen.findByRole("region", { name: "Review database" });
  expect(review).toHaveTextContent("--config /data/dbhub/prod-db.toml");
  expect(calls.some((c) => c.cmd === "dbhub_add")).toBe(false);
  await user.click(within(review).getByRole("button", { name: "Add database" }));
  expect(calls.find((c) => c.cmd === "dbhub_add")?.args).toMatchObject({
    name: "prod-db", dsn: "postgres://ro:s3cret@localhost/app",
    targets: [{ provider: "claudeCode", accountId: null }],
  });
  const list = await screen.findByRole("list", { name: "Database connections" });
  expect(within(list).getByText("read-only")).toBeVisible();
  // A second connection is added alongside the first.
  await user.type(within(form).getByRole("textbox", { name: "Name" }), "analytics");
  await user.type(within(form).getByLabelText(/Connection string/), "mysql://ro:pw@db/stats");
  await user.click(within(form).getByRole("checkbox", { name: "Claude Code · default login" }));
  await user.click(within(form).getByRole("button", { name: "Review" }));
  await user.click(within(await screen.findByRole("region", { name: "Review database" })).getByRole("button", { name: "Add database" }));
  expect(await within(list).findByText("analytics")).toBeVisible();
  expect(within(list).getByText("prod-db")).toBeVisible();
  expect(document.body.textContent).not.toContain("s3cret");
  // Another account can be given an existing connection without its DSN.
  await user.click(within(list).getByRole("button", { name: "Edit accounts of prod-db" }));
  const editor = screen.getByRole("group", { name: "Accounts of prod-db" });
  expect(within(editor).getByRole("checkbox", { name: "Claude Code · default login" })).toBeChecked();
  await user.click(within(editor).getByRole("checkbox", { name: "Codex CLI · default login" }));
  expect(within(editor).queryByRole("button", { name: "Save" })).toBeNull();
  await user.click(within(editor).getByRole("button", { name: "Review" }));
  expect(calls.find((c) => c.cmd === "dbhub_preview" && (c.args as { removed: unknown }).removed)?.args).toEqual({
    name: "prod-db", targets: [{ provider: "codex", accountId: null }], removed: [],
  });
  expect(await within(editor).findByRole("region", { name: "Review accounts of prod-db" })).toHaveTextContent("codex mcp add prod-db");
  expect(calls.some((c) => c.cmd === "dbhub_set_targets")).toBe(false);
  await user.click(within(editor).getByRole("button", { name: "Save" }));
  expect(calls.find((c) => c.cmd === "dbhub_set_targets")?.args).toEqual({
    name: "prod-db", targets: [{ provider: "claudeCode", accountId: null }, { provider: "codex", accountId: null }],
  });
  expect(await within(list).findByText(/Claude Code · default login, Codex CLI · default login/)).toBeVisible();
  // Export sends every connection; import only fills the form for review.
  await user.click(screen.getByRole("button", { name: "Export…" }));
  expect(calls.find((c) => c.cmd === "dbhub_export")?.args).toEqual({ names: ["prod-db", "analytics"] });
  expect(await screen.findByText(/passwords removed/)).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Import…" }));
  const imported = await screen.findByRole("region", { name: "Imported connections" });
  await user.click(within(imported).getByRole("button", { name: "Use shared-db" }));
  expect(within(form).getByRole("textbox", { name: "Name" })).toHaveValue("shared-db");
  expect(within(form).getByRole("textbox", { name: /Connection string/ })).toHaveValue("postgres://ro:PASSWORD@db.example/app");
  expect(calls.filter((c) => c.cmd === "dbhub_add")).toHaveLength(2);
});

test("plugins can be updated after approval, and share packages export and import into chosen profiles", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openSettings("Plugins");
  await user.click(await screen.findByRole("button", { name: "Update lint@market" }));
  const dialog = screen.getByRole("alertdialog", { name: "Confirm plugin change" });
  const update = within(dialog).getByRole("button", { name: "Update (1)" });
  expect(update).toBeDisabled();
  await user.click(within(dialog).getByRole("checkbox", { name: /may run code/ }));
  await user.click(update);
  await waitFor(() => expect(calls).toContainEqual({ cmd: "change_plugin", args: expect.objectContaining({ action: "update", pluginId: "lint@market", approveCode: true }) }));

  await user.click(screen.getByRole("button", { name: "Share: export / import…" }));
  await user.click(screen.getByRole("checkbox", { name: "lint@market" }));
  await user.click(screen.getByRole("button", { name: "Export 1 item(s)…" }));
  expect(await screen.findByText("Saved /tmp/out.zip")).toBeVisible();
  expect(calls).toContainEqual({ cmd: "export_share_package", args: { provider: "claudeCode", accountId: "a1", skills: [], plugins: ["lint@market"] } });

  await user.click(screen.getByRole("tab", { name: "Import" }));
  await user.click(screen.getByRole("button", { name: "Open package…" }));
  const contents = await screen.findByRole("region", { name: "Package contents" });
  expect(contents).toHaveTextContent("marketplace: o/market");
  await user.click(within(contents).getByRole("button", { name: "All accounts" }));
  const go = within(contents).getByRole("button", { name: "Import into 2 profile(s)" });
  expect(go).toBeDisabled(); // plugins need approval
  await user.click(within(contents).getByRole("checkbox", { name: /may run code/ }));
  await user.click(go);
  await waitFor(() => expect(calls.filter((c) => c.cmd === "import_share_package")).toHaveLength(2));
  expect(calls).toContainEqual({ cmd: "import_share_package", args: { provider: "claudeCode", accountId: "a2", path: "/tmp/shared.zip", skills: ["tidy"], plugins: ["docs@market"], approveCode: true } });
});

test("Chats: Claude Code default login is preselected; the first message starts the chat; steps and approvals show", async () => {
  localStorage.removeItem("orkivo.chats.open");
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  expect(await screen.findByRole("heading", { name: "What can I help you with?" })).toBeVisible();
  // One chip beside Send says who answers and with which model.
  expect(screen.getByRole("button", { name: /^Model:/ })).toHaveTextContent("default·Default model");
  await user.click(screen.getByRole("button", { name: "Attach files" }));
  expect(await screen.findByRole("list", { name: "Attachments" })).toHaveTextContent("notes.txt");
  // A folder is required before the first message: files the AI creates are saved there.
  await user.type(screen.getByRole("textbox", { name: "Message" }), "What is the budget?");
  expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
  await user.keyboard("{Enter}");
  expect(await screen.findByText(/Choose a folder first/)).toBeVisible();
  expect(calls.some((c) => c.cmd === "chat_create")).toBe(false);
  await user.click(screen.getByRole("button", { name: /Choose folder/ }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Send" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Send" }));
  await waitFor(() => expect(calls.find((c) => c.cmd === "chat_create")?.args).toMatchObject({ provider: "claudeCode", accountId: null, folder: "/home/u/skills/tidy", model: "" }));
  await waitFor(() => expect(calls.find((c) => c.cmd === "chat_send")?.args).toMatchObject({ id: "c1", text: "What is the budget?", attachments: ["/home/u/notes.txt"] }));
  const log = screen.getByRole("log", { name: "Messages" });
  expect(await within(log).findByText("120")).toBeVisible();
  expect(within(log).getByText("budget", { selector: "strong" })).toBeVisible();
  expect(within(log).getByText("Used 1 action")).toBeVisible();
  // Tokens the reply used, where the provider reports them.
  expect(within(log).getByText("12,000 tokens in (10,000 cached) · 86 out")).toBeVisible();
  expect(await screen.findByRole("tab", { name: "What is the budget?" })).toBeVisible();
  expect(screen.getByLabelText("1 open chats")).toHaveTextContent("1");
  // The model picker sits beside Send and changes the model for later replies.
  const chatRegion = () => within(screen.getByRole("region", { name: /^Chat:/ }));
  const pickerOpen = () => screen.queryByRole("radiogroup", { name: "Model" });
  await user.click(chatRegion().getByRole("button", { name: /^Model:/ }));
  // Each model shows the provider's description; the list can be asked for again.
  expect(await screen.findByText("Everyday tasks")).toBeVisible();
  const asked = calls.filter((c) => c.cmd === "list_models").length;
  await user.click(screen.getByRole("button", { name: "Refresh model list" }));
  await waitFor(() => expect(calls.filter((c) => c.cmd === "list_models").length).toBe(asked + 1));
  // The list can be searched.
  await user.type(screen.getByRole("textbox", { name: "Search models" }), "son");
  expect(within(pickerOpen()!).queryByRole("radio", { name: /^opus/ })).toBeNull();
  await user.click(await screen.findByRole("radio", { name: /^sonnet/ }));
  expect(calls.find((c) => c.cmd === "chat_set_model")?.args).toEqual({ id: "c1", model: "sonnet" });
  // MCP servers are on unless the user turns them off for this chat.
  expect(calls.some((c) => c.cmd === "chat_set_mcp_off")).toBe(false);
  // A model without reasoning levels closes the picker.
  await waitFor(() => expect(pickerOpen()).toBeNull());
  // Settings that are rarely changed are `/` commands; a chip shows only while one is not the default.
  const box = screen.getByRole("textbox", { name: "Message" });
  expect(screen.queryByRole("button", { name: /^MCP/ })).toBeNull();
  await user.type(box, "/mcp{Enter}");
  expect(await screen.findByRole("button", { name: "MCP off" })).toBeVisible();
  expect(calls.find((c) => c.cmd === "chat_set_mcp_off")?.args).toEqual({ id: "c1", off: true });
  expect(box).toHaveValue("");
  // `/` lists the account's Skills after the commands; a Skill named like a command is left out.
  await user.type(box, "/");
  const menu = await screen.findByRole("listbox", { name: "Commands and skills" });
  expect(within(menu).getByRole("option", { name: /^\/compact, Summarize/ })).toBeVisible();
  expect(await within(menu).findByRole("option", { name: "/tidy, Tidy the folder, tidy" })).toBeVisible();
  expect(within(menu).queryByRole("option", { name: /named like a command/ })).toBeNull();
  expect(calls.find((c) => c.cmd === "chat_skills")?.args).toMatchObject({ provider: "claudeCode", accountId: null });
  // Claude Code runs a Skill named at the start of the message.
  await user.type(box, "ti{Enter}");
  expect(box).toHaveValue("/tidy ");
  await user.clear(box);
  expect(screen.queryByRole("listbox")).toBeNull();
  // `@` finds files in the chat folder and puts the path in the message.
  await user.type(box, "see @app");
  const files = await screen.findByRole("listbox", { name: "Files" });
  await user.click(await within(files).findByRole("option", { name: "src/App.tsx" }));
  expect(calls.filter((c) => c.cmd === "chat_files").at(-1)?.args).toMatchObject({ query: "app" });
  expect(box).toHaveValue("see @src/App.tsx ");
  // Picked with the cursor inside a word: the whole word becomes the path.
  await user.clear(box);
  await user.type(box, "see @app.tsx now{ArrowLeft}{ArrowLeft}{ArrowLeft}{ArrowLeft}{ArrowLeft}{ArrowLeft}{ArrowLeft}{ArrowLeft}");
  await user.click(await within(await screen.findByRole("listbox", { name: "Files" })).findByRole("option", { name: "src/App.tsx" }));
  expect(box).toHaveValue("see @src/App.tsx now");
  // A path with a space is quoted.
  await user.clear(box);
  await user.type(box, "read @notes");
  await user.click(await within(await screen.findByRole("listbox", { name: "Files" })).findByRole("option", { name: "docs/my notes.md" }));
  expect(box).toHaveValue('read @"docs/my notes.md" ');
  // Esc closes the menu without changing the message.
  await user.clear(box);
  await user.type(box, "/{Escape}");
  expect(screen.queryByRole("listbox")).toBeNull();
  expect(box).toHaveValue("/");
  // Leaving the box and coming back does not bring back a menu closed with Escape.
  fireEvent.blur(box);
  fireEvent.focus(box);
  expect(screen.queryByRole("listbox")).toBeNull();
  // Enter that ends an input method's composition (WebKit: key 229) does not send.
  const sent = () => calls.filter((c) => c.cmd === "chat_send" || c.cmd === "chat_create").length;
  const before = sent();
  fireEvent.keyDown(box, { key: "Enter", keyCode: 229 });
  expect(sent()).toBe(before);
  fireEvent.keyDown(box, { key: "Enter" });
  await waitFor(() => expect(sent()).toBe(before + 1));
  await user.clear(box);
  // Claude chats have the same permission modes and Plan as Codex chats.
  expect(screen.getByRole("combobox", { name: "Permissions" })).toHaveValue("approval-required");
  expect(screen.queryByRole("button", { name: "Plan" })).toBeNull();
  // No commands left running: no Tasks button.
  expect(screen.queryByRole("button", { name: /^Tasks/ })).toBeNull();
  // The account can be switched in a running chat too, from the same menu, which says what switching does.
  await user.click(chatRegion().getByRole("button", { name: /^Model:/ }));
  expect(await screen.findByText(/Switching starts a new conversation/)).toBeVisible();
  await user.click(within(screen.getByRole("radiogroup", { name: "Account" })).getByRole("radio", { name: "Codex - default" }));
  expect(calls.find((c) => c.cmd === "chat_set_account")?.args).toEqual({ id: "c1", provider: "codex", accountId: null });
  // A chat asks before commands and edits until the user picks another mode; full access needs a confirmation.
  const modes = await screen.findByRole("combobox", { name: "Permissions" });
  expect(modes).toHaveValue("approval-required");
  await user.selectOptions(modes, "auto");
  expect(calls.find((c) => c.cmd === "chat_set_mode")?.args).toEqual({ id: "c1", mode: "auto", confirm: false });
  await waitFor(() => expect(modes).toHaveValue("auto"));
  await user.selectOptions(modes, "full-access");
  expect(calls.filter((c) => c.cmd === "chat_set_mode")).toHaveLength(1);
  await user.click(await screen.findByRole("button", { name: "Give full access" }));
  expect(calls.filter((c) => c.cmd === "chat_set_mode").at(-1)?.args).toEqual({ id: "c1", mode: "full-access", confirm: true });
  // Codex models list their effort levels; the chosen one goes with later replies.
  // They show beside the models, as the model's Reasoning.
  await user.keyboard("{Escape}");
  await user.click(chatRegion().getByRole("button", { name: /^Model:/ }));
  const reasoning = await screen.findByRole("radiogroup", { name: "Reasoning" });
  expect(within(reasoning).getByRole("radio", { name: /^Default/ })).toBeVisible();
  await user.click(within(reasoning).getByRole("radio", { name: /^High/ }));
  expect(calls.find((c) => c.cmd === "chat_set_effort")?.args).toEqual({ id: "c1", effort: "high" });
  // Plan: the AI plans first and changes nothing until it is turned off.
  await waitFor(() => expect(pickerOpen()).toBeNull());
  await user.type(screen.getByRole("textbox", { name: "Message" }), "/plan{Enter}");
  expect(calls.find((c) => c.cmd === "chat_set_plan")?.args).toEqual({ id: "c1", plan: true });
  expect(await screen.findByRole("button", { name: "Plan", pressed: true })).toBeVisible();
  await waitFor(() => expect(chatRegion().getByRole("button", { name: /^Model:/ })).toHaveAccessibleName(/Codex - default$/));
  await user.keyboard("{Escape}");
  // Project memory edits the folder's CLAUDE.md, shared by every chat there.
  // Codex marks a Skill with `$name`; the message then sends it as a Skill.
  await user.type(screen.getByRole("textbox", { name: "Message" }), "/ti");
  await screen.findByRole("option", { name: /^\/tidy/ });
  await user.keyboard("{Enter}");
  expect(screen.getByRole("textbox", { name: "Message" })).toHaveValue("$tidy ");
  await user.clear(screen.getByRole("textbox", { name: "Message" }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "/memory{Enter}");
  await user.type(await screen.findByRole("textbox", { name: "Project memory" }), "Use metric units.");
  await user.click(screen.getByRole("button", { name: "Save" }));
  expect(calls.find((c) => c.cmd === "chat_memory_set")?.args).toEqual({ id: "c1", read: { file: "/home/u/skills/tidy/CLAUDE.md", content: "" }, content: "Use metric units." });
  expect(await screen.findByText(/New replies in this folder use it/)).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Close" }));
  // AskUserQuestion shows as questions to pick from (or write), sent back with Submit.
  await user.type(screen.getByRole("textbox", { name: "Message" }), "ask: plan the dashboard{Enter}");
  const form = await screen.findByRole("alertdialog", { name: "The AI has questions" });
  const submit = within(form).getByRole("button", { name: "Submit" });
  expect(submit).toBeDisabled();
  // While the reply runs, nothing in the model picker can be changed (the app would refuse it).
  await user.click(chatRegion().getByRole("button", { name: /^Model:/ }));
  const picker = await screen.findByRole("dialog", { name: "Account and model" });
  const choices = within(within(picker).getByRole("radiogroup", { name: "Model" })).getAllByRole("radio");
  const others = choices.filter((r) => r.getAttribute("aria-checked") === "false");
  expect(others.length).toBeGreaterThan(0);
  expect(others.every((r) => (r as HTMLButtonElement).disabled)).toBe(true);
  await user.keyboard("{Escape}");
  await user.click(within(form).getByRole("button", { name: /Postgres/ }));
  await user.click(within(form).getByRole("button", { name: "users" }));
  await user.type(within(form).getByRole("textbox", { name: "Other answer: Which tables?" }), "logs");
  await user.click(submit);
  await waitFor(() => expect(calls.find((c) => c.cmd === "chat_permission")?.args).toEqual({
    id: "q1", allow: true, answers: { "Which database?": "Postgres", "Which tables?": "users, logs" },
  }));
  // Leaving Plan is asked every time: it has no "Allow in this session".
  await user.type(screen.getByRole("textbox", { name: "Message" }), "exit-plan: go{Enter}");
  const leave = await screen.findByRole("alertdialog", { name: "Allow: Leave Plan and start?" });
  expect(within(leave).queryByRole("button", { name: "Allow in this session" })).toBeNull();
  const run = screen.getByRole("alertdialog", { name: "Allow: Run ls?" });
  expect(within(run).getByRole("button", { name: "Allow in this session" })).toBeVisible();
  await user.click(within(leave).getByRole("button", { name: "Allow" }));
  await user.click(within(run).getByRole("button", { name: "Deny" }));
});

test("A chat whose CLI is too old keeps the message and offers the update", async () => {
  documentsDir = "/home/u/Documents";
  localStorage.removeItem("orkivo.chats.open");
  cliOld = true;
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "hi{Enter}");
  await screen.findByRole("tab", { name: "hi" });
  const box = () => screen.getByRole("textbox", { name: "Message" });
  await user.type(box(), "old: again{Enter}");
  expect(await screen.findByText(/older than 2\.1\.332/)).toBeVisible();
  expect(box()).toHaveValue("old: again");
  await user.click(screen.getByRole("button", { name: "Update Claude Code" }));
  const ask = await screen.findByRole("alertdialog", { name: "Update Claude Code?" });
  expect(ask).toHaveTextContent("curl -fsSL https://claude.ai/install.sh | bash");
  await user.click(within(ask).getByRole("button", { name: "Update" }));
  await waitFor(() => expect(calls.some((c) => c.cmd === "confirm_executable" && (c.args as { kind: string }).kind === "claudeCode")).toBe(true));
  expect(calls.find((c) => c.cmd === "install_provider")?.args).toMatchObject({ kind: "claudeCode" });
  await waitFor(() => expect(screen.queryByRole("button", { name: "Update Claude Code" })).toBeNull());
  await user.click(screen.getByRole("button", { name: "Send" }));
  await waitFor(() => expect(calls.filter((c) => c.cmd === "chat_send").at(-1)?.args).toMatchObject({ text: "old: again" }));
});

test("A chat keeps its draft across tabs, waits for skills on Enter, and a refused answer can be sent again", async () => {
  documentsDir = "/home/u/Documents";
  localStorage.removeItem("orkivo.chats.open");
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "hi{Enter}");
  await screen.findByRole("tab", { name: "hi" });
  await within(screen.getByRole("log", { name: "Messages" })).findByText("120");
  const box = () => screen.getByRole("textbox", { name: "Message" });
  // Enter while the Skills load does not send the half-typed `/ti`.
  let release = () => {};
  skillsGate = new Promise((r) => { release = r; });
  await user.type(box(), "/ti");
  expect(await screen.findByText("Loading skills…")).toBeVisible();
  await user.keyboard("{Enter}");
  expect(calls.filter((c) => c.cmd === "chat_send")).toHaveLength(1);
  expect(box()).toHaveValue("/ti");
  release();
  await screen.findByRole("option", { name: /^\/tidy/ });
  await user.clear(box());
  // A draft stays with its chat while another tab is open.
  await user.type(box(), "keep me");
  await user.click(screen.getByRole("tab", { name: "New chat" }));
  await user.click(screen.getByRole("tab", { name: "hi" }));
  expect(box()).toHaveValue("keep me");
  await user.clear(box());
  // An answer the app refuses leaves the questions open, with the reason.
  permissionFailures = 1;
  await user.type(box(), "ask: plan{Enter}");
  const form = await screen.findByRole("alertdialog", { name: "The AI has questions" });
  await user.click(within(form).getByRole("button", { name: /Postgres/ }));
  await user.click(within(form).getByRole("button", { name: "users" }));
  await user.click(within(form).getByRole("button", { name: "Submit" }));
  expect(await screen.findByText("The answer is too long.")).toBeVisible();
  await user.click(within(form).getByRole("button", { name: "Submit" }));
  await waitFor(() => expect(calls.filter((c) => c.cmd === "chat_permission")).toHaveLength(2));
});

test("New chat starts in the Documents folder, which can be changed", async () => {
  documentsDir = "/home/u/Documents";
  localStorage.removeItem("orkivo.chats.open");
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  expect(await screen.findByRole("button", { name: /Documents/ })).toHaveAttribute("title", "/home/u/Documents");
  await user.type(screen.getByRole("textbox", { name: "Message" }), "hi{Enter}");
  await waitFor(() => expect(calls.find((c) => c.cmd === "chat_create")?.args).toMatchObject({ folder: "/home/u/Documents" }));
});

test("first run opens onboarding with no way to skip it", async () => {
  localStorage.removeItem("orkivo.onboarding");
  accounts = [];
  render(<App />);
  const dialog = await screen.findByRole("dialog", { name: "Set up Orkivo" });
  expect(within(dialog).queryByRole("button", { name: /Skip/ })).toBeNull();
  expect(screen.queryByRole("button", { name: "Onboarding" })).toBeNull();
});

test("onboarding stays closed once a provider is confirmed", async () => {
  localStorage.removeItem("orkivo.onboarding");
  profiles = [{ id: "p1", providerKind: "claudeCode", label: "Claude Code", executablePath: "/bin/claude", createdAt: "", updatedAt: "" }];
  render(<App />);
  await waitFor(() => expect(calls.some((c) => c.cmd === "list_connection_profiles")).toBe(true));
  expect(screen.queryByRole("dialog", { name: "Set up Orkivo" })).toBeNull();
});

test("someone already using Orkivo without an AI tool is not sent through onboarding", async () => {
  localStorage.removeItem("orkivo.onboarding");
  workspaces = [{ id: "w1", name: "app", rootPath: "/home/u/app", category: null, createdAt: "", updatedAt: "" }];
  render(<App />);
  await waitFor(() => expect(calls.some((c) => c.cmd === "list_workspaces")).toBe(true));
  expect(screen.queryByRole("dialog", { name: "Set up Orkivo" })).toBeNull();
});

test("Settings uninstalls Orkivo, deleting its data only when ticked", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(screen.getByRole("button", { name: "Settings" }));
  await user.click(await screen.findByRole("button", { name: "Uninstall Orkivo…" }));
  const dialog = await screen.findByRole("alertdialog", { name: "Uninstall Orkivo?" });
  expect(dialog).toHaveTextContent("/home/u/.local/bin/orkivo");
  await user.click(within(dialog).getByRole("button", { name: "Uninstall" }));
  await waitFor(() => expect(calls.find((c) => c.cmd === "uninstall_app")?.args).toEqual({ deleteData: false }));
  expect(calls.some((c) => c.cmd === "delete_all_data")).toBe(false);
  // The real app quits here; the mock keeps running, so close the dialog and try again with data.
  await user.keyboard("{Escape}");
  await user.click(await screen.findByRole("button", { name: "Uninstall Orkivo…" }));
  const again = await screen.findByRole("alertdialog", { name: "Uninstall Orkivo?" });
  await user.click(within(again).getByRole("checkbox", { name: /Also delete Orkivo's data/ }));
  await user.click(within(again).getByRole("button", { name: "Uninstall and delete data" }));
  await waitFor(() => expect(calls.filter((c) => c.cmd === "uninstall_app").at(-1)?.args).toEqual({ deleteData: true }));
  const order = calls.map((c) => c.cmd).filter((c) => c === "delete_all_data" || c === "uninstall_app");
  expect(order.slice(-2)).toEqual(["delete_all_data", "uninstall_app"]);
});

test("onboarding errors show as a toast above the setup screen", async () => {
  localStorage.removeItem("orkivo.onboarding");
  accounts = [];
  const user = userEvent.setup();
  render(<App />);
  const dialog = await screen.findByRole("dialog", { name: "Set up Orkivo" });
  mockConfirmError = { code: "EXECUTABLE_UNTRUSTED", message: "/bin/claude: file is writable by others" };
  await user.click(await within(dialog).findByRole("checkbox", { name: /Claude Code/ }));
  const toast = await screen.findByRole("region", { name: "Error" });
  expect(within(toast).getByText("Couldn't use Claude Code")).toBeInTheDocument();
  // Clicking again does not stack a second copy of the same error.
  await user.click(within(dialog).getByRole("checkbox", { name: /Claude Code/ }));
  await waitFor(() => expect(calls.filter((c) => c.cmd === "confirm_executable")).toHaveLength(2));
  expect(screen.getAllByText("Couldn't use Claude Code")).toHaveLength(1);
  const again = screen.getByRole("region", { name: "Error" });
  expect(within(again).getByText("/bin/claude: file is writable by others")).toBeInTheDocument();
  await user.click(within(again).getByRole("button", { name: "Dismiss error" }));
  await waitFor(() => expect(screen.queryByRole("region", { name: "Error" })).toBeNull());
});

test("Chats: a vanished CLI offers to confirm it again, in the reply and in the model menu", async () => {
  localStorage.removeItem("orkivo.chats.open");
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /Choose folder/ }));
  cliGone = true;
  await user.type(screen.getByRole("textbox", { name: "Message" }), "hi{Enter}");
  expect(await screen.findByText("/old/claude: cannot be resolved")).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Confirm Claude Code again" }));
  await waitFor(() => expect(screen.queryByText("/old/claude: cannot be resolved")).toBeNull());
  expect(calls.filter((c) => c.cmd === "confirm_executable")).toHaveLength(1);
  // The model list fails the same way; its menu offers the same fix and then lists the models.
  cliGone = true;
  await user.click(within(screen.getByRole("region", { name: /^Chat:/ })).getByRole("button", { name: /^Model:/ }));
  await user.click(await screen.findByRole("button", { name: "Refresh model list" }));
  expect(await screen.findByText(/Model list unavailable: \/old\/claude: cannot be resolved/)).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Confirm Claude Code again" }));
  expect(await screen.findByRole("radio", { name: /^sonnet/ })).toBeVisible();
});

test("a chat asking for approval in the background notifies the system, and a click opens it", async () => {
  const user = userEvent.setup();
  vi.spyOn(document, "hasFocus").mockReturnValue(false);
  render(<App />);
  const nav = within(screen.getByRole("navigation", { name: "Main" }));
  await user.click(nav.getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /Choose folder/ }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "ask: which one?");
  await waitFor(() => expect(screen.getByRole("button", { name: "Send" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Send" }));
  await waitFor(() => expect(calls.find((c) => c.cmd === "notify_away")?.args)
    .toMatchObject({ title: "Chat needs your approval", target: "chat:c1" }));
  await user.click(nav.getByRole("button", { name: "Settings" }));
  expect(screen.queryByRole("region", { name: /^Chat:/ })).toBeNull();
  await act(() => emit("notification-open", "chat:c1"));
  expect(await screen.findByRole("region", { name: /^Chat:/ })).toBeVisible();
  vi.mocked(document.hasFocus).mockRestore();
});

test("a click on a web link opens it in the default browser", async () => {
  render(<App />);
  const link = document.createElement("a");
  link.href = "https://example.com/a?b=1";
  link.target = "_blank";
  link.innerHTML = "<b>docs</b>";
  document.body.append(link);
  expect(fireEvent.click(link.firstElementChild!)).toBe(false);
  link.remove();
  await waitFor(() => expect(calls.find((c) => c.cmd === "open_link")?.args).toEqual({ url: "https://example.com/a?b=1" }));
});

test("Chats: a message joins the running reply; replies can be forked or gone back to; compact, MCP status and rename", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /Choose folder/ }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "count");
  await waitFor(() => expect(screen.getByRole("button", { name: "Send" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Send" }));
  // While it replies, a message goes to the running reply; the reply so far and the message move into the chat.
  expect(await screen.findByText("1 2")).toBeVisible();
  await user.type(await screen.findByRole("textbox", { name: "Message" }), "stop{Enter}");
  expect(calls.find((c) => c.cmd === "chat_steer")?.args).toEqual({ id: "c1", text: "stop" });
  expect(await screen.findByText("STEERED")).toBeVisible();
  const log = screen.getByRole("log", { name: "Messages" });
  await waitFor(() => expect(within(log).getAllByRole("article").map((a) => a.textContent)).toEqual(
    expect.arrayContaining(["count", "stop"])));
  // Saved replies offer Fork; earlier ones also Go back.
  await waitFor(() => expect(within(log).getAllByRole("button", { name: /Fork/ })).toHaveLength(2));
  expect(within(log).getAllByRole("button", { name: /Go back here/ })).toHaveLength(1);
  await user.click(within(log).getByRole("button", { name: /Go back here/ }));
  expect(calls.some((c) => c.cmd === "chat_revert")).toBe(false);
  await user.click(await screen.findByRole("button", { name: "Go back" }));
  expect(calls.find((c) => c.cmd === "chat_revert")?.args).toEqual({ id: "c1", index: 1 });
  expect(await screen.findByText(/the files could not be restored/)).toBeVisible();
  expect(screen.queryByText("STEERED")).toBeNull();
  await user.click(within(log).getByRole("button", { name: /Fork/ }));
  expect(calls.find((c) => c.cmd === "chat_fork")?.args).toEqual({ id: "c1", index: 1 });
  // The fork opens in a tab of its own (New chat, this chat, the fork).
  await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(3));
  // Compact, MCP status with reconnect, and rename, back in this chat.
  await user.click(screen.getAllByRole("tab").find((t) => t.textContent === "t")!);
  await user.type(await screen.findByRole("textbox", { name: "Message" }), "/compact{Enter}");
  expect(calls.find((c) => c.cmd === "chat_compact")?.args).toMatchObject({ id: "c1" });
  expect(await screen.findByText("Compacted the conversation")).toBeInTheDocument();
  await user.type(screen.getByRole("textbox", { name: "Message" }), "/mcp-status{Enter}");
  const servers = await screen.findByRole("list", { name: "MCP servers" });
  expect(within(servers).getByText("failed")).toBeVisible();
  await user.click(within(servers).getByRole("button", { name: "Reconnect db" }));
  expect(calls.find((c) => c.cmd === "chat_mcp_reconnect")?.args).toEqual({ id: "c1", name: "db" });
  await user.keyboard("{Escape}");
  await user.click(screen.getByRole("button", { name: "Rename chat" }));
  const name = await screen.findByRole("textbox", { name: "Chat name" });
  await user.clear(name);
  await user.type(name, "Budget review{Enter}");
  expect(calls.find((c) => c.cmd === "chat_rename")?.args).toEqual({ id: "c1", title: "Budget review" });
});

test("Chats: a new chat starts with the model and reasoning picked in its one chip", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /Choose folder/ }));
  // Only one picker in the composer.
  expect(screen.getAllByRole("button", { name: /^Model:/ })).toHaveLength(1);
  await user.click(screen.getByRole("button", { name: /^Model:/ }));
  // One Tab stop per group, the chosen option; arrow keys move through the rest.
  const models = await screen.findByRole("radiogroup", { name: "Model" });
  const radios = within(models).getAllByRole("radio");
  expect(radios.filter((r) => r.tabIndex === 0)).toHaveLength(1);
  radios[0].focus();
  await user.keyboard("{ArrowDown}");
  expect(radios[1]).toHaveFocus();
  await user.keyboard("{End}");
  expect(radios.at(-1)).toHaveFocus();
  // A model with reasoning levels keeps the picker open for them.
  await user.click(await screen.findByRole("radio", { name: /^opus/ }));
  const reasoning = await screen.findByRole("radiogroup", { name: "Reasoning" });
  await user.click(within(reasoning).getByRole("radio", { name: /^Extra high/ }));
  expect(screen.getByRole("button", { name: /^Model:/ })).toHaveTextContent("opusExtra high");
  await user.type(screen.getByRole("textbox", { name: "Message" }), "hi{Enter}");
  // One call makes the chat with its settings, so none is left without them.
  await waitFor(() => expect(calls.find((c) => c.cmd === "chat_create")?.args).toMatchObject({ model: "opus", effort: "xhigh", mcpOff: false }));
  expect(calls.some((c) => c.cmd === "chat_set_effort")).toBe(false);
});

test("Chats: an account added in Settings can be picked when Chats is shown again", async () => {
  const user = userEvent.setup();
  render(<App />);
  const nav = within(screen.getByRole("navigation", { name: "Main" }));
  await user.click(nav.getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /^Model:/ }));
  expect(await screen.findByRole("radio", { name: "Codex - cx" })).toBeVisible();
  expect(screen.queryByRole("radio", { name: "Codex - Manik-codex" })).toBeNull();
  await user.keyboard("{Escape}");
  accounts = [...accounts, { id: "c2", providerKind: "codex", name: "Manik-codex", configDir: "/home/u/codex-m", model: null, isDefault: false }];
  await openSettings("Accounts");
  await user.click(nav.getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /^Model:/ }));
  expect(await screen.findByRole("radio", { name: "Codex - Manik-codex" })).toBeVisible();
});

test("Chats: commands the AI left running show as Tasks, each with Stop", async () => {
  chatTasks = [{ id: "b1", label: "npm run dev" }, { id: "b2", label: "tail -f log" }];
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /Choose folder/ }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "start the dev server");
  await waitFor(() => expect(screen.getByRole("button", { name: "Send" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Send" }));
  await user.click(await screen.findByRole("button", { name: "Tasks 2" }));
  await user.click(within(screen.getByRole("list", { name: "Running tasks" })).getByRole("button", { name: "Stop npm run dev" }));
  expect(calls.find((c) => c.cmd === "chat_task_stop")?.args).toEqual({ id: "c1", taskId: "b1" });
  expect(await screen.findByRole("button", { name: "Tasks 1" })).toBeVisible();
});

test("a slow reply says what it is waiting for, and afterwards where the time went", async () => {
  const user = userEvent.setup();
  render(<App />);
  await user.click(within(screen.getByRole("navigation", { name: "Main" })).getByRole("button", { name: "Chats" }));
  await user.click(await screen.findByRole("button", { name: /Choose folder/ }));
  await user.type(screen.getByRole("textbox", { name: "Message" }), "slow");
  await waitFor(() => expect(screen.getByRole("button", { name: "Send" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Send" }));
  expect(await screen.findByText(/Claude is trying again \(overloaded, 529\)/)).toBeVisible();
  const note = await screen.findByText(/^Slow start:/);
  expect(note).toHaveTextContent("Claude Code and its MCP servers 31s, first answer 1m 35s.");
  expect(note).toHaveTextContent("tried again 3 times (overloaded, 529)");
  expect(note).toHaveTextContent("MCP servers not connected: hub.");
});
