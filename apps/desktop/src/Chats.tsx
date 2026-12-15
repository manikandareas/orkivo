import { useCallback, useEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { documentDir } from "@tauri-apps/api/path";
import { Popover } from "@base-ui/react/popover";
import { ArrowUp, Check, ChevronDown, FileText, FolderOpen, GitFork, Globe, ListChecks, LoaderCircle, Lock, LockOpen, Pencil, PencilLine, Plug, Plus, RefreshCw, Search, Shrink, Square, SquareTerminal, Trash2, Undo2, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { ConfirmDialog, Dialog, DialogContent, type ConfirmRequest } from "@/components/ui/dialog";
import { ConfirmAgain, ModelPicker, UpdateCli } from "@/ModelSelect";
import { FilePreview, Markdown } from "@/Markdown";
import { fileIcon } from "@/fileIcons";
import { filterItems, type MenuItem, menuOptionId, type SlashCommand, SlashMenu } from "@/SlashMenu";
import { api, baseName, type Login, loginKey, type AgentQuestion, type ChatTask, type CliChatEvent, errorMessage, type McpServerStatus, PROVIDERS, type Account, type ChatMsg, type ChatStep, type ChatWait, type CliChat, type CliChatSummary, needsReconfirm, needsUpdate, type ProviderKind, type RuntimeMode, type Skill } from "@/ipc";

const OPEN_KEY = "orkivo.chats.open";
const MCP_OFF_KEY = "orkivo.chats.mcpOff";
const NEW = "new";
const STEP_ICONS = { read: FileText, edit: PencilLine, search: Search, web: Globe, command: SquareTerminal, tool: Plug, compact: Shrink } as const;
/** An item of the bar under the composer: quiet until hovered. */
const pill = "inline-flex h-7 max-w-56 shrink-0 items-center gap-1.5 truncate rounded-md px-2 text-xs text-muted-foreground outline-none hover:bg-accent hover:text-accent-foreground focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50";

type Ask = { id: string; tool: string; step: ChatStep; detail: string; questions?: AgentQuestion[]; answer?: "allow" | "session" | "deny"; answers?: Record<string, string> };
type Pending = ChatMsg & { asks: Ask[]; waiting?: string | null };
/** Questions as the CLI sent them, kept only when they have the shape the form reads (untrusted). */
const validQuestions = (raw: unknown): AgentQuestion[] | undefined => {
  if (!Array.isArray(raw)) return undefined;
  const text = (v: unknown) => typeof v === "string";
  const ok = raw.filter((q): q is AgentQuestion => !!q && typeof q === "object" && text(q.question)
    && (q.header === undefined || q.header === null || text(q.header))
    && (q.options === undefined || q.options === null || (Array.isArray(q.options) && q.options.every((o: unknown) =>
      !!o && typeof o === "object" && text((o as { label?: unknown }).label)))));
  return ok.length ? ok : undefined;
};
/** Asked every time: leaving Plan, and Codex's extra permissions (one name for every grant). */
const ASK_EVERY_TIME = new Set(["ExitPlanMode", "Permissions"]);
/** A Skill name Codex can be asked for as `$name` (`skill_mentions` in cli_chat.rs). */
const CODEX_SKILL_NAME = /^[A-Za-z0-9_:-]{1,128}$/;

/** Accounts are read again whenever Chats is shown: one added in Settings meanwhile must be pickable. */
function useTargets(visible: boolean) {
  const [accounts, setAccounts] = useState<Account[]>([]);
  useEffect(() => { if (visible) void api.listAccounts().then(setAccounts, () => {}); }, [visible]);
  // Short: "Claude - gin", "Codex - default".
  const providerLabel = (kind: ProviderKind) => (kind === "claudeCode" ? "Claude" : "Codex");
  // Claude Code's default login comes first: it is what most people already use.
  const targets = [
    ...PROVIDERS.map((p) => ({ target: { provider: p.kind, accountId: null } as Login, label: `${providerLabel(p.kind)} - default` })),
    ...accounts.map((a) => ({ target: { provider: a.providerKind, accountId: a.id } as Login, label: `${providerLabel(a.providerKind)} - ${a.name}` })),
  ];
  const label = (t: Login) => targets.find((x) => loginKey(x.target) === loginKey(t))?.label ?? providerLabel(t.provider);
  return { targets, label };
}

/** Chats for everyday users (ADR 0020): Claude Desktop style conversations with a chosen account. */
export type ChatActivity = { open: number; working: { id: string; title: string }[] };

export function Chats({ visible, startIn, focus, onActivity, onFinished, onAsking }: {
  visible: boolean;
  startIn?: { folder: string; n: number } | null;
  /** Selects an open chat tab (from the sidebar's Working list). */
  focus?: { id: string; n: number } | null;
  onActivity?: (activity: ChatActivity) => void;
  /** A reply ended while its chat was not on screen. */
  onFinished?: (id: string, title: string, failed: boolean) => void;
  /** A chat asks the user to allow an action while it is not on screen. */
  onAsking?: (id: string, title: string) => void;
}) {
  const [open, setOpen] = useState<string[]>(() => {
    try { return JSON.parse(localStorage.getItem(OPEN_KEY) ?? "[]") as string[]; } catch { return []; }
  });
  const [selected, setSelected] = useState<string>(NEW);
  const [titles, setTitles] = useState<Record<string, string>>({});
  const [recent, setRecent] = useState<CliChatSummary[]>([]);
  // First message of a chat started from the home screen, sent by its view once it loads.
  const firstMessage = useRef(new Map<string, { text: string; files: string[] }>());
  const { targets, label } = useTargets(visible);
  // A "Chat" button elsewhere (Workspaces) opens the New chat tab with that folder chosen.
  const [startSeen, setStartSeen] = useState(0);
  if (startIn && startIn.n !== startSeen) { setStartSeen(startIn.n); setSelected(NEW); }
  const [focusSeen, setFocusSeen] = useState(0);
  if (focus && focus.n !== focusSeen) { setFocusSeen(focus.n); setSelected(focus.id); setOpen((o) => o.includes(focus.id) ? o : [...o, focus.id]); }
  const [working, setWorking] = useState<string[]>([]);
  const report = useRef(onActivity);
  useEffect(() => { report.current = onActivity; });
  useEffect(() => {
    report.current?.({ open: open.length, working: working.map((id) => ({ id, title: titles[id] ?? "Chat" })) });
  }, [open.length, working, titles]);
  const reloadRecent = useCallback(() => api.chatList().then((list) => {
    setRecent(list ?? []);
    setTitles((t) => ({ ...Object.fromEntries((list ?? []).map((c) => [c.id, c.title])), ...t }));
  }, () => {}), []);
  useEffect(() => { void reloadRecent(); }, [reloadRecent]);
  useEffect(() => { localStorage.setItem(OPEN_KEY, JSON.stringify(open)); }, [open]);

  const show = (id: string) => {
    setOpen((o) => o.includes(id) ? o : [...o, id]);
    setSelected(id);
  };
  const close = useCallback((id: string) => {
    setOpen((o) => o.filter((x) => x !== id));
    setSelected((s) => s === id ? NEW : s);
  }, []);

  return (
    <div hidden={!visible} className="flex h-full min-h-0 flex-col">
      <div className="mb-2 flex shrink-0 items-center gap-2 border-b border-border pb-1">
        <div role="tablist" aria-label="Chats" className="flex min-w-0 gap-2 overflow-x-auto p-1">
          {[NEW, ...open].map((id) => (
            <button key={id} type="button" role="tab" aria-label={id === NEW ? "New chat" : undefined} aria-selected={selected === id} title={id === NEW ? "New chat" : titles[id] ?? "Chat"}
              onClick={() => setSelected(id)}
              className={`flex max-w-52 shrink-0 items-center gap-2 px-3 py-1.5 text-sm ${selected === id ? "bg-accent text-accent-foreground" : "text-muted-foreground hover:text-foreground"}`}>
              {id === NEW && <Plus aria-hidden className="size-3.5 shrink-0" />}
              {id !== NEW && <span className="truncate">{titles[id] ?? "Chat"}</span>}
            </button>
          ))}
        </div>
        {selected !== NEW && (
          <RenameChat key={selected} id={selected} title={titles[selected] ?? "Chat"} disabled={working.includes(selected)}
            onRenamed={(title) => { setTitles((t) => ({ ...t, [selected]: title })); void reloadRecent(); }} />
        )}
        {selected !== NEW && (
          // Closing would hide its Stop and approvals while the reply runs on.
          <Button variant="ghost" size="icon" className="shrink-0" aria-label={`Close ${titles[selected] ?? "chat"} tab`}
            disabled={working.includes(selected)}
            title={working.includes(selected) ? "Stop the reply to close this tab" : "Close tab (the chat is kept)"}
            onClick={() => { void api.chatClose(selected).catch(() => {}); close(selected); }}><X aria-hidden /></Button>
        )}
      </div>
      <div className="min-h-0 flex-1">
        {selected === NEW && (
          <Home key={startSeen} initialFolder={startIn?.folder ?? null} visible={visible} targets={targets} recent={recent} label={label}
            onOpen={show}
            onStart={(id, text, files) => { firstMessage.current.set(id, { text, files }); show(id); }}
            onDeleted={(id) => { close(id); void reloadRecent(); }} />
        )}
        {open.map((id) => (
          <ChatView key={id} id={id} title={titles[id]} visible={visible && selected === id} jump={focus?.id === id ? focusSeen : 0} label={label} targets={targets}
            takeFirst={() => { const f = firstMessage.current.get(id); firstMessage.current.delete(id); return f; }}
            onTitle={(title) => setTitles((t) => t[id] === title ? t : { ...t, [id]: title })}
            onSaved={() => void reloadRecent()}
            onFork={(forked) => { setTitles((t) => ({ ...t, [forked.id]: forked.title })); show(forked.id); void reloadRecent(); }}
            onWorking={(busy) => setWorking((w) => busy ? (w.includes(id) ? w : [...w, id]) : w.filter((x) => x !== id))}
            onDone={(title, failed, seen) => { if (!seen) onFinished?.(id, title, failed); }}
            onAsk={(seen) => { if (!seen) onAsking?.(id, titles[id] ?? "Chat"); }}
            onMissing={() => close(id)} />
        ))}
      </div>
    </div>
  );
}

function Home({ initialFolder, visible, targets, recent, label, onOpen, onStart, onDeleted }: {
  initialFolder: string | null;
  visible: boolean;
  targets: { target: Login; label: string }[];
  recent: CliChatSummary[];
  label: (t: Login) => string;
  onOpen: (id: string) => void;
  onStart: (id: string, text: string, files: string[]) => void;
  onDeleted: (id: string) => void;
}) {
  const [key, setKey] = useState("");
  // The model and its level belong to the account they were picked for: another account (also
  // one taking over when the picked one is removed) starts from its own default.
  const [pick, setPick] = useState({ key: "", model: "", effort: "" });
  const [folder, setFolder] = useState<string | null>(initialFolder);
  // Default: the user's Documents folder (Windows, macOS and Linux), still changeable.
  useEffect(() => {
    if (initialFolder) return;
    void documentDir().then((dir) => { if (dir) setFolder((f) => f ?? dir); }, () => {});
  }, [initialFolder]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  // Remembered for the next new chat.
  const [mcpOff, setMcpOff] = useState(() => localStorage.getItem(MCP_OFF_KEY) === "1");
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  const chosen = targets.find((t) => loginKey(t.target) === key)?.target ?? targets[0]?.target;
  const picked = chosen && pick.key === loginKey(chosen) ? pick : { model: "", effort: "" };
  const { model, effort } = picked;
  const toggleMcp = (off: boolean) => { setMcpOff(off); localStorage.setItem(MCP_OFF_KEY, off ? "1" : "0"); };

  const start = async (text: string, files: string[]) => {
    if (!chosen) return false;
    // Required: files the AI creates are saved there.
    if (!folder) { setError("Choose a folder first: files the AI creates are saved there."); return false; }
    setBusy(true);
    setError("");
    try {
      const chat = await api.chatCreate(chosen.provider, chosen.accountId, model, folder, { effort, mcpOff: mcpOff && chosen.provider === "claudeCode" });
      onStart(chat.id, text, files);
      return true;
    } catch (failure) {
      setError(errorMessage(failure));
      return false;
    } finally {
      setBusy(false);
    }
  };
  const pickFolder = async () => {
    const dir = await api.pickFolder().catch(() => null);
    if (dir) setFolder(dir);
  };

  return (
    <div className="flex h-full flex-col items-center overflow-y-auto px-4">
      <div className="mx-auto flex w-full max-w-2xl flex-1 flex-col justify-center gap-6 py-10">
        <h2 className="text-center font-heading text-3xl font-semibold">What can I help you with?</h2>
        {chosen && <ModelPicker targets={targets} target={chosen} model={model} onModel={(m) => setPick({ key: loginKey(chosen), model: m, effort: "" })}
          effort={effort} onEffort={(e) => setPick({ key: loginKey(chosen), model, effort: e })} onTarget={(t) => setKey(loginKey(t))}>
          {(modelChip) => (
            <Composer visible={visible} busy={busy} autoFocus onSend={start} blocked={folder ? undefined : "Choose a folder first"} placeholder="Ask anything  / for commands and skills, @ for files"
              model={modelChip} context={{ provider: chosen.provider, accountId: chosen.accountId, folder }}
              commands={chosen.provider === "claudeCode" ? [mcpCommand(mcpOff, toggleMcp)] : []}
              footer={<>
                <button type="button" className={`${pill} ${folder ? "" : "text-foreground ring-1 ring-brand"}`}
                  title={folder ?? "Required: the folder where the AI reads and saves files"} onClick={() => void pickFolder()}>
                  <FolderOpen aria-hidden className="size-3.5 shrink-0" />{folder ? baseName(folder) : "Choose folder *"}
                </button>
                {chosen.provider === "claudeCode" && mcpOff && <McpToggle off onChange={toggleMcp} />}
              </>} />
          )}
        </ModelPicker>}
        {error && <p role="alert" className="text-center text-sm text-destructive">{error}</p>}
        <p className="text-center text-xs text-muted-foreground">
          The AI works with files in the chat's folder and asks before changing anything. It can search the web and use your connected tools such as Databases.
        </p>
        {recent.length > 0 && (
          <section aria-label="Recent chats" className="grid gap-1">
            <h3 className="px-1 text-sm font-medium text-muted-foreground">Recent chats</h3>
            <ul className="grid">
              {recent.slice(0, 20).map((c) => (
                <li key={c.id} className="group flex items-center gap-2 rounded-lg px-2 py-1.5 text-sm hover:bg-accent">
                  <button type="button" className="min-w-0 flex-1 truncate text-left" onClick={() => onOpen(c.id)}>{c.title}</button>
                  <span className="shrink-0 text-xs text-muted-foreground">{label(c)} · {new Date(c.updatedAt).toLocaleDateString()}</span>
                  <Button variant="ghost" size="icon" aria-label={`Delete ${c.title}`} title="Delete chat" className="opacity-60 group-hover:opacity-100"
                    onClick={() => setConfirm({
                      title: `Delete "${c.title}"?`,
                      description: "The conversation is removed from Orkivo. Files in its folder are not touched.",
                      action: "Delete",
                      run: async () => {
                        try { await api.chatDelete(c.id); onDeleted(c.id); } catch (failure) { setError(errorMessage(failure)); }
                      },
                    })}><Trash2 aria-hidden /></Button>
                </li>
              ))}
            </ul>
          </section>
        )}
      </div>
      <ConfirmDialog request={confirm} onCancel={() => setConfirm(null)} />
    </div>
  );
}

/** `/mcp` (Claude Code): MCP servers on or off for the chat, in a new chat and an open one alike. */
const mcpCommand = (off: boolean, set: (off: boolean) => void, disabled?: boolean): SlashCommand =>
  ({ name: "mcp", description: off ? "Turn MCP servers on" : "Turn MCP servers off for a faster start", disabled, run: () => set(!off) });

/** Claude starts the account's MCP servers before a chat's first reply; turning them off makes it start sooner. */
function PlanToggle({ plan, disabled, onChange }: { plan: boolean; disabled?: boolean; onChange: (plan: boolean) => void }) {
  return (
    <button type="button" aria-pressed={plan} disabled={disabled} className={`${pill} ${plan ? "bg-accent text-accent-foreground" : ""}`} onClick={() => onChange(!plan)}
      title={plan ? "Plan is on: the AI plans and changes nothing. Turn it off, or allow the plan when asked, to carry it out" : "Turn on to have the AI plan first, without changing anything"}>
      <ListChecks aria-hidden className="size-3.5 shrink-0" />Plan
    </button>
  );
}

function McpToggle({ off, disabled, onChange }: { off: boolean; disabled?: boolean; onChange: (off: boolean) => void }) {
  return (
    <button type="button" disabled={disabled} className={pill} onClick={() => onChange(!off)}
      title={off ? "MCP servers are off: the first reply starts sooner, but the AI cannot use tools such as Databases" : "MCP servers start before the first reply. Turn them off for a faster start when you don't need tools such as Databases"}>
      <Plug aria-hidden className="size-3.5 shrink-0" />{off ? "MCP off" : "MCP on"}
    </button>
  );
}

/** Commands and tasks the AI left running (dev servers, watchers); each can be stopped. Shown only while there are some. */
function TasksButton({ chatId, visible, busy }: { chatId: string; visible: boolean; busy: boolean }) {
  const [tasks, setTasks] = useState<ChatTask[]>([]);
  const [open, setOpen] = useState(false);
  const [error, setError] = useState("");
  // Only the newest answer counts: a slow poll must not bring back tasks a later one no longer has.
  const asked = useRef(0);
  const refresh = useCallback(() => {
    const n = ++asked.current;
    const show = (list: ChatTask[]) => { if (n === asked.current) setTasks(list); };
    void api.chatTasks(chatId).then(show, () => show([]));
  }, [chatId]);
  useEffect(() => {
    if (!visible) return;
    refresh();
    const timer = setInterval(refresh, 3000);
    return () => clearInterval(timer);
  }, [visible, busy, refresh]);
  const stop = (taskId?: string) => {
    setError("");
    void api.chatTaskStop(chatId, taskId).catch((e) => setError(errorMessage(e))).finally(refresh);
  };
  if (tasks.length === 0) return null;
  return (
    <Popover.Root open={open} onOpenChange={setOpen}>
      <Popover.Trigger className={pill}
        title="Commands and tasks the AI left running. They end when you stop them, delete the chat or quit Orkivo">
        <LoaderCircle aria-hidden className="mr-1 inline size-3.5 animate-spin" />Tasks {tasks.length}
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Positioner side="top" align="start" sideOffset={8} className="z-50">
          <Popover.Popup aria-label="Running tasks" className="w-80 rounded-lg border bg-background p-2 shadow-md outline-none">
            <ul aria-label="Running tasks" className="flex flex-col gap-1">
              {tasks.map((t) => (
                <li key={t.id} className="flex items-center gap-2 text-xs">
                  <span className="min-w-0 flex-1 truncate font-mono" title={t.label}>{t.label}</span>
                  <Button size="sm" variant="outline" aria-label={`Stop ${t.label}`} onClick={() => stop(t.id)}>Stop</Button>
                </li>
              ))}
            </ul>
            {tasks.length > 1 && <Button size="sm" variant="ghost" className="mt-1 w-full" onClick={() => stop()}>Stop all</Button>}
            {error && <p role="alert" className="mt-1 text-xs text-destructive">{error}</p>}
          </Popover.Popup>
        </Popover.Positioner>
      </Popover.Portal>
    </Popover.Root>
  );
}

const MODES: { mode: RuntimeMode; label: string; title: string }[] = [
  { mode: "approval-required", label: "Ask first", title: "Asks before running commands or editing files" },
  { mode: "auto-accept-edits", label: "Accept edits", title: "Edits files in the chat folder without asking; asks for anything else" },
  { mode: "auto", label: "Auto", title: "The provider's own reviewer decides what needs your OK" },
  { mode: "full-access", label: "Full access", title: "No sandbox and no questions: the AI can change anything your account can" },
];

/** How much the AI may do without asking; Full access asks for confirmation first. */
function ModeSelect({ mode, disabled, onChange }: { mode: RuntimeMode; disabled?: boolean; onChange: (mode: RuntimeMode, confirmed: boolean) => void }) {
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  const current = MODES.find((m) => m.mode === mode) ?? MODES[0];
  return (
    <>
      <span className="relative inline-flex shrink-0 items-center text-muted-foreground hover:text-accent-foreground">
      {mode === "full-access"
        ? <LockOpen aria-hidden className="pointer-events-none absolute left-2 size-3.5" />
        : <Lock aria-hidden className="pointer-events-none absolute left-2 size-3.5" />}
      <select aria-label="Permissions" title={current.title} disabled={disabled} value={mode} className={`${pill} appearance-none bg-transparent pr-6 pl-7`}
        onChange={(e) => {
          const next = e.target.value as RuntimeMode;
          if (next !== "full-access") { onChange(next, false); return; }
          setConfirm({
            title: "Give this chat full access?",
            description: "The AI runs commands and changes files anywhere your account can, without a sandbox and without asking. Use it only for work you trust.",
            action: "Give full access",
            run: () => onChange(next, true),
          });
        }}>
        {MODES.map((m) => <option key={m.mode} value={m.mode}>{m.label}</option>)}
      </select>
      <ChevronDown aria-hidden className="pointer-events-none absolute right-1.5 size-3.5" />
      </span>
      <ConfirmDialog request={confirm} onCancel={() => setConfirm(null)} />
    </>
  );
}

/** Message box with attachments (📎 or drag and drop); `onSend` resolves true when sent. */
function Composer({ visible, busy, onSend, onSteer, onStop, footer, model, placeholder, autoFocus, blocked, commands = [], context }: {
  visible: boolean;
  /** What `/` lists before the account's Skills. */
  commands?: SlashCommand[];
  /** Whose Skills `/` lists, and the folder `@` searches. */
  context?: { provider: ProviderKind; accountId: string | null; folder: string | null };
  /** While busy: sends the text to the running reply (no attachments). */
  onSteer?: (text: string) => Promise<boolean>;
  /** Why sending is not possible yet (Send is disabled and shows it). */
  blocked?: string;
  /** Who answers, the model and its reasoning: one chip beside the send button. */
  model?: ReactNode;
  busy: boolean;
  onSend: (text: string, files: string[]) => Promise<boolean> | boolean;
  onStop?: () => void;
  /** The bar under the box: the chat's folder and settings. */
  footer?: ReactNode;
  placeholder: string;
  autoFocus?: boolean;
}) {
  const [draft, setDraft] = useState("");
  const [files, setFiles] = useState<string[]>([]);
  const [dragging, setDragging] = useState(false);
  const box = useRef<HTMLTextAreaElement>(null);
  const [caret, setCaret] = useState(0);
  // Esc hides the menu until the text changes.
  // Closed by Escape until the text changes; hidden while the box has no focus.
  const [escaped, setEscaped] = useState(false);
  const [blurred, setBlurred] = useState(false);
  const [active, setActive] = useState(0);
  const [skills, setSkills] = useState<{ key: string; list: Skill[] | null }>({ key: "", list: null });
  const [found, setFound] = useState<{ key: string; files: string[] } | null>(null);
  // `/` opens only as the first word, where Claude Code reads a Skill; `@` anywhere before the caret.
  const slash = /^\/(\S*)$/.exec(draft)?.[1];
  const at = slash === undefined ? /(?:^|\s)@([^\s@]*)$/.exec(draft.slice(0, caret))?.[1] : undefined;
  const provider = context?.provider;
  const accountId = context?.accountId ?? null;
  const folder = context?.folder ?? null;
  const skillKey = provider ? `${provider}/${accountId ?? ""}/${folder ?? ""}` : "";
  const slashOpen = slash !== undefined;
  // Read once per account and folder while the composer lives.
  const asked = useRef("");
  useEffect(() => {
    if (!slashOpen || !provider || asked.current === skillKey) return;
    asked.current = skillKey;
    // An answer for an account or folder left meanwhile is dropped.
    const done = (list: Skill[]) => { if (asked.current === skillKey) setSkills({ key: skillKey, list }); };
    void api.chatSkills(provider, accountId, folder).then(done, () => done([]));
  }, [slashOpen, provider, accountId, folder, skillKey]);
  const fileKey = `${folder ?? ""}\n${at ?? ""}`;
  useEffect(() => {
    if (at === undefined || !folder) return;
    // A slower answer for an earlier query or folder must not replace a newer one.
    let current = true;
    const show = (files: string[]) => { if (current) setFound({ key: fileKey, files }); };
    const t = window.setTimeout(() => void api.chatFiles(folder, at).then(show, () => show([])), 120);
    return () => { current = false; window.clearTimeout(t); };
  }, [at, folder, fileKey]);

  const put = (text: string, cursor: number) => {
    setDraft(text);
    setCaret(cursor);
    requestAnimationFrame(() => { box.current?.focus(); box.current?.setSelectionRange(cursor, cursor); });
  };
  type Entry = MenuItem & { pick: () => void };
  let entries: Entry[] = [];
  let empty = "";
  let loading = false;
  if (slash !== undefined) {
    const own = new Set(commands.map((c) => c.name));
    const listed = skills.key === skillKey ? skills.list : null;
    entries = filterItems<Entry>([
      ...commands.map((c) => ({ key: `cmd:${c.name}`, label: `/${c.name}`, description: c.description, group: "Commands", disabled: c.disabled, // No refocus: a command may open a dialog, which takes the focus.
        pick: () => { setDraft(""); setCaret(0); c.run(); } })),
      // Codex marks a Skill with `$name` (the backend sends it as a Skill); Claude Code reads `/name`.
      ...(listed ?? []).filter((k) => !own.has(k.name)).map((k) => {
        const text = provider === "codex" ? `$${k.name} ` : `/${k.name} `;
        // Codex finds a Skill by a `$name` word (letters, digits, - _ :), as the core reads it.
        const unusable = provider === "codex" && !CODEX_SKILL_NAME.test(k.name);
        return { key: `skill:${k.source}:${k.origin ?? ""}:${k.name}`, label: `/${k.name}`,
          description: unusable ? "Its name has characters Codex cannot use in a $name mention." : k.description, group: "Skills",
          badge: k.source === "plugin" ? k.origin?.split("@")[0] : k.source === "project" ? "project" : null,
          disabled: busy || unusable, pick: () => put(text, text.length) };
      }),
    ], `/${slash}`).slice(0, 60);
    loading = !!provider && !listed;
    empty = loading ? "Loading skills…" : "No command or skill matches.";
  } else if (at !== undefined && folder) {
    const list = found?.key === fileKey ? found.files : null;
    entries = (list ?? []).map((f) => ({ key: `file:${f}`, label: f, group: "Files", icon: fileIcon(f), pick: () => {
      // The whole word is replaced, also what follows the cursor (`@app|.tsx`).
      const start = caret - at.length - 1;
      const end = caret + (/^\S*/.exec(draft.slice(caret))?.[0].length ?? 0);
      // Quoted when it has spaces, so the AI reads one path (as Claude Code writes `@"a b"`).
      const mention = /\s/.test(f) ? `@"${f}"` : `@${f}`;
      const rest = draft.slice(end).replace(/^\s*/, "");
      put(`${draft.slice(0, start)}${mention} ${rest}`, start + mention.length + 1);
    } }));
    loading = !list;
    empty = list ? "No file matches." : "Searching…";
  }
  const menuOpen = !escaped && !blurred && (slash !== undefined || (at !== undefined && !!folder));
  const current = Math.min(active, Math.max(0, entries.length - 1));
  const edit = (text: string, cursor: number) => { setDraft(text); setCaret(cursor); setEscaped(false); setActive(0); };
  const add = (paths: string[]) => setFiles((f) => [...f, ...paths.filter((p) => !f.includes(p))].slice(0, 10));
  useEffect(() => {
    if (!visible) return;
    let unlisten: (() => void) | undefined;
    let gone = false;
    try {
      void getCurrentWebview().onDragDropEvent((event) => {
        const p = event.payload;
        if (p.type === "enter" || p.type === "over") setDragging(true);
        else if (p.type === "leave") setDragging(false);
        else if (p.type === "drop") { setDragging(false); add(p.paths); }
      }).then((stop) => { if (gone) stop(); else unlisten = stop; }, () => {});
    } catch { /* not running inside Tauri (tests) */ }
    return () => { gone = true; unlisten?.(); };
  }, [visible]);

  const steering = busy && !!onSteer;
  // Enter while sending is not possible says why (the Send button only shows it on hover).
  const [triedBlocked, setTriedBlocked] = useState(false);
  const send = async () => {
    if (steering && draft.trim() && files.length === 0) {
      const text = draft.trim();
      setDraft("");
      if (!(await onSteer(text))) restore(text, []);
      return;
    }
    if (blocked) { setTriedBlocked(true); return; }
    if (busy || (!draft.trim() && files.length === 0)) return;
    const [text, attached] = [draft.trim(), files];
    setDraft("");
    setFiles([]);
    if (!(await onSend(text, attached))) restore(text, attached);
  };
  // A message that did not go out comes back, before anything typed or attached meanwhile.
  const restore = (text: string, attached: string[]) => {
    setDraft((d) => (d.trim() ? `${text}\n${d}` : text));
    setFiles((f) => [...attached, ...f.filter((x) => !attached.includes(x))]);
  };
  const onKey = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    // An input method still composing (WebKit on macOS reports some of it only as key 229).
    const composing = e.nativeEvent.isComposing || e.keyCode === 229;
    if (menuOpen && !composing) {
      if ((e.key === "ArrowDown" || e.key === "ArrowUp") && entries.length) {
        e.preventDefault();
        setActive((current + (e.key === "ArrowDown" ? 1 : -1) + entries.length) % entries.length);
        return;
      }
      // Nothing matched: Enter sends the text as written (the provider may know the command).
      if (((e.key === "Enter" && !e.shiftKey) || e.key === "Tab") && entries[current]) {
        e.preventDefault();
        if (!entries[current].disabled) entries[current].pick();
        return;
      }
      if (e.key === "Escape") { e.preventDefault(); setEscaped(true); return; }
      // Still loading: Enter would send `/ti` or `@app` before its match shows.
      if (e.key === "Enter" && !e.shiftKey && loading) { e.preventDefault(); return; }
    }
    if (e.key === "Enter" && !e.shiftKey && !composing) {
      e.preventDefault();
      void send();
    }
  };

  return (
    <div className="flex w-full flex-col gap-1">
      <form aria-label="Message composer" onSubmit={(e) => { e.preventDefault(); void send(); }}
        className={`relative flex w-full flex-col rounded-xl border bg-card shadow-sm transition-shadow focus-within:ring-2 focus-within:ring-ring/30 ${dragging ? "ring-2 ring-primary" : ""}`}>
        {dragging && <div className="pointer-events-none absolute inset-0 z-10 grid place-items-center bg-primary/10 text-sm font-medium">Drop files to attach</div>}
        {files.length > 0 && (
          <ul aria-label="Attachments" className="flex flex-wrap gap-1.5 px-3 pt-3">
            {files.map((f) => (
              <li key={f} title={f} className="flex max-w-56 items-center gap-1 rounded-md border bg-muted px-2 py-1 text-xs">
                <FileText aria-hidden className="size-3.5 shrink-0" /><span className="truncate">{baseName(f)}</span>
                <button type="button" aria-label={`Remove ${baseName(f)}`} className="rounded p-0.5 hover:bg-background" onClick={() => setFiles((x) => x.filter((y) => y !== f))}><X aria-hidden className="size-3" /></button>
              </li>
            ))}
          </ul>
        )}
        {menuOpen && <SlashMenu id="composer-menu" label={slash !== undefined ? "Commands and skills" : "Files"} items={entries} active={current} empty={empty}
          onPick={(item) => (item as Entry).pick()} onHover={setActive} />}
        <textarea ref={box} aria-label="Message" rows={Math.min(10, Math.max(2, draft.split("\n").length))} value={draft} autoFocus={autoFocus}
          aria-autocomplete="list" aria-controls={menuOpen ? "composer-menu" : undefined}
          aria-activedescendant={menuOpen && entries[current] ? menuOptionId(current) : undefined}
          onChange={(e) => edit(e.target.value, e.target.selectionStart)} onSelect={(e) => setCaret(e.currentTarget.selectionStart)}
          onBlur={() => setBlurred(true)} onFocus={() => setBlurred(false)} onKeyDown={onKey} placeholder={placeholder}
          className="max-h-72 w-full resize-none bg-transparent px-4 pt-4 pb-1 text-[15px] leading-relaxed outline-none placeholder:text-muted-foreground" />
        <div className="flex min-w-0 items-center gap-1 px-2 pb-2">
          <Button type="button" variant="ghost" size="icon" className="shrink-0 rounded-full" aria-label="Attach files" title="Attach files (or drag them here)"
            onClick={() => void api.chatPickFiles().then(add, () => {})}><Plus aria-hidden /></Button>
          <span className="min-w-2 flex-1" />
          {model}
          {steering && <Button type="submit" size="icon" variant="outline" className="shrink-0 rounded-full" aria-label="Send to the running reply"
            title={files.length > 0 ? "Attach files after the reply ends" : "Send now: the AI reads it while it works (Enter)"}
            disabled={!draft.trim() || files.length > 0}><ArrowUp aria-hidden /></Button>}
          {busy && onStop
            ? <Button type="button" size="icon" variant="destructive" className="shrink-0 rounded-full" aria-label="Stop" title="Stop the reply" onClick={onStop}><Square aria-hidden /></Button>
            : <Button type="submit" size="icon" className="shrink-0 rounded-full" aria-label="Send" title={blocked ?? "Send (Enter)"} disabled={busy || !!blocked || (!draft.trim() && files.length === 0)}><ArrowUp aria-hidden /></Button>}
        </div>
      </form>
      {triedBlocked && blocked && <p role="status" className="px-3 text-xs text-muted-foreground">{blocked}</p>}
      {footer && <div role="group" aria-label="Chat settings" className="flex min-w-0 flex-wrap items-center gap-0.5 px-1">{footer}</div>}
    </div>
  );
}

function ChatView({ id, title, visible, jump = 0, label, targets, takeFirst, onTitle, onSaved, onFork, onMissing, onWorking, onDone, onAsk }: {
  id: string;
  /** The tab's title: the chat's name, also after a rename from the tab bar. */
  title?: string;
  visible: boolean;
  /** Changes when a notification asks to show this chat; it then scrolls to the end. */
  jump?: number;
  label: (t: Login) => string;
  targets: { target: Login; label: string }[];
  takeFirst: () => { text: string; files: string[] } | undefined;
  onTitle: (title: string) => void;
  onSaved: () => void;
  /** A fork of this chat was made; open it. */
  onFork?: (chat: CliChat) => void;
  onMissing: () => void;
  onWorking?: (busy: boolean) => void;
  /** `seen`: the chat was on screen when the reply ended. */
  onDone?: (title: string, failed: boolean, seen: boolean) => void;
  /** An action waits for Allow / Deny; `seen` as for onDone. */
  onAsk?: (seen: boolean) => void;
}) {
  const [chat, setChat] = useState<CliChat | null>(null);
  const [pending, setPending] = useState<Pending | null>(null);
  const [error, setError] = useState("");
  const [reconfirm, setReconfirm] = useState(false);
  const [outdated, setOutdated] = useState(false);
  const [notice, setNotice] = useState("");
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  const [panel, setPanel] = useState<"mcp" | "memory" | null>(null);
  const [compacting, setCompacting] = useState(false);
  const end = useRef<HTMLDivElement>(null);
  // The streaming reply, also read outside state updates (a steer moves it into the chat).
  const live = useRef<Pending | null>(null);
  const update = useCallback((next: Pending | null) => { live.current = next; setPending(next); }, []);
  // Tools the user allowed for the rest of this chat while Orkivo is open.
  const allowed = useRef(new Set<string>());
  // Parent callbacks change every render; the load runs once per chat.
  const parent = useRef({ onTitle, onMissing, onSaved, takeFirst, onWorking, onDone, onAsk, visible, title });
  useEffect(() => { parent.current = { onTitle, onMissing, onSaved, takeFirst, onWorking, onDone, onAsk, visible, title }; });

  const onEvent = useCallback((ev: CliChatEvent) => {
    const p = live.current;
    if (!p) return;
    if (ev.kind === "steer") {
      // The reply so far and the message become part of the chat; the next reply streams on.
      const done: ChatMsg = { role: "assistant", text: p.text, steps: p.steps, error: null };
      setChat((c) => c && { ...c, messages: [...c.messages, done, { role: "user", text: ev.text, steps: [], error: null }] });
      // Requests still waiting for an answer stay: the reply waits for them.
      update({ role: "assistant", text: "", steps: [], error: null, asks: p.asks.filter((a) => a.answer === undefined) });
      return;
    }
    if (ev.kind === "text") return update({ ...p, text: p.text + ev.text });
    if (ev.kind === "step") return update({ ...p, steps: [...p.steps, ev.step] });
    if (ev.kind === "waiting") return update({ ...p, waiting: ev.text });
    if (!allowed.current.has(ev.tool) || ev.questions) parent.current.onAsk?.(parent.current.visible && document.hasFocus());
    // "Allow in this session" answers later requests for the same tool by itself (never questions).
    if (allowed.current.has(ev.tool) && !ev.questions) {
      void api.chatPermission(ev.id, true).catch(() => {});
      return update({ ...p, asks: [...p.asks, { id: ev.id, tool: ev.tool, step: ev.step, detail: ev.detail, answer: "session" }] });
    }
    update({ ...p, asks: [...p.asks, { id: ev.id, tool: ev.tool, step: ev.step, detail: ev.detail, questions: validQuestions(ev.questions) }] });
  }, [update]);

  /** Streams one run (a reply or a compaction) into `pending`, then shows the saved chat. False
   * when the call was refused: the chat kept nothing of it, so the composer gets the message back. */
  const run = useCallback(async (title: string, call: () => Promise<CliChat>) => {
    setError("");
    setNotice("");
    setReconfirm(false);
    setOutdated(false);
    update({ role: "assistant", text: "", steps: [], error: null, asks: [] });
    parent.current.onWorking?.(true);
    let failed = false;
    let kept = true;
    try {
      const saved = await call();
      setChat(saved);
      title = saved.title;
      failed = !!saved.messages.at(-1)?.error;
      parent.current.onTitle(saved.title);
      parent.current.onSaved();
    } catch (failure) {
      failed = true;
      kept = false;
      setError(errorMessage(failure));
      setReconfirm(needsReconfirm(failure));
      setOutdated(needsUpdate(failure));
      void api.chatGet(id).then(setChat, () => {});
    } finally {
      update(null);
      parent.current.onWorking?.(false);
      parent.current.onDone?.(title, failed, parent.current.visible && document.hasFocus());
    }
    return kept;
  }, [id, update]);

  const send = useCallback(async (base: CliChat, text: string, files: string[]) => {
    setChat({ ...base, messages: [...base.messages, { role: "user", text, steps: [], error: null, attachments: files.map(baseName) }] });
    // The tab's name, also after a rename there; read when sent, so a rename never reloads the chat.
    return run(parent.current.title ?? base.title, () => api.chatSend(id, text, files, onEvent));
  }, [id, run, onEvent]);

  // Going back or forking runs once at a time, and the chat takes no message meanwhile: a second
  // click would fork twice, and a message would land in the timeline being cut.
  const [acting, setActing] = useState(false);
  const act = (work: () => Promise<unknown>) => {
    if (acting) return;
    setActing(true);
    void work().finally(() => setActing(false));
  };

  const steer = async (text: string) => {
    try {
      await api.chatSteer(id, text);
      return true;
    } catch (failure) {
      setError(errorMessage(failure));
      return false;
    }
  };

  const revert = (index: number) => setConfirm({
    title: "Go back to this reply?",
    description: chat?.provider === "claudeCode"
      ? "Later messages are removed and the AI forgets them. Files Claude changed since then are restored too, if this chat's Claude is still running."
      : "Later messages are removed and the AI forgets them. Files stay as they are.",
    action: "Go back",
    run: () => act(() => api.chatRevert(id, index).then((r) => {
      allowed.current.clear();
      setChat(r.chat);
      setNotice(r.filesRestored === false ? "The conversation went back, but the files could not be restored: this chat's Claude had stopped, or that part of the chat has no file checkpoint." : "");
      parent.current.onSaved();
    }, (e) => setError(errorMessage(e)))),
  });
  const fork = (index: number) => act(() => api.chatFork(id, index).then((forked) => onFork?.(forked), (e) => setError(errorMessage(e))));

  useEffect(() => {
    void api.chatGet(id).then((c) => {
      setChat(c);
      parent.current.onTitle(c.title);
      const first = parent.current.takeFirst();
      if (first) void send(c, first.text, first.files);
    }, () => parent.current.onMissing());
  }, [id, send]);
  // Also when the tab is shown: a chat opened in the background could not scroll while hidden.
  useEffect(() => { if (visible) end.current?.scrollIntoView?.({ block: "end" }); }, [visible, chat?.messages.length, pending?.text, pending?.steps.length, pending?.asks.length]);
  // Shown or opened from a notification: scroll again once images and charts have laid out.
  useEffect(() => {
    if (!visible) return;
    const t = window.setTimeout(() => end.current?.scrollIntoView?.({ block: "end" }), 400);
    return () => window.clearTimeout(t);
  }, [visible, jump, chat]);

  const answer = (ask: Ask, choice: NonNullable<Ask["answer"]>, answers?: Record<string, string>) => {
    if (choice === "session" && !ASK_EVERY_TIME.has(ask.tool)) allowed.current.add(ask.tool);
    const mark = (answer: Ask["answer"]) => {
      const p = live.current;
      if (p) update({ ...p, asks: p.asks.map((a) => a.id === ask.id ? { ...a, answer, answers: answer && answers } : a) });
    };
    mark(choice);
    // Refused (e.g. an answer too long): the request is still open, so it can be answered again.
    void api.chatPermission(ask.id, choice !== "deny", answers).catch((e) => { mark(undefined); setError(errorMessage(e)); });
  };

  // Stable, so streaming re-renders do not mint new preview URLs (the server keeps at most 64).
  const previewFile = useCallback((path: string) => api.chatFilePreview(id, path), [id]);
  // Hidden, not unmounted: drafts, attachments and open forms survive switching tabs.
  if (!chat) return <p hidden={!visible} className="p-4 text-sm text-muted-foreground">Loading…</p>;
  const messages = chat.messages;
  // Claude cannot resume before a compaction; Codex cannot split a turn a message joined.
  const lastCompact = messages.reduce((last, m, i) => m.steps.some((st) => st.kind === "compact") ? i : last, -1);
  const canGoBack = (i: number) => {
    const m = messages[i];
    if (m.role !== "assistant" || !m.turnId || pending) return false;
    if (chat.provider === "claudeCode") return i >= lastCompact;
    const next = messages.slice(i + 1).find((x) => x.role === "assistant");
    return !next || next.turnId !== m.turnId;
  };
  // "Allow in this session" holds only for the mode, Plan and account it was given under.
  const reset = (c: CliChat) => { allowed.current.clear(); setChat(c); };
  const setPlan = (plan: boolean) => void api.chatSetPlan(id, plan).then(reset, (e) => setError(errorMessage(e)));
  const setMcpOff = (off: boolean) => void api.chatSetMcpOff(id, off).then(setChat, (e) => setError(errorMessage(e)));
  const commands: SlashCommand[] = [
    { name: "plan", description: chat.plan ? "Turn Plan off" : "Plan first, without changing anything", disabled: !!pending, run: () => setPlan(!chat.plan) },
    ...(chat.provider === "claudeCode" ? [mcpCommand(!!chat.mcpOff, setMcpOff, !!pending)] : []),
    { name: "compact", description: "Summarize the conversation so far, so long chats stay fast", disabled: !!pending || !chat.session,
      run: () => { setCompacting(true); void run(title ?? chat.title, () => api.chatCompact(id, onEvent)).finally(() => setCompacting(false)); } },
    { name: "mcp-status", description: "MCP servers: their state, and reconnect", run: () => setPanel("mcp") },
    { name: "memory", description: `Project memory (${chat.provider === "claudeCode" ? "CLAUDE.md" : "AGENTS.md"}) shared by this folder`, run: () => setPanel("memory") },
  ];
  return (
    <section hidden={!visible} aria-label={`Chat: ${title ?? chat.title}`} className="flex h-full min-h-0 flex-col">
      <div role="log" aria-label="Messages" className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        <FilePreview.Provider value={previewFile}>
        <div className="flex flex-col gap-6 px-4 py-6">
          {messages.length === 0 && !pending && <p className="py-16 text-center text-muted-foreground">Ask anything. Press Enter to send, Shift+Enter for a new line.</p>}
          {messages.map((m, i) => <Bubble key={i} message={m} actions={canGoBack(i) && (
            <div className="flex gap-1 opacity-60 hover:opacity-100 focus-within:opacity-100">
              <Button type="button" variant="ghost" size="sm" disabled={acting} title="Start a new chat that continues from this reply" onClick={() => fork(i)}><GitFork aria-hidden /> Fork</Button>
              {i < messages.length - 1 && <Button type="button" variant="ghost" size="sm" disabled={acting} title="Remove the later messages; the AI forgets them" onClick={() => revert(i)}><Undo2 aria-hidden /> Go back here</Button>}
            </div>
          )} />)}
          {pending && <Bubble message={pending} waiting={pending.waiting} streaming asks={pending.asks} onAnswer={answer} />}
          <div ref={end} />
        </div>
        </FilePreview.Provider>
      </div>
      {error && <p role="alert" className="shrink-0 py-1 text-center text-sm text-destructive">{error}</p>}
      {notice && <p role="status" className="shrink-0 py-1 text-center text-sm text-muted-foreground">{notice}</p>}
      <ConfirmDialog request={visible ? confirm : null} onCancel={() => setConfirm(null)} />
      {reconfirm && <p className="shrink-0 text-center"><ConfirmAgain provider={chat.provider} onDone={() => { setError(""); setReconfirm(false); }} /></p>}
      {outdated && <p className="shrink-0 text-center"><UpdateCli provider={chat.provider} onDone={() => { setError(""); setOutdated(false); }} /></p>}
      <div className="w-full shrink-0 px-4 pt-2">
        <ModelPicker target={chat} model={chat.model} locked={!!pending} side="top"
          // A removed account still names this chat's login.
          targets={targets.some((t) => loginKey(t.target) === loginKey(chat)) ? targets : [{ target: chat, label: label(chat) }, ...targets]}
          switchNote="Switching starts a new conversation with that account; the AI gets a recap of this chat."
          onTarget={(t) => void api.chatSetAccount(id, t.provider, t.accountId).then(reset, (err) => setError(errorMessage(err)))}
          onModel={(m) => void api.chatSetModel(id, m).then(setChat, (e) => setError(errorMessage(e)))}
          effort={chat.effort ?? ""} onEffort={(e) => void api.chatSetEffort(id, e).then(setChat, (err) => setError(errorMessage(err)))}>
          {(model) => (
            <Composer visible={visible} busy={!!pending} blocked={acting ? "Wait until the chat has gone back or forked" : undefined} onStop={() => void api.chatStop(id)} placeholder={pending ? "Add to the running reply…" : "Reply…  / for commands and skills, @ for files"}
              // A compaction takes no messages: its summary would replace them.
              onSteer={compacting ? undefined : steer} onSend={(text, files) => send(chat, text, files)} model={model}
              context={{ provider: chat.provider, accountId: chat.accountId, folder: chat.folder }} commands={commands}
              footer={<>
                <span className={`${pill} hover:bg-transparent`} title={chat.folder}><FolderOpen aria-hidden className="size-3.5 shrink-0" /><span className="truncate">{baseName(chat.folder)}</span></span>
                <ModeSelect mode={chat.runtimeMode ?? "approval-required"} disabled={!!pending}
                  onChange={(mode, confirmed) => void api.chatSetMode(id, mode, confirmed).then(reset, (e) => setError(errorMessage(e)))} />
                {chat.plan && <PlanToggle plan disabled={!!pending} onChange={setPlan} />}
                {chat.provider === "claudeCode" && chat.mcpOff && <McpToggle off disabled={!!pending} onChange={setMcpOff} />}
                <span className="flex-1" />
                <TasksButton chatId={id} visible={visible} busy={!!pending} />
              </>} />
          )}
        </ModelPicker>
      </div>
      <McpStatus chatId={id} open={visible && panel === "mcp"} onClose={() => setPanel(null)} />
      <ProjectMemory chatId={id} provider={chat.provider} open={visible && panel === "memory"} onClose={() => setPanel(null)} />
    </section>
  );
}

function Bubble({ message, waiting, streaming = false, asks = [], onAnswer, actions }: {
  message: ChatMsg;
  /** Shown under a saved reply (fork, go back). */
  actions?: ReactNode;
  waiting?: string | null;
  streaming?: boolean;
  asks?: Ask[];
  onAnswer?: (ask: Ask, choice: NonNullable<Ask["answer"]>, answers?: Record<string, string>) => void;
}) {
  if (message.role === "user") {
    return (
      <article aria-label="You" className="flex flex-col items-end gap-1">
        {!!message.attachments?.length && (
          <ul aria-label="Attached files" className="flex flex-wrap justify-end gap-1">
            {message.attachments.map((name) => <li key={name} className="flex items-center gap-1 rounded-lg border bg-muted px-2 py-1 text-xs"><FileText aria-hidden className="size-3.5" />{name}</li>)}
          </ul>
        )}
        {message.text && <div className="max-w-[85%] whitespace-pre-wrap break-words rounded-2xl bg-muted px-4 py-2.5 text-[15px] leading-relaxed">{message.text}</div>}
      </article>
    );
  }
  return (
    <article aria-label="Assistant" className="flex flex-col gap-2 text-[15px] leading-relaxed">
      {message.steps.length > 0 && <Steps steps={message.steps} streaming={streaming} />}
      {asks.map((ask) => ask.questions ? <Questions key={ask.id} ask={ask} onAnswer={onAnswer} /> : (
        <div key={ask.id} role="alertdialog" aria-label={`Allow: ${ask.step.label}?`} className="rounded-xl border bg-card p-3 text-sm">
          <p className="font-medium">The AI wants to: {ask.step.label}</p>
          <details className="mt-1 text-xs text-muted-foreground"><summary className="cursor-pointer">Details</summary>
            <pre className="mt-1 max-h-48 overflow-auto whitespace-pre-wrap rounded bg-muted p-2">{ask.detail}</pre></details>
          {ask.answer === undefined ? (
            <div className="mt-2 flex flex-wrap gap-2">
              <Button size="sm" onClick={() => onAnswer?.(ask, "allow")}><Check aria-hidden /> Allow</Button>
              {!ASK_EVERY_TIME.has(ask.tool) && <Button size="sm" variant="outline" title={`Don't ask again for ${ask.tool} in this chat until Orkivo closes`} onClick={() => onAnswer?.(ask, "session")}>Allow in this session</Button>}
              <Button size="sm" variant="ghost" onClick={() => onAnswer?.(ask, "deny")}>Deny</Button>
            </div>
          ) : <p className="mt-1 text-xs text-muted-foreground">{{ allow: "Allowed", session: "Allowed for this session", deny: "Denied" }[ask.answer]}</p>}
        </div>
      ))}
      {message.text && <div><Markdown text={message.text} /></div>}
      {streaming && asks.every((a) => a.answer !== undefined) && <Working label={waiting} />}
      {message.wait && <SlowReply wait={message.wait} />}
      {message.usage && <p className="text-xs text-muted-foreground" title={`${message.usage.reasoning.toLocaleString()} of the output tokens were reasoning`}>
        {message.usage.input.toLocaleString()} tokens in{message.usage.cachedInput > 0 && ` (${message.usage.cachedInput.toLocaleString()} cached)`} · {message.usage.output.toLocaleString()} out
      </p>}
      {message.error && <p role="alert" className="text-sm text-destructive">{message.error}</p>}
      {message.stopped && <p className="text-sm text-muted-foreground">Stopped.</p>}
      {actions}
    </article>
  );
}

/** Renames the chat (its tab, the recent list, and the provider's own list while it runs). */
function RenameChat({ id, title, disabled, onRenamed }: { id: string; title: string; disabled?: boolean; onRenamed: (title: string) => void }) {
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState(title);
  const [status, setStatus] = useState("");
  const save = () => void api.chatRename(id, draft).then((c) => { onRenamed(c.title); setOpen(false); }, (e) => setStatus(errorMessage(e)));
  return (
    <>
      {/* A reply saves the chat when it ends, which would bring back the old name. */}
      <Button variant="ghost" size="icon" className="ml-auto shrink-0" aria-label="Rename chat" disabled={disabled}
        title={disabled ? "Rename the chat once the reply ends" : "Rename chat"}
        onClick={() => { setDraft(title); setStatus(""); setOpen(true); }}><Pencil aria-hidden /></Button>
      <Dialog.Root open={open} onOpenChange={setOpen}>
        <DialogContent title="Rename chat" description="The new name shows in the tab and the recent chats.">
          <form className="flex flex-col gap-2" onSubmit={(e) => { e.preventDefault(); save(); }}>
            <input aria-label="Chat name" value={draft} maxLength={200} autoFocus onChange={(e) => setDraft(e.target.value)}
              className="w-full rounded-lg border bg-background px-2 py-1.5 text-sm outline-none focus:border-ring" />
            {status && <p role="alert" className="text-xs text-destructive">{status}</p>}
            <div className="flex justify-end gap-2">
              <Button type="button" variant="ghost" size="sm" onClick={() => setOpen(false)}>Cancel</Button>
              <Button type="submit" size="sm" disabled={!draft.trim() || draft.trim() === title}>Rename</Button>
            </div>
          </form>
        </DialogContent>
      </Dialog.Root>
    </>
  );
}

/** The MCP servers of the chat's running CLI, each with Reconnect (Codex reloads all of them). */
function McpStatus({ chatId, open, onClose }: { chatId: string; open: boolean; onClose: () => void }) {
  const [servers, setServers] = useState<McpServerStatus[] | null | undefined>(undefined);
  const [status, setStatus] = useState("");
  const load = useCallback(() => void api.chatMcpStatus(chatId).then(setServers, (e) => { setServers(null); setStatus(errorMessage(e)); }), [chatId]);
  useEffect(() => { if (open) load(); }, [open, load]);
  const close = () => { setStatus(""); setServers(undefined); onClose(); };
  const reconnect = (name: string) => {
    setStatus(`Reconnecting ${name}…`);
    void api.chatMcpReconnect(chatId, name).then(() => { setStatus(""); load(); }, (e) => setStatus(errorMessage(e)));
  };
  return (
    <>
      <Dialog.Root open={open} onOpenChange={(o) => { if (!o) close(); }}>
        <DialogContent title="MCP servers" description="The tools servers this chat's AI uses, as its CLI reports them.">
          {servers === undefined && <p className="text-sm text-muted-foreground">Loading…</p>}
          {servers === null && !status && <p className="text-sm text-muted-foreground">Shown while this chat's AI is running. Send a message first.</p>}
          {servers?.length === 0 && <p className="text-sm text-muted-foreground">No MCP servers.</p>}
          {!!servers?.length && (
            <ul aria-label="MCP servers" className="flex flex-col gap-1">
              {servers.map((m) => (
                <li key={m.name} className="flex items-center gap-2 text-sm">
                  <span className="min-w-0 flex-1 truncate">{m.name}</span>
                  <span className="text-xs text-muted-foreground">{m.status}</span>
                  <Button type="button" size="sm" variant="outline" aria-label={`Reconnect ${m.name}`} onClick={() => reconnect(m.name)}><RefreshCw aria-hidden /></Button>
                </li>
              ))}
            </ul>
          )}
          {status && <p role="status" className="text-xs text-muted-foreground">{status}</p>}
        </DialogContent>
      </Dialog.Root>
    </>
  );
}

/** The folder's CLAUDE.md / AGENTS.md: instructions and knowledge every chat in that folder reads. */
function ProjectMemory({ chatId, provider, open, onClose }: { chatId: string; provider: ProviderKind; open: boolean; onClose: () => void }) {
  // What was read, and for which chat and provider: text read for another provider's file is
  // never shown as this one's, nor saved over it.
  const key = `${chatId}/${provider}`;
  const [loaded, setLoaded] = useState<{ key: string; file: string; content: string } | null>(null);
  const memory = loaded?.key === key ? { file: loaded.file, content: loaded.content } : null;
  const [draft, setDraft] = useState("");
  const [status, setStatus] = useState("");
  const file = provider === "claudeCode" ? "CLAUDE.md" : "AGENTS.md";
  const close = () => { setStatus(""); onClose(); };
  useEffect(() => {
    if (!open) return;
    void api.chatMemoryGet(chatId).then((m) => { setLoaded({ key, ...m }); setDraft(m.content); }, (e) => setStatus(errorMessage(e)));
  }, [open, chatId, key]);
  const save = () => {
    if (!memory) return;
    void api.chatMemorySet(chatId, memory, draft).then((m) => { setLoaded({ key, ...m }); setStatus("Saved. New replies in this folder use it."); }, (e) => setStatus(errorMessage(e)));
  };
  return (
    <>
      <Dialog.Root open={open} onOpenChange={(o) => { if (!o) close(); }}>
        <DialogContent title="Project memory" description={<>Every chat in this folder reads <code>{memory?.file ?? file}</code>. Write what the AI should always know: the goal, terms, rules or decisions.</>}>
          <textarea aria-label="Project memory" value={draft} onChange={(e) => setDraft(e.target.value)} disabled={!memory} rows={14}
            placeholder={"e.g. This project is the PA & UA dashboard for site ANTAM KOLAKA.\nUse Indonesian. Data comes from the master_data database."}
            className="w-full resize-y rounded-lg border bg-background p-2 font-mono text-xs outline-none focus:border-ring" />
          {status && <p role="status" className="text-xs text-muted-foreground">{status}</p>}
          <div className="flex justify-end gap-2">
            <Button type="button" variant="ghost" size="sm" onClick={close}>Close</Button>
            <Button type="button" size="sm" disabled={!memory || draft === memory.content} onClick={save}>Save</Button>
          </div>
        </DialogContent>
      </Dialog.Root>
    </>
  );
}

/** Claude's AskUserQuestion, like the CLI: pick options (or write your own) for each question, then Submit. */
function Questions({ ask, onAnswer }: { ask: Ask; onAnswer?: (ask: Ask, choice: "allow" | "deny", answers?: Record<string, string>) => void }) {
  const questions = (ask.questions ?? []).slice(0, 20);
  const [picked, setPicked] = useState<Record<string, string[]>>({});
  const [other, setOther] = useState<Record<string, string>>({});
  const value = (q: AgentQuestion) => [...(picked[q.question] ?? []), ...(other[q.question]?.trim() ? [other[q.question].trim()] : [])].join(", ");
  const done = ask.answer !== undefined;
  const ready = questions.every((q) => value(q));
  const toggle = (q: AgentQuestion, label: string) => {
    if (!q.multiSelect) setOther((o) => ({ ...o, [q.question]: "" }));
    setPicked((p) => {
      const now = p[q.question] ?? [];
      return { ...p, [q.question]: !q.multiSelect ? [label] : now.includes(label) ? now.filter((l) => l !== label) : [...now, label] };
    });
  };
  return (
    <form role="alertdialog" aria-label="The AI has questions" className="grid gap-4 rounded-xl border bg-card p-4 text-sm"
      onSubmit={(e) => { e.preventDefault(); if (ready && !done) onAnswer?.(ask, "allow", Object.fromEntries(questions.map((q) => [q.question, value(q)]))); }}>
      {questions.map((q, n) => (
        <fieldset key={n} disabled={done} className="grid gap-2">
          <legend className="mb-1 font-medium">
            {q.header && <span className="mr-2 rounded bg-muted px-1.5 py-0.5 text-xs text-muted-foreground">{q.header}</span>}
            {q.question}
          </legend>
          <div className="grid gap-1.5">
            {(q.options ?? []).map((o) => {
              const on = (picked[q.question] ?? []).includes(o.label);
              return (
                <button key={o.label} type="button" aria-pressed={on} onClick={() => toggle(q, o.label)}
                  className={`cursor-pointer rounded-lg border px-3 py-2 text-left hover:border-ring ${on ? "border-brand bg-brand/10" : ""}`}>
                  <span className="font-medium">{o.label}</span>
                  {o.description && <span className="block text-xs text-muted-foreground">{o.description}</span>}
                </button>
              );
            })}
            <input aria-label={`Other answer: ${q.question}`} placeholder="Other…" value={other[q.question] ?? ""} maxLength={2000}
              onChange={(e) => { const v = e.target.value; setOther((o) => ({ ...o, [q.question]: v })); if (!q.multiSelect && v) setPicked((p) => ({ ...p, [q.question]: [] })); }}
              className="h-9 rounded-lg border bg-background px-3 outline-none focus:border-ring" />
          </div>
        </fieldset>
      ))}
      {done ? (
        <p className="text-xs text-muted-foreground">{ask.answer === "deny" ? "Skipped" : "Answered"}</p>
      ) : (
        <div className="flex gap-2">
          <Button type="submit" size="sm" disabled={!ready}>Submit</Button>
          <Button type="button" size="sm" variant="ghost" onClick={() => onAnswer?.(ask, "deny")}>Skip</Button>
        </div>
      )}
    </form>
  );
}

const VERBS = ["Thinking", "Pondering", "Musing", "Brewing", "Noodling", "Crafting", "Mulling", "Tinkering", "Percolating", "Conjuring"];

const SLOW_MS = 15_000;
const duration = (ms: number) => { const s = Math.round(ms / 1000); return s < 60 ? `${s}s` : `${Math.floor(s / 60)}m ${s % 60}s`; };

/** Where the time went, under a reply that took long to begin. */
function SlowReply({ wait }: { wait: ChatWait }) {
  if (wait.startMs + wait.modelMs < SLOW_MS) return null;
  return (
    <p className="text-xs text-muted-foreground">
      Slow start: Claude Code and its MCP servers {duration(wait.startMs)}, first answer {duration(wait.modelMs)}.
      {wait.retries > 0 && ` Requests to Anthropic failed and were tried again ${wait.retries} time${wait.retries === 1 ? "" : "s"} (${wait.reason}).`}
      {wait.startMs >= SLOW_MS && wait.mcp.length > 0 && ` MCP servers not connected: ${wait.mcp.join(", ")}.`}
    </p>
  );
}

/** Claude-style progress line: a small pixel buddy, a changing verb and the elapsed time. */
function Working({ label }: { label?: string | null }) {
  const [seconds, setSeconds] = useState(0);
  useEffect(() => {
    const started = Date.now();
    const timer = setInterval(() => setSeconds(Math.floor((Date.now() - started) / 1000)), 1000);
    return () => clearInterval(timer);
  }, []);
  return (
    <p role="status" className="flex items-center gap-2 text-sm text-[#D97757]">
      <PixelBuddy />
      <span className="font-medium">{label ?? VERBS[Math.floor(seconds / 3) % VERBS.length]}…</span>
      <span className="text-xs text-muted-foreground">({seconds}s)</span>
    </p>
  );
}

// An original 9×8 pixel creature: # body, o eye, - legs.
const BUDDY = [
  "..#####..",
  ".#######.",
  "##o###o##",
  "#########",
  ".#######.",
  ".#######.",
  ".-.-.-.-.",
  ".........",
];

/** Orkivo's own pixel critters (drawn for Orkivo, not copied sprites); one is picked at random. */
const CRITTERS = [
  BUDDY,
  // T-rex
  ["....#####", "....#o###", "....#####", "#...###..", "##.#####.", ".#######.", "..#####..", "..-..-..."],
  // Bird
  [".........", "...###...", "..#o####.", "#######..", ".######..", "..####...", "...-.-...", "........."],
  // Running cat
  ["#.#......", "###......", "#o#.....#", "########.", ".#######.", ".#######.", "-.-...-.-", "........."],
  // Hopping frog
  [".........", ".##...##.", "#o#####o#", "#########", ".#######.", "##.###.##", "-.......-", "........."],
];
/** Claude orange and the Orkivo chart palette (index.css). */
const CRITTER_COLORS = ["#D97757", "#B9A0E8", "#E694A8", "#73C7BD", "#8DAFE8", "#E5BC7A"];
const pick = <T,>(list: T[]) => list[Math.floor(Math.random() * list.length)];

function PixelBuddy() {
  const [{ sprite, color }] = useState(() => ({ sprite: pick(CRITTERS), color: pick(CRITTER_COLORS) }));
  return (
    <svg aria-hidden viewBox="0 0 9 8" className="pixel-buddy size-6 shrink-0" shapeRendering="crispEdges">
      {sprite.flatMap((row, y) => [...row].map((c, x) => c === "." ? null : (
        <rect key={`${x}-${y}`} x={x} y={y} width={1} height={1}
          className={c === "o" ? "pixel-eye" : c === "-" ? "pixel-leg" : undefined}
          fill={c === "o" ? "#1f1f1f" : color} />
      )))}
    </svg>
  );
}

/** Tool calls in Claude Code's style: ⏺ per action, folded once the reply is done. */
function Steps({ steps, streaming }: { steps: ChatStep[]; streaming: boolean }) {
  return (
    <details className="font-mono text-xs" open={streaming}>
      <summary className="text-muted-foreground hover:text-foreground">
        {streaming ? `${steps.length} action${steps.length === 1 ? "" : "s"}` : `Used ${steps.length} action${steps.length === 1 ? "" : "s"}`}
      </summary>
      <ul className="mt-1 grid gap-1">
        {steps.map((s, i) => {
          const StepIcon = STEP_ICONS[s.kind] ?? Plug;
          const active = streaming && i === steps.length - 1;
          return (
            <li key={i} className="flex items-center gap-2">
              <span aria-hidden className={active ? "animate-pulse text-[#D97757]" : "text-success"}>⏺</span>
              <StepIcon aria-hidden className="size-3 shrink-0 text-muted-foreground" />
              <span className="truncate">{s.label}</span>
            </li>
          );
        })}
      </ul>
    </details>
  );
}
