import { useCallback, useEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { Popover } from "@base-ui/react/popover";
import { ArrowUp, ChevronDown, FileText, ListChecks, LoaderCircle, Lock, LockOpen, Plug, Plus, Square, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { ConfirmDialog, type ConfirmRequest } from "@/components/ui/dialog";
import { fileIcon } from "@/fileIcons";
import { filterItems, type MenuItem, menuOptionId, type SlashCommand, SlashMenu } from "@/SlashMenu";
import { api, baseName, type ChatTask, errorMessage, type ProviderKind, type RuntimeMode, type Skill } from "@/ipc";

/** An item of the bar under the composer: quiet until hovered. */
export const pill = "inline-flex h-7 max-w-56 shrink-0 items-center gap-1.5 truncate rounded-md px-2 text-xs text-muted-foreground outline-none hover:bg-accent hover:text-accent-foreground focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50";
/** A Skill name Codex can be asked for as `$name` (`skill_mentions` in cli_chat.rs). */
const CODEX_SKILL_NAME = /^[A-Za-z0-9_:-]{1,128}$/;

/** `/mcp` (Claude Code): MCP servers on or off for the chat, in a new chat and an open one alike. */
export const mcpCommand = (off: boolean, set: (off: boolean) => void, disabled?: boolean): SlashCommand =>
  ({ name: "mcp", description: off ? "Turn MCP servers on" : "Turn MCP servers off for a faster start", disabled, run: () => set(!off) });

/** Claude starts the account's MCP servers before a chat's first reply; turning them off makes it start sooner. */
export function PlanToggle({ plan, disabled, onChange }: { plan: boolean; disabled?: boolean; onChange: (plan: boolean) => void }) {
  return (
    <button type="button" aria-pressed={plan} disabled={disabled} className={`${pill} ${plan ? "bg-accent text-accent-foreground" : ""}`} onClick={() => onChange(!plan)}
      title={plan ? "Plan is on: the AI plans and changes nothing. Turn it off, or allow the plan when asked, to carry it out" : "Turn on to have the AI plan first, without changing anything"}>
      <ListChecks aria-hidden className="size-3.5 shrink-0" />Plan
    </button>
  );
}

export function McpToggle({ off, disabled, onChange }: { off: boolean; disabled?: boolean; onChange: (off: boolean) => void }) {
  return (
    <button type="button" disabled={disabled} className={pill} onClick={() => onChange(!off)}
      title={off ? "MCP servers are off: the first reply starts sooner, but the AI cannot use tools such as Databases" : "MCP servers start before the first reply. Turn them off for a faster start when you don't need tools such as Databases"}>
      <Plug aria-hidden className="size-3.5 shrink-0" />{off ? "MCP off" : "MCP on"}
    </button>
  );
}

/** Commands and tasks the AI left running (dev servers, watchers); each can be stopped. Shown only while there are some. */
export function TasksButton({ chatId, visible, busy }: { chatId: string; visible: boolean; busy: boolean }) {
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
export function ModeSelect({ mode, disabled, onChange }: { mode: RuntimeMode; disabled?: boolean; onChange: (mode: RuntimeMode, confirmed: boolean) => void }) {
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
export function Composer({ visible, busy, onSend, onSteer, onStop, footer, model, placeholder, autoFocus, blocked, commands = [], context }: {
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
