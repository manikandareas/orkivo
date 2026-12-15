import { useCallback, useEffect, useRef, useState } from "react";
import { documentDir } from "@tauri-apps/api/path";
import { FolderOpen, Plus, Trash2, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { ConfirmDialog, type ConfirmRequest } from "@/components/ui/dialog";
import { ModelPicker } from "@/ModelSelect";
import { api, baseName, type Login, loginKey, errorMessage, PROVIDERS, type Account, type CliChatSummary, type ProviderKind } from "@/ipc";
import { pill, mcpCommand, McpToggle, Composer } from "@/Composer";
import { ChatView, RenameChat } from "@/ChatView";

const OPEN_KEY = "orkivo.chats.open";
const MCP_OFF_KEY = "orkivo.chats.mcpOff";
const NEW = "new";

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
