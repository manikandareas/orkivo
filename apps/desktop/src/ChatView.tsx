import { useCallback, useEffect, useRef, useState } from "react";
import { FolderOpen, GitFork, Pencil, RefreshCw, Undo2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { ConfirmDialog, Dialog, DialogContent, type ConfirmRequest } from "@/components/ui/dialog";
import { ConfirmAgain, ModelPicker, UpdateCli } from "@/ModelSelect";
import { FilePreview } from "@/Markdown";
import { type SlashCommand } from "@/SlashMenu";
import { api, baseName, type Login, loginKey, type AgentQuestion, type CliChatEvent, errorMessage, type McpServerStatus, type ChatMsg, type CliChat, needsReconfirm, needsUpdate, type ProviderKind } from "@/ipc";
import { pill, mcpCommand, PlanToggle, McpToggle, TasksButton, ModeSelect, Composer } from "@/Composer";
import { type Ask, ASK_EVERY_TIME, Bubble } from "@/ChatMessages";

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

export function ChatView({ id, title, visible, jump = 0, label, targets, takeFirst, onTitle, onSaved, onFork, onMissing, onWorking, onDone, onAsk }: {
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

/** Renames the chat (its tab, the recent list, and the provider's own list while it runs). */
export function RenameChat({ id, title, disabled, onRenamed }: { id: string; title: string; disabled?: boolean; onRenamed: (title: string) => void }) {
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
