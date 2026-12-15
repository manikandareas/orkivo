// First-run setup (ADR 0021): find or install the AI tools, sign in, pick a login and a first project.
import { useEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { ArrowLeft, ArrowRight, Asterisk, Copy, Download, ExternalLink, FolderOpen, Hexagon, KeyRound, Loader2, LogIn, RotateCcw, UserPlus } from "lucide-react";
import { cn } from "cn";
import { Badge } from "@/components/ui/badge";
import { Button, buttonVariants } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { api, baseName, errorMessage, INSTALL_COMMAND, type Account, type ConnectionProfile, type ProviderKind, type ProviderStatus, type Workspace } from "@/ipc";
import { resolveSessionLaunch, type SessionLaunch } from "@/SessionSetup";

export type OnboardingResult = { workspace: Workspace; selection?: SessionLaunch } | { later: true };

const TOOLS: { kind: ProviderKind; label: string; Icon: typeof Asterisk; color: string; source: string; installCmd: string; docs: string }[] = [
  { kind: "claudeCode", label: "Claude Code", Icon: Asterisk, color: "text-[#D97757]", source: "claude.ai",
    installCmd: INSTALL_COMMAND.claudeCode, docs: "https://code.claude.com/docs/en/setup" },
  { kind: "codex", label: "Codex CLI", Icon: Hexagon, color: "text-foreground", source: "chatgpt.com",
    installCmd: INSTALL_COMMAND.codex, docs: "https://github.com/openai/codex" },
];
type Tool = (typeof TOOLS)[number];
/** Setup help for a provider, linked from the sign-in panel. */
export const docsOf = (k: ProviderKind) => TOOLS.find((t) => t.kind === k)?.docs ?? "";
type Stage = "idle" | "confirm" | "installing" | "failed" | "signingIn" | "signedIn";
/** "default" = the provider's own login (no Orkivo account), "new" = name a new one, else an existing account. */
type Login = "default" | "new" | `account:${string}`;

// Typing rhythm: steady letters, a short breath after punctuation, so it reads like someone writing.
const LETTER_MS = 34;
const PAUSE_MS = 220;
const pauseAfter = (c: string | undefined) => (c && ",.!?—".includes(c) ? PAUSE_MS : 0);
const typingMs = (text: string) => [...text].reduce((ms, c) => ms + LETTER_MS + pauseAfter(c), 0);
const reducedMotion = () => window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;
// Same rule as `accounts::check_name`: the name becomes the account's folder name.
const isAccountName = (name: string) => /^[A-Za-z0-9][A-Za-z0-9_-]{0,31}$/.test(name);
const URL_RE = /https:\/\/\S+/;
const reason = (e: unknown) => (e instanceof Error ? e.message : errorMessage(e));
const labelOf = (k: ProviderKind) => TOOLS.find((t) => t.kind === k)?.label ?? k;
// The installers are macOS/Linux shell scripts; on Windows the user installs by hand, then checks again.
const CAN_INSTALL = !/Windows/i.test(navigator.userAgent);

/** `onError` shows a problem as a toast; the screen itself keeps only the next step. */
export function Onboarding({ onDone, onError }: { onDone: (result: OnboardingResult) => void; onError: (title: string, message: string) => void }) {
  const [providers, setProviders] = useState<ProviderStatus[] | null>(null);
  const [profiles, setProfiles] = useState<ConnectionProfile[]>([]);
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [step, setStep] = useState(0); // 3 = ready to open the session
  const [stage, setStage] = useState<Partial<Record<ProviderKind, Stage>>>({});
  const [lines, setLines] = useState<Partial<Record<ProviderKind, string[]>>>({});
  const [installed, setInstalled] = useState<Partial<Record<ProviderKind, boolean>>>({});
  const [selected, setSelected] = useState<Partial<Record<ProviderKind, boolean>>>({});
  const [login, setLogin] = useState<Partial<Record<ProviderKind, Login>>>({});
  const [names, setNames] = useState<Partial<Record<ProviderKind, string>>>({});
  const [created, setCreated] = useState<Partial<Record<ProviderKind, boolean>>>({});
  // Step 2's "Add another account": the account once created, and its sign-in.
  const [added, setAdded] = useState<Partial<Record<ProviderKind, Account>>>({});
  const [addStage, setAddStage] = useState<Partial<Record<ProviderKind, "idle" | "signingIn" | "signedIn">>>({});
  const [addLines, setAddLines] = useState<Partial<Record<ProviderKind, string[]>>>({});
  // Sign-ins the user cancelled: their failure is expected, not an error to show.
  const cancelled = useRef(new Set<ProviderKind>());
  const [folder, setFolder] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<OnboardingResult | null>(null);

  // Loads once; the latest onError is read through a ref so a new callback does not reload.
  const onErrorRef = useRef(onError);
  useEffect(() => { onErrorRef.current = onError; }, [onError]);
  useEffect(() => {
    Promise.all([api.listProviders(), api.listConnectionProfiles(), api.listAccounts()]).then(([p, c, a]) => {
      setProviders(p);
      setProfiles(c);
      setAccounts(a);
      // Tools that are already set up start selected.
      setSelected(Object.fromEntries(c.map((x) => [x.providerKind, true])));
    }, (e) => onErrorRef.current("Couldn't look for your AI tools", reason(e)));
  }, []);

  const statusOf = (k: ProviderKind) => providers?.find((p) => p.kind === k);
  const profileOf = (k: ProviderKind) => profiles.find((p) => p.providerKind === k);
  const found = (k: ProviderKind) => statusOf(k)?.detection.status === "found";
  const chosen = TOOLS.filter((t) => profileOf(t.kind) && selected[t.kind]);
  // Whether the login already on this computer is signed in, as Codex's app-server reports it
  // (`account/read`, no credential read). Claude Code has no such check without a full start.
  const [defaultSignedIn, setDefaultSignedIn] = useState<boolean | null>(null);
  const askCodex = step === 1 && chosen.some((t) => t.kind === "codex") && !installed.codex;
  useEffect(() => {
    if (!askCodex) return;
    let live = true;
    api.accountStatus(null).then((s) => { if (live) setDefaultSignedIn(s.signedIn); }, () => { if (live) setDefaultSignedIn(null); });
    return () => { live = false; };
  }, [askCodex]);
  // Tools with a login of their own already: just installed (signed in or signing in on first run) or with Orkivo accounts.
  const accountsOf = (k: ProviderKind) => accounts.filter((a) => a.providerKind === k);
  // The provider's own login can be kept only while it has no Orkivo accounts (sessions then use the default account).
  const canKeepDefault = (k: ProviderKind) => accountsOf(k).length === 0 && (!!statusOf(k)?.defaultHome || !!installed[k]);
  const loginOf = (k: ProviderKind): Login => {
    if (login[k]) return login[k];
    const current = accountsOf(k).find((a) => a.isDefault);
    return current ? `account:${current.id}` : canKeepDefault(k) ? "default" : "new";
  };
  const working = Object.values(stage).some((s) => s === "installing" || s === "signingIn") || Object.values(addStage).includes("signingIn");
  const starter = chosen[0];
  const setStageOf = (k: ProviderKind, s: Stage) => setStage((all) => ({ ...all, [k]: s }));
  const addLine = (k: ProviderKind) => (line: string) => setLines((all) => ({ ...all, [k]: [...(all[k] ?? []), line].slice(-50) }));
  const fail = (title: string) => (e: unknown) => onError(title, reason(e));

  const confirm = (k: ProviderKind) =>
    api.confirmExecutable(k).then((c) => {
      setProfiles((all) => [...all.filter((x) => x.providerKind !== k), c]);
      setSelected((s) => ({ ...s, [k]: true }));
    });
  const toggle = (k: ProviderKind) => {
    if (profileOf(k)) setSelected((s) => ({ ...s, [k]: !s[k] }));
    else confirm(k).catch(fail(`Couldn't use ${labelOf(k)}`));
  };
  const install = (t: Tool) => {
    cancelled.current.delete(t.kind);
    setStageOf(t.kind, "installing");
    setLines((all) => ({ ...all, [t.kind]: [] }));
    api.installProvider(t.kind, addLine(t.kind))
      .then((status) => {
        setProviders((all) => all?.map((p) => (p.kind === t.kind ? status : p)) ?? [status]);
        if (status.detection.status !== "found") throw new Error(`${t.label} was installed, but Orkivo can't find it yet. Open a new terminal window, then press Check again.`);
        return confirm(t.kind);
      })
      .then(() => (setInstalled((all) => ({ ...all, [t.kind]: true })), setStageOf(t.kind, "idle")))
      .catch((e) => {
        if (cancelled.current.delete(t.kind)) return setStageOf(t.kind, "idle");
        fail(`${t.label} install didn't finish`)(e);
        setStageOf(t.kind, "failed");
      });
  };
  const recheck = (t: Tool) =>
    api.listProviders().then((p) => {
      setProviders(p);
      if (p.find((x) => x.kind === t.kind)?.detection.status === "found") return confirm(t.kind).then(() => setStageOf(t.kind, "idle"));
      throw new Error(`Orkivo can't find ${t.label} yet. Finish installing it, then check again.`);
    }).catch(fail(`Couldn't check for ${t.label}`));
  const signInFailed = (t: Tool) => (e: unknown) => {
    if (!cancelled.current.delete(t.kind)) fail(`${t.label} sign-in didn't finish`)(e);
  };
  /** Stops the install or sign-in running for `k`; its failure then is expected, not an error to show. */
  const cancelRun = (k: ProviderKind) => {
    cancelled.current.add(k);
    void api.setupCancel(k);
  };
  const signIn = (t: Tool) => {
    cancelled.current.delete(t.kind);
    setStageOf(t.kind, "signingIn");
    setLines((all) => ({ ...all, [t.kind]: [] }));
    api.providerLogin(t.kind, null, addLine(t.kind))
      .then(() => setStageOf(t.kind, "signedIn"))
      .catch((e) => (setStageOf(t.kind, "idle"), signInFailed(t)(e)));
  };
  /** Creates the named account (once) and signs in to it right away. */
  const addAndSignIn = async (t: Tool) => {
    const setAddStageOf = (s: "idle" | "signingIn" | "signedIn") => setAddStage((all) => ({ ...all, [t.kind]: s }));
    let account = added[t.kind];
    try {
      account ??= await api.addAccount(t.kind, names[t.kind] ?? "", null);
    } catch (e) {
      return fail("Couldn't add the account")(e);
    }
    setAdded((all) => ({ ...all, [t.kind]: account }));
    cancelled.current.delete(t.kind);
    setAddStageOf("signingIn");
    setAddLines((all) => ({ ...all, [t.kind]: [] }));
    api.providerLogin(t.kind, account.id, (line) => setAddLines((all) => ({ ...all, [t.kind]: [...(all[t.kind] ?? []), line].slice(-50) })))
      .then(() => setAddStageOf("signedIn"))
      .catch((e) => (setAddStageOf("idle"), signInFailed(t)(e)));
  };

  const next = async () => {
    if (step === 1) {
      setBusy(true);
      try {
        for (const t of chosen) {
          const choice = loginOf(t.kind);
          if (choice === "new") {
            const account = added[t.kind] ?? (await api.addAccount(t.kind, names[t.kind] ?? "", null));
            if (!account.isDefault) await api.setDefaultAccount(account.id);
            // Going Back shows it as an existing account instead of adding it twice.
            setLogin((all) => ({ ...all, [t.kind]: `account:${account.id}` }));
            if (addStage[t.kind] !== "signedIn") setCreated((all) => ({ ...all, [t.kind]: true }));
            setAdded((all) => ({ ...all, [t.kind]: undefined }));
          } else if (choice.startsWith("account:")) {
            const id = choice.slice("account:".length);
            if (!accounts.find((a) => a.id === id)?.isDefault) await api.setDefaultAccount(id);
          }
        }
        setAccounts(await api.listAccounts());
      } catch (e) {
        return fail("Couldn't add the account")(e);
      } finally {
        setBusy(false);
      }
    }
    setStep(step + 1);
  };
  const back = () => setStep(step - 1);
  const chooseFolder = () => void api.pickFolder().then((d) => d && setFolder(d), fail("Couldn't open the folder picker"));
  const start = async () => {
    if (!folder || !starter) return;
    setBusy(true);
    try {
      const existing = (await api.listWorkspaces()).find((w) => w.rootPath === folder);
      const workspace = existing ?? (await api.createWorkspace(baseName(folder), folder));
      const profile = profileOf(starter.kind)!;
      setResult({ workspace, selection: resolveSessionLaunch(profiles, accounts, { profileId: profile.id, accountId: null, model: "" }) });
      setStep(3);
    } catch (e) {
      fail("Couldn't open the project")(e);
    } finally {
      setBusy(false);
    }
  };

  const nothingInstalled = !!providers && !TOOLS.some((t) => found(t.kind));
  const copy = [
    nothingInstalled
      ? { kicker: "Step 1 of 3", title: "Hi! Let's get your AI tools ready.", sub: "Install at least one. It takes about a minute and needs no admin password." }
      : { kicker: "Step 1 of 3", title: "Hi! Let's find your AI tools.", sub: "Pick the ones you want Orkivo to open for you, or install another." },
    { kicker: "Step 2 of 3", title: "Which login should we use?", sub: "Pick the account Orkivo opens by default. You can add more later in Settings." },
    { kicker: "Step 3 of 3", title: "Last thing — where's your project?", sub: "Pick the folder you want the AI to work in. It can still see other files on this computer." },
    { kicker: "All done", title: "All set!", sub: `${starter?.label ?? "Your AI"} is ready in ${folder ? baseName(folder) : "your project"}.` },
  ][step];
  const after = typingMs(copy.title) + 150;
  const namesOk = chosen.every((t) => loginOf(t.kind) !== "new" || !!added[t.kind] || isAccountName(names[t.kind] ?? ""));
  const canContinue = !busy && (step === 0 ? chosen.length > 0 && !working : step === 1 ? namesOk && !working : step === 2 ? !!folder : true);

  let items: ReactNode[];
  if (!providers) {
    items = [<p key="loading" className="text-sm text-muted-foreground">Looking for your AI tools…</p>];
  } else if (step === 0) {
    items = TOOLS.map((t) => {
      const s = statusOf(t.kind);
      const det = s?.detection;
      const st = stage[t.kind] ?? "idle";
      if (det?.status === "found" && (!installed[t.kind] || st === "signedIn")) {
        return (
          <Choice key={t.kind} role="checkbox" checked={!!(profileOf(t.kind) && selected[t.kind])} onClick={() => toggle(t.kind)}
            icon={<t.Icon aria-hidden className={cn("size-5", t.color)} />} title={t.label}
            meta={st === "signedIn" ? "Signed in and ready" : profileOf(t.kind) ? "Ready to use" : "Installed on this computer"} />
        );
      }
      return (
        <ToolCard key={t.kind} tool={t} stage={st} installed={!!installed[t.kind]} lines={lines[t.kind] ?? []}
          onAsk={() => setStageOf(t.kind, "confirm")} onCancel={() => setStageOf(t.kind, "idle")} onInstall={() => install(t)}
          onCancelInstall={() => cancelRun(t.kind)} onRecheck={() => void recheck(t)} onSignIn={() => signIn(t)}
          onCode={(code) => api.providerLoginInput(t.kind, code).catch(fail("Couldn't send the code"))} onCancelSignIn={() => cancelRun(t.kind)} />
      );
    });
  } else if (step === 1) {
    items = chosen.map((t) => (
      <div key={t.kind} role="radiogroup" aria-label={`${t.label} login`} className="flex flex-col gap-2">
        {chosen.length > 1 && <span className="flex items-center gap-1.5 text-xs font-semibold text-muted-foreground"><t.Icon aria-hidden className={cn("size-3.5", t.color)} />{t.label}</span>}
        {accountsOf(t.kind).map((a) => (
          <Choice key={a.id} role="radio" checked={loginOf(t.kind) === `account:${a.id}`} onClick={() => setLogin((s) => ({ ...s, [t.kind]: `account:${a.id}` }))}
            icon={<KeyRound aria-hidden className="size-5" />} title={a.name} meta={a.isDefault ? "Used by default" : "Saved account"} badge={a.isDefault ? "Current" : undefined} />
        ))}
        {canKeepDefault(t.kind) && (
          <Choice role="radio" checked={loginOf(t.kind) === "default"} onClick={() => setLogin((s) => ({ ...s, [t.kind]: "default" }))}
            icon={<KeyRound aria-hidden className="size-5" />} badge="Recommended"
            title={installed[t.kind] ? "Keep the login you just set up" : "Keep my existing login"}
            meta={installed[t.kind]
              ? (stage[t.kind] === "signedIn" ? "Signed in during setup" : "You'll sign in when it first opens")
              : t.kind === "codex" && defaultSignedIn !== null
                ? (defaultSignedIn ? "Signed in on this computer" : "Not signed in yet: you'll sign in when it first opens")
                : "Uses the login on this computer"} />
        )}
        <AddAccountCard tool={t} checked={loginOf(t.kind) === "new"} onSelect={() => setLogin((s) => ({ ...s, [t.kind]: "new" }))}
          another={accountsOf(t.kind).length > 0 || canKeepDefault(t.kind)}
          name={names[t.kind] ?? ""} onName={(n) => setNames((s) => ({ ...s, [t.kind]: n }))}
          account={added[t.kind]} stage={addStage[t.kind] ?? "idle"} lines={addLines[t.kind] ?? []}
          onSignIn={() => void addAndSignIn(t)} onCode={(code) => api.providerLoginInput(t.kind, code).catch(fail("Couldn't send the code"))}
          onCancel={() => cancelRun(t.kind)} />
      </div>
    ));
  } else if (step === 2) {
    items = [
      <Choice key="folder" role="button" checked={!!folder} onClick={chooseFolder} icon={<FolderOpen aria-hidden className="size-5" />}
        title={folder ? baseName(folder) : "Choose a folder…"} meta={folder ?? "Opens the folder picker"} />,
      folder && starter && (
        <p key="summary" className="text-sm text-muted-foreground">
          {starter.label} will open in <span className="font-semibold text-foreground">{baseName(folder)}</span>.
        </p>
      ),
      <button key="later" type="button" onClick={() => onDone({ later: true })}
        className="mx-auto flex w-fit items-center gap-1.5 text-sm font-medium text-muted-foreground underline decoration-muted-foreground/50 decoration-dashed underline-offset-4 transition-colors hover:text-foreground hover:decoration-foreground hover:decoration-solid">
        I'll pick a folder later <ArrowRight aria-hidden className="size-3.5" />
      </button>,
    ];
  } else {
    items = [
      <SuccessMark key="mark" />,
      starter && ((installed[starter.kind] && stage[starter.kind] !== "signedIn") || created[starter.kind]) && (
        <p key="login" className="text-center text-sm text-muted-foreground">You'll be asked to sign in the first time it opens.</p>
      ),
    ];
  }
  items = items.filter(Boolean);

  return (
    <div role="dialog" aria-modal="true" aria-label="Set up Orkivo"
      className="fixed inset-0 z-[60] flex flex-col items-center justify-center overflow-y-auto bg-background px-6 py-16 text-foreground">
      <div className="absolute top-6 left-1/2 flex -translate-x-1/2 items-center gap-4">
        <span aria-label="Orkivo" role="img" className="orkivo-mark">{Array.from({ length: 9 }, (_, i) => <span key={i} />)}</span>
        <Dots step={step} />
      </div>

      <main key={`${step}-${copy.title}`} className="relative flex w-full max-w-lg flex-col gap-6">
        <div className="flex flex-col items-center gap-3 text-center">
          <span className="text-xs font-medium tracking-wider text-muted-foreground uppercase">{copy.kicker}</span>
          <h1 className="text-3xl leading-tight font-semibold tracking-tight text-balance sm:text-4xl"><Typed text={copy.title} /></h1>
        </div>
        <Reveal after={after - 300}><p className="text-center text-balance text-muted-foreground">{copy.sub}</p></Reveal>
        {items.length > 0 && (
          <div className="flex flex-col gap-3">
            {items.map((item, i) => <Reveal key={i} after={after} i={i}>{item}</Reveal>)}
          </div>
        )}
        <Reveal after={after} i={items.length + 1} className="flex items-center justify-between gap-3 pt-2">
          {step > 0 && step < 3 ? <Button variant="ghost" onClick={back}><ArrowLeft aria-hidden /> Back</Button> : <span />}
          {step === 3 ? (
            <Button size="lg" onClick={() => result && onDone(result)}>Open my project <ArrowRight aria-hidden /></Button>
          ) : step === 2 ? (
            <Button size="lg" disabled={!canContinue} onClick={() => void start()}>
              {busy ? <Loader2 aria-hidden className="animate-spin" /> : null}Continue <ArrowRight aria-hidden />
            </Button>
          ) : (
            <Button size="lg" disabled={!canContinue} onClick={() => void next()}>Continue <ArrowRight aria-hidden /></Button>
          )}
        </Reveal>
      </main>
    </div>
  );
}

/** Writes `text` letter by letter with a blinking pixel cursor; screen readers get the full text at once. */
function Typed({ text }: { text: string }) {
  const [n, setN] = useState(() => (reducedMotion() ? text.length : 0));
  useEffect(() => {
    if (n >= text.length) return;
    const id = setTimeout(() => setN(n + 1), LETTER_MS + pauseAfter(text[n - 1]));
    return () => clearTimeout(id);
  }, [n, text]);
  return (
    <>
      <span className="sr-only">{text}</span>
      <span aria-hidden>
        {text.slice(0, n)}
        <span className="ml-1 inline-block h-[0.8em] w-[0.45em] animate-[pixel-walk_0.9s_steps(2)_infinite] bg-brand align-baseline" />
      </span>
    </>
  );
}

/** Fades content in after the heading has been written, one item after another. */
function Reveal({ after, i = 0, className, children }: { after: number; i?: number; className?: string; children: ReactNode }) {
  const style: CSSProperties = reducedMotion() ? {} : { animationDelay: `${after + i * 90}ms`, animationFillMode: "both" };
  return <div style={style} className={cn("animate-in duration-500 fade-in slide-in-from-bottom-2", className)}>{children}</div>;
}

const cardClass = (on: boolean) => cn("border bg-card transition-all duration-200",
  on ? "border-brand bg-accent/60 shadow-[3px_3px_0_var(--brand)]" : "border-border/40");
const rowClass = (on: boolean) => cn(cardClass(on), "px-4 py-3.5");
const iconClass = "grid size-10 shrink-0 place-items-center bg-muted";

function Choice({ role, checked, onClick, icon, title, meta, badge }: {
  role: "checkbox" | "radio" | "button"; checked: boolean; onClick: () => void;
  icon: ReactNode; title: string; meta: string; badge?: string;
}) {
  return (
    <button type="button" role={role === "button" ? undefined : role} aria-checked={role === "button" ? undefined : checked} onClick={onClick}
      className={cn("flex w-full items-center gap-3 text-left text-sm hover:-translate-y-0.5 hover:border-brand/60 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring motion-reduce:hover:translate-y-0", rowClass(checked))}>
      <span className={iconClass}>{icon}</span>
      <span className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span className="flex items-center gap-2 font-semibold">{title}{badge && <Badge>{badge}</Badge>}</span>
        <span className="truncate text-xs text-muted-foreground">{meta}</span>
      </span>
      {role !== "button" && <PixelCheck on={checked} round={role === "radio"} />}
    </button>
  );
}

/** A tool that still needs installing or signing in: Install → (confirm) → installing → Sign in. */
function ToolCard({ tool, stage, installed, lines, onAsk, onCancel, onInstall, onCancelInstall, onRecheck, onSignIn, onCode, onCancelSignIn }: {
  tool: Tool; stage: Stage; installed: boolean; lines: string[];
  onAsk: () => void; onCancel: () => void; onInstall: () => void; onCancelInstall: () => void; onRecheck: () => void;
  onSignIn: () => void; onCode: (code: string) => void; onCancelSignIn: () => void;
}) {
  const [copied, setCopied] = useState(false);
  const copyCmd = () => void navigator.clipboard?.writeText(tool.installCmd).then(() => setCopied(true), () => {});
  const view = installed ? (stage === "signingIn" ? "signingIn" : "signIn") : stage === "signingIn" || stage === "signedIn" ? "idle" : stage;
  const meta = {
    idle: CAN_INSTALL ? "Not installed yet" : "Not installed yet. Install it, then check again", confirm: `Official download from ${tool.source}`, installing: "Installing… this takes about a minute",
    failed: "Couldn't finish installing", signIn: "Installed! Sign in to start using it", signingIn: "Finish signing in in your browser",
  }[view];

  return (
    <div className={cn("flex flex-col gap-3 text-sm", rowClass(false))}>
      <div className="flex items-center gap-3">
        <span className={iconClass}><tool.Icon aria-hidden className={cn("size-5", tool.color, view === "idle" && "opacity-50")} /></span>
        <span className="flex min-w-0 flex-1 flex-col gap-0.5">
          <span className="font-semibold">{tool.label}</span>
          <span aria-live="polite" className="truncate text-xs text-muted-foreground">{meta}</span>
        </span>
        {view === "idle" && (CAN_INSTALL ? <Button size="sm" onClick={onAsk}><Download aria-hidden /> Install</Button> : (
          <span className="flex gap-2">
            <a href={tool.docs} target="_blank" rel="noreferrer" className={buttonVariants({ size: "sm", variant: "outline" })}>How to install <ExternalLink aria-hidden /></a>
            <Button size="sm" onClick={onRecheck}>Check again</Button>
          </span>
        ))}
        {view === "installing" && <Loader2 aria-label="Installing" className="size-4 animate-spin text-muted-foreground" />}
        {view === "failed" && <Badge variant="destructive">Failed</Badge>}
        {view === "signIn" && <Button size="sm" onClick={onSignIn}><LogIn aria-hidden /> Sign in</Button>}
        {view === "signingIn" && <Loader2 aria-label="Signing in" className="size-4 animate-spin text-muted-foreground" />}
      </div>

      {view === "confirm" && (
        <div className="flex animate-in flex-col gap-3 pl-13 duration-200 fade-in slide-in-from-top-1">
          <p className="text-xs text-muted-foreground">
            Orkivo will download {tool.label} from {tool.source} and set it up for you. No admin password needed.
            The installer may add a line to your shell's startup file so the command also works in Terminal.
          </p>
          <Command text={tool.installCmd} summary="What will run" />
          <div className="flex justify-end gap-2">
            <Button size="sm" variant="ghost" onClick={onCancel}>Cancel</Button>
            <Button size="sm" onClick={onInstall}><Download aria-hidden /> Install now</Button>
          </div>
        </div>
      )}
      {view === "installing" && (
        <div className="flex flex-col gap-2">
          <IndeterminateBar />
          <Button size="sm" variant="ghost" className="self-end text-muted-foreground" onClick={onCancelInstall}>Cancel</Button>
        </div>
      )}
      {view === "failed" && (
        <div className="flex animate-in flex-col gap-3 pl-13 duration-200 fade-in">
          <p className="text-xs text-muted-foreground">Check your internet connection and try again.</p>
          <Command text={tool.installCmd} summary="Install it yourself instead">
            <Button size="sm" variant="ghost" className="self-start" onClick={copyCmd}><Copy aria-hidden />{copied ? "Copied" : "Copy command"}</Button>
          </Command>
          <div className="flex flex-wrap justify-end gap-2">
            <Button size="sm" variant="outline" onClick={onRecheck}>Check again</Button>
            <Button size="sm" onClick={onInstall}><RotateCcw aria-hidden /> Try again</Button>
          </div>
        </div>
      )}
      {view === "signingIn" && <div className="pl-13"><SignInPanel docs={tool.docs} lines={lines} onCode={onCode} onCancel={onCancelSignIn} codeEntry={tool.kind !== "codex"} /></div>}
    </div>
  );
}

// Windows: the CLI started in Orkivo's hidden terminal may not open the browser itself.
const OPENS_LINK_ITSELF = /Windows/i.test(navigator.userAgent);

/** While the CLI's own sign-in runs: the browser does the work; a code it shows can be pasted here. */
/** `codeEntry`: the sign-in may show a code to paste (Claude Code); Codex signs in without one. */
export function SignInPanel({ docs, lines, onCode, onCancel, codeEntry = true }: { docs: string; lines: string[]; onCode: (code: string) => void; onCancel: () => void; codeEntry?: boolean }) {
  const [code, setCode] = useState("");
  const [copied, setCopied] = useState(false);
  const url = [...lines].reverse().map((l) => l.match(URL_RE)?.[0]).find(Boolean);
  const opened = useRef("");
  useEffect(() => {
    // Codex (no code entry) signs in through the app-server, and Orkivo opened its link already.
    if (!url || !OPENS_LINK_ITSELF || !codeEntry || opened.current === url) return;
    opened.current = url;
    void api.openSignInPage(url).catch(() => {});
  }, [url, codeEntry]);
  return (
    <form className="flex animate-in flex-col gap-3 duration-200 fade-in"
      onSubmit={(e) => { e.preventDefault(); if (code.trim()) { onCode(code.trim()); setCode(""); } }}>
      <p className="text-xs text-muted-foreground">
        Your browser should open. Finish signing in there, then come back.{" "}
        {url ? (
          <span className="inline-flex flex-wrap items-center gap-3">
            <button type="button" className="inline-flex items-center gap-1 font-medium text-foreground underline underline-offset-4"
              onClick={() => void api.openSignInPage(url).catch(() => {})}>
              Open sign-in page <ExternalLink aria-hidden className="size-3" />
            </button>
            <button type="button" className="inline-flex items-center gap-1 underline underline-offset-4 hover:text-foreground"
              onClick={() => void navigator.clipboard?.writeText(url).then(() => setCopied(true), () => {})}>
              {copied ? "Link copied" : "Copy sign-in link"} <Copy aria-hidden className="size-3" />
            </button>
          </span>
        ) : (
          <a href={docs} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1 underline underline-offset-4 hover:text-foreground">
            Help <ExternalLink aria-hidden className="size-3" />
          </a>
        )}
      </p>
      {codeEntry && <div className="flex gap-2">
        <Input aria-label="Sign-in code" placeholder="Paste the code if your browser shows one" value={code} onChange={(e) => setCode(e.target.value)} className="h-9" />
        <Button variant="outline" type="submit" disabled={!code.trim()} className="h-9">Submit</Button>
      </div>}
      <Button size="sm" variant="ghost" className="self-start text-muted-foreground" onClick={onCancel}>Cancel</Button>
    </form>
  );
}

/** The exact command, folded away for people who want to see or run it themselves. */
function Command({ text, summary, children }: { text: string; summary: string; children?: ReactNode }) {
  return (
    <details className="group text-xs">
      <summary className="w-fit cursor-pointer text-muted-foreground underline decoration-dashed underline-offset-4 hover:text-foreground">{summary}</summary>
      <div className="mt-2 flex flex-col gap-2">
        <code className="block overflow-x-auto bg-muted px-3 py-2 font-mono whitespace-nowrap">{text}</code>
        {children}
      </div>
    </details>
  );
}

/** Pixel squares chasing along while an installer runs (it reports no percentage). */
function IndeterminateBar() {
  return (
    <span role="progressbar" aria-label="Installing" className="flex gap-1 pl-13">
      {Array.from({ length: 10 }, (_, i) => (
        <span key={i} className="h-2 flex-1 animate-pulse bg-brand/70" style={{ animationDelay: `${i * 120}ms`, animationDuration: "1.2s" }} />
      ))}
    </span>
  );
}

/** A tiny pixel tick: the check is drawn from 1×1 squares. */
function PixelCheck({ on, round }: { on: boolean; round: boolean }) {
  const tick = ["......", ".....#", "....#.", "#..#..", ".##...", "......"];
  return (
    <span aria-hidden className={cn("grid size-6 shrink-0 place-items-center border transition-colors", round && "rounded-full", on ? "border-brand bg-brand" : "bg-background")}>
      {on && (
        <svg viewBox="0 0 6 6" className="size-4 animate-in zoom-in-50 duration-200" shapeRendering="crispEdges">
          {tick.flatMap((row, y) => [...row].map((ch, x) => ch === "#" ? <rect key={`${x}${y}`} x={x} y={y} width={1} height={1} fill="#191622" /> : null))}
        </svg>
      )}
    </span>
  );
}

const SUGGESTED_NAMES = ["work", "personal", "client"];

/** "Add another account": one card that opens to name the account and sign in to it. */
function AddAccountCard({ tool, checked, onSelect, another, name, onName, account, stage, lines, onSignIn, onCode, onCancel }: {
  tool: Tool; checked: boolean; onSelect: () => void; another: boolean; name: string; onName: (name: string) => void;
  account?: Account; stage: "idle" | "signingIn" | "signedIn"; lines: string[];
  onSignIn: () => void; onCode: (code: string) => void; onCancel: () => void;
}) {
  const id = `account-${tool.kind}`;
  const invalid = name !== "" && !isAccountName(name);
  return (
    <div className={cardClass(checked)}>
      <button type="button" role="radio" aria-checked={checked} onClick={onSelect}
        className="flex w-full items-center gap-3 px-4 py-3.5 text-left text-sm focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring">
        <span className={iconClass}><UserPlus aria-hidden className="size-5" /></span>
        <span className="flex min-w-0 flex-1 flex-col gap-0.5">
          <span className="font-semibold">{another ? "Add another account" : "Add an account"}</span>
          <span className="truncate text-xs text-muted-foreground">{another ? "For a second subscription, like work or personal" : `Sign in with your ${tool.label} account`}</span>
        </span>
        <PixelCheck on={checked} round />
      </button>

      {checked && (
        <div className="mx-4 flex animate-in flex-col gap-4 border-t border-border/40 py-4 duration-200 fade-in">
          {account ? (
            <p className="text-sm">Account <span className="font-semibold">{account.name}</span> {{ signedIn: "is signed in and ready.", signingIn: "is added. Waiting for you to approve in your browser…", idle: "is added, not signed in yet." }[stage]}</p>
          ) : (
            <div className="flex flex-col gap-2">
              <label htmlFor={id} className="text-xs font-medium text-muted-foreground">Account name</label>
              <Input id={id} placeholder="e.g. work" value={name} aria-invalid={invalid || undefined}
                aria-describedby={`${id}-hint`} onChange={(e) => onName(e.target.value)} className="h-9" />
              <p id={`${id}-hint`} className="flex flex-wrap items-center gap-1 text-xs text-muted-foreground">
                {invalid ? <span className="text-destructive">Use letters, numbers, - or _ (up to 32).</span> : (
                  <>
                    <span>Try</span>
                    {SUGGESTED_NAMES.map((n) => (
                      <button key={n} type="button" onClick={() => onName(n)}
                        className={cn("px-1.5 py-0.5 underline decoration-dashed underline-offset-4 hover:text-foreground", name === n && "text-foreground")}>
                        {n}
                      </button>
                    ))}
                  </>
                )}
              </p>
            </div>
          )}

          {stage === "idle" && (
            <div className="flex justify-end">
              <Button size="sm" disabled={!account && !isAccountName(name)} onClick={onSignIn}><LogIn aria-hidden /> Sign in</Button>
            </div>
          )}
          {stage === "signingIn" && <SignInPanel docs={tool.docs} lines={lines} onCode={onCode} onCancel={onCancel} codeEntry={tool.kind !== "codex"} />}
        </div>
      )}
    </div>
  );
}

/** Big pixel tick for the finish screen: pops in, then the squares light up one by one. */
function SuccessMark() {
  const tick = ["..........", "........##", ".......##.", "##....##..", ".##..##...", "..####....", "...##.....", ".........."];
  const cells = tick.flatMap((row, y) => [...row].map((ch, x) => (ch === "#" ? { x, y } : null))).filter((c) => c !== null);
  return (
    <div className="flex justify-center py-2">
      <span className="grid size-24 animate-in place-items-center border border-brand bg-accent shadow-[4px_4px_0_var(--brand)] duration-500 zoom-in-75">
        <svg aria-hidden viewBox="0 0 10 8" className="size-14" shapeRendering="crispEdges">
          {cells.map(({ x, y }, i) => (
            <rect key={`${x}-${y}`} x={x} y={y} width={1} height={1} fill="#191622" className="animate-in fade-in"
              style={reducedMotion() ? undefined : { animationDelay: `${300 + i * 45}ms`, animationFillMode: "both" }} />
          ))}
        </svg>
      </span>
    </div>
  );
}

function Dots({ step }: { step: number }) {
  return (
    <span role="img" aria-label={`Step ${Math.min(step + 1, 3)} of 3`} className="flex gap-1.5">
      {[0, 1, 2].map((i) => (
        <span key={i} className={cn("h-1.5 transition-all duration-500", i === step ? "w-6 bg-brand" : i < step ? "w-1.5 bg-brand" : "w-1.5 bg-muted-foreground/30")} />
      ))}
    </span>
  );
}
