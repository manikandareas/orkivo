import { playSound } from "./lib/sound";
import { listen } from "@tauri-apps/api/event";
import { Tabs } from "@base-ui/react/tabs";
import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { Bot, Code, FolderKanban, LayoutDashboard, MessagesSquare, Monitor, Plus, Server, Folder, FolderOpen, Moon, Pencil, Settings as SettingsIcon, SquareTerminal, Sun, Trash2 } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { AlertDialog, AlertDialogContent, Dialog, DialogContent } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api, errorMessage, type ConnectionProfile, type ProviderStatus, type SshHost, type Workspace } from "@/ipc";
import { AccountUsage } from "@/AccountUsage";
import { StartWorkspaceSession, type SessionLaunch } from "@/SessionSetup";
import { Workbench, type TabInfo } from "@/Workbench";
import { Plugins, Skills } from "@/Extensions";
import { Databases } from "@/Databases";
import { Mcp } from "@/Mcp";
import { Accounts } from "@/Accounts";
import { SearchBox, type SearchItem } from "@/Search";
import { ProviderIcon, Agents, AgentFinishedToast, ChatFinishedToast, ErrorToast, WorkingChats, type AgentCompletion, type ChatCompletion, type ErrorNote } from "@/Agents";
import { AppUpdates } from "@/AppUpdates";
import { Chats, type ChatActivity } from "@/Chats";
import { Office } from "@/Office";
import { Onboarding, type OnboardingResult } from "@/Onboarding";
import { PrivacyCard } from "@/Privacy";
import { UninstallCard } from "@/Uninstall";
import { HostCard } from "@/Host";
import { RemoteCard } from "@/Remote";
import type { LiveSession, SessionRequest } from "@/Terminal";

const SECTIONS = [
  "Overview",
  "Workspaces",
  "Chats",
  "Spaces",
] as const;
const SECTION_ICONS = { Overview: LayoutDashboard, Workspaces: FolderKanban, Spaces: SquareTerminal, Chats: MessagesSquare } as const;
type Section = (typeof SECTIONS)[number] | "Settings";
const SETTINGS_TABS = ["General", "Accounts", "MCP", "Databases", "Plugins", "Skills"] as const;
type SettingsTab = (typeof SETTINGS_TABS)[number];
/** "done" once onboarding was finished (ADR 0021). */
const ONBOARDING_KEY = "orkivo.onboarding";

function useTheme() {
  const [dark, setDark] = useState(
    () => localStorage.getItem("theme") !== "light",
  );
  useEffect(() => {
    document.documentElement.classList.toggle("dark", dark);
    localStorage.setItem("theme", dark ? "dark" : "light");
  }, [dark]);
  return [dark, () => setDark((d) => !d)] as const;
}

/** Simple (default) hides Spaces and the Agents list; kept like the theme. A new key so the old Phase 04 "mode" value is not reused. */
function useDeveloperMode() {
  const [developer, setDeveloper] = useState(() => localStorage.getItem("orkivo.mode") === "developer");
  useEffect(() => localStorage.setItem("orkivo.mode", developer ? "developer" : "simple"), [developer]);
  return [developer, () => setDeveloper((d) => !d)] as const;
}

export default function App() {
  const [section, setSection] = useState<Section>("Overview");
  const [settingsTab, setSettingsTab] = useState<SettingsTab>("General");
  // Accounts lives in Settings; other pages still link to it by name.
  const navigate = useCallback((page: "Accounts" | "Workspaces") => {
    if (page === "Accounts") {
      setSettingsTab("Accounts");
      setSection("Settings");
    } else setSection(page);
  }, []);
  const [dark, toggleTheme] = useTheme();
  const [developer, toggleDeveloper] = useDeveloperMode();
  // Agent toasts and sounds are for Developer mode only; read inside the stable receiveLive.
  const developerRef = useRef(developer);
  useEffect(() => { developerRef.current = developer; }, [developer]);
  const sections = developer ? SECTIONS : SECTIONS.filter((s) => s !== "Spaces");
  // Spaces: "" = this computer, otherwise an SSH host id.
  const [space, setSpace] = useState("");
  const [hosts, setHosts] = useState<SshHost[]>();
  const reloadHosts = useCallback(() => void api.listSshHosts().then(setHosts, () => setHosts([])), []);
  useEffect(reloadHosts, [reloadHosts]);
  const [searchWorkspaces, setSearchWorkspaces] = useState<Workspace[]>([]);
  const [live, setLive] = useState<Record<string, LiveSession>>({});
  const [launchWorkspace, setLaunchWorkspace] = useState<Workspace | null>(null);
  const previousLive = useRef<Record<string, LiveSession>>({});
  const [notifications, setNotifications] = useState<AgentCompletion[]>([]);
  const [toastRoot, setToastRoot] = useState<HTMLDivElement | null>(null);
  const receiveLive = useCallback((sessions: Record<string, LiveSession>) => {
    const previous = previousLive.current;
    const incoming = Object.entries(sessions).flatMap<AgentCompletion>(([key, agent]) => {
      const prior = previous[key]?.id === agent.id ? previous[key] : undefined;
      if (agent.activity === "asking" && prior?.activity !== "asking") {
        return [{ id: `${agent.id}:asking:${agent.lastActive}`, key, agent, kind: "asking" }];
      }
      if (agent.completions > (prior?.completions ?? 0)) {
        return [{ id: `${agent.id}:${agent.completions}`, key, agent, kind: "finished" }];
      }
      return [];
    });
    previousLive.current = sessions;
    setLive(sessions);
    if (incoming.length && developerRef.current) {
      setNotifications((current) => [...current, ...incoming].slice(-3));
      playSound(incoming.some(({ kind }) => kind === "asking") ? "asking" : "finished");
      for (const { key, agent, kind } of incoming) {
        void api.notifyAway(`${agent.provider} ${kind === "asking" ? "needs your input" : "finished a turn"}`,
          [agent.workspace, agent.account].filter(Boolean).join(" · "), `session:${key}`);
      }
    }
  }, []);
  const dismissNotification = useCallback((id: string) => {
    setNotifications((current) => current.filter((notification) => notification.id !== id));
  }, []);
  const isSessions = section === "Spaces";
  const [terminalFocus, setTerminalFocus] = useState<{ key: string } | null>(null);
  const [tabs, setTabs] = useState<TabInfo[]>([]);
  const openTerminal = (key: string) => {
    setSpace(tabs.find((tab) => tab.key === key)?.hostId ?? "");
    setTerminalFocus({ key });
    setSection("Spaces");
  };
  const [sessionRequest, setSessionRequest] = useState<SessionRequest | null>(null);
  const openSession = (workspaceId: string, selection?: SessionLaunch) => {
    setSpace("");
    setSessionRequest((r) => ({ workspaceId, selection, n: (r?.n ?? 0) + 1 }));
    setSection("Spaces");
  };
  /** Opens a new tab with a plain shell in the workspace folder. */
  const openShell = (workspace: Workspace) => {
    setSpace("");
    setSessionRequest((r) => ({ workspaceId: workspace.id, shell: true, n: (r?.n ?? 0) + 1 }));
    setSection("Spaces");
  };
  // First run only: onboarding never finished and nothing set up yet. Someone who already uses
  // Orkivo without an AI tool (workspaces, accounts) is not sent through it.
  const [onboarding, setOnboarding] = useState(false);
  useEffect(() => {
    if (localStorage.getItem(ONBOARDING_KEY) === "done") return;
    void Promise.all([api.listConnectionProfiles(), api.listAccounts(), api.listWorkspaces()]).then(
      (lists) => { if (lists.every((l) => l.length === 0)) setOnboarding(true); }, () => {});
  }, []);
  const [chatActivity, setChatActivity] = useState<ChatActivity>({ open: 0, working: [] });
  const [chatFocus, setChatFocus] = useState<{ id: string; n: number } | null>(null);
  const openChatTab = (id: string) => { setChatFocus((f) => ({ id, n: (f?.n ?? 0) + 1 })); setSection("Chats"); };
  const [chatNotes, setChatNotes] = useState<ChatCompletion[]>([]);
  const chatFinished = useCallback((chatId: string, title: string, failed: boolean) => {
    setChatNotes((n) => [...n, { id: `${chatId}:${Date.now()}`, chatId, title, failed }].slice(-3));
    playSound("finished");
    void api.notifyAway(failed ? "Chat reply failed" : "Chat reply is ready", title, `chat:${chatId}`);
  }, []);
  const chatAsking = useCallback((chatId: string, title: string) => {
    setChatNotes((n) => [...n, { id: `${chatId}:ask:${Date.now()}`, chatId, title, failed: false, asking: true }].slice(-3));
    playSound("asking");
    void api.notifyAway("Chat needs your approval", title, `chat:${chatId}`);
  }, []);
  const dismissChatNote = useCallback((id: string) => setChatNotes((n) => n.filter((x) => x.id !== id)), []);
  const [errors, setErrors] = useState<ErrorNote[]>([]);
  const showError = useCallback((title: string, message: string) => {
    // The same problem again (e.g. clicking the same tool twice) moves its toast to the end instead of stacking copies.
    setErrors((all) => [...all.filter((x) => x.title !== title || x.message !== message), { id: `${Date.now()}:${all.length}`, title, message }].slice(-3));
    // Errors in front of the user stay silent: they usually follow a click.
    void api.notifyAway(title, message, null).then((away) => { if (away) playSound("finished"); });
  }, []);
  const dismissError = useCallback((id: string) => setErrors((all) => all.filter((x) => x.id !== id)), []);
  const [chatStart, setChatStart] = useState<{ folder: string; n: number } | null>(null);
  const openChat = (workspace: Workspace) => {
    setChatStart((c) => ({ folder: workspace.rootPath!, n: (c?.n ?? 0) + 1 }));
    setSection("Chats");
  };
  // Every web link opens in the default browser, which also gets the focus.
  useEffect(() => {
    const open = (e: MouseEvent) => {
      const link = e.target instanceof Element ? e.target.closest<HTMLAnchorElement>("a[target=_blank]") : null;
      if (!link || e.defaultPrevented || !/^https?:$/.test(link.protocol)) return;
      e.preventDefault();
      void api.openLink(link.href).catch((error) => showError("Couldn't open the link", errorMessage(error)));
    };
    document.addEventListener("click", open);
    return () => document.removeEventListener("click", open);
  }, [showError]);
  // A click on a system notification opens what it was about.
  const openTarget = useRef<(target: string) => void>(() => {});
  useEffect(() => {
    openTarget.current = (target) => {
      const [kind, id] = [target.slice(0, target.indexOf(":")), target.slice(target.indexOf(":") + 1)];
      if (kind === "chat") openChatTab(id);
      if (kind === "session" && live[id]) openTerminal(id);
    };
  });
  useEffect(() => {
    const stop = listen<string>("notification-open", ({ payload }) => openTarget.current(payload));
    return () => void stop.then((off) => off()).catch(() => {});
  }, []);
  const finishOnboarding = (result: OnboardingResult) => {
    localStorage.setItem(ONBOARDING_KEY, "done");
    setOnboarding(false);
    if ("later" in result) setSection("Workspaces");
    // Simple mode works in Chats; Developer mode opens a terminal session.
    else if (developer && result.selection) openSession(result.workspace.id, result.selection);
    else openChat(result.workspace);
  };
  const searchItems: SearchItem[] = [
    ...sections.map((page) => {
      const Icon = SECTION_ICONS[page];
      return { id: `page-${page}`, label: page, kind: "Page", icon: <Icon />, run: () => { if (page === "Spaces") setSpace(""); setSection(page); } };
    }),
    ...SETTINGS_TABS.map((tab) => ({
      id: `settings-${tab}`, label: tab, kind: "Settings", icon: <SettingsIcon />,
      run: () => { setSettingsTab(tab); setSection("Settings"); },
    })),
    ...Object.entries(developer ? live : {}).map(([key, agent]) => ({
      id: `agent-${key}`, label: [agent.workspace, agent.account].filter(Boolean).join(" – "), kind: "Agent", icon: <Bot />,
      run: () => openTerminal(key),
    })),
    ...searchWorkspaces.filter((w) => w.rootPath).map((w) => ({
      id: `ws-${w.id}`, label: w.name, kind: "Workspace", icon: <SquareTerminal />, run: () => openShell(w),
    })),
    ...(developer ? [{ id: "space-local", label: "Local", kind: "Space", icon: <Monitor />, run: () => { setSpace(""); setSection("Spaces"); } }] : []),
    ...(developer ? hosts ?? [] : []).map((host) => ({
      id: `host-${host.id}`, label: host.name, kind: "SSH host", icon: <Server />,
      run: () => { setSpace(host.id); setSection("Spaces"); },
    })),
  ];
  return (
    <div className="flex h-screen overflow-hidden bg-background text-foreground">
      <nav aria-label="Main" className="flex w-36 shrink-0 flex-col gap-1 overflow-hidden border-r border-sidebar-border bg-sidebar p-3 text-sidebar-foreground [&_.text-sm]:text-[12px] [&_.text-xs]:text-[11px] [&_button_svg:not([class*='size-'])]:size-3.5">
        <SearchBox items={searchItems} onOpen={() => void api.listWorkspaces().then(setSearchWorkspaces, () => {})} />
        <ul aria-label="Pages" className="flex shrink-0 flex-col gap-0.5">
          {sections.map((s) => {
            const Icon = SECTION_ICONS[s];
            return (
              <li key={s}>
                <Button
                  variant="ghost"
                  title={s}
                  // Active page: tinted background, bold label and a brand bar (not colour alone).
                  className="h-7 w-full justify-start gap-2 px-2 aria-[current=page]:bg-sidebar-accent aria-[current=page]:font-semibold aria-[current=page]:shadow-[inset_3px_0_0_var(--brand)]"
                  aria-current={s === section && (s !== "Spaces" || space === "") ? "page" : undefined}
                  onClick={() => { if (s === "Spaces") setSpace(""); setSection(s); }}
                >
                  <Icon aria-hidden /> {s}
                  {s === "Chats" && chatActivity.open > 0 && (
                    <span aria-label={`${chatActivity.open} open chats`} className="ml-auto rounded-sm bg-brand/20 px-1 font-mono text-[10px] text-brand">{chatActivity.open}</span>
                  )}
                </Button>
                {s === "Spaces" && (
                  <ul aria-label="Spaces" className="ml-3 flex flex-col gap-0.5 border-l border-sidebar-border pl-1">
                    <li>
                      <Button variant="ghost" title="This computer" className="h-6 w-full justify-start gap-1.5 px-2 aria-[current=page]:bg-sidebar-accent aria-[current=page]:font-semibold"
                        aria-current={section === "Spaces" && space === "" ? "page" : undefined}
                        onClick={() => { setSpace(""); setSection("Spaces"); }}>
                        <Monitor aria-hidden /> Local
                      </Button>
                      <SpaceTabs tabs={tabs.filter((tab) => (tab.hostId ?? "") === "")} current={section === "Spaces"} onOpen={openTerminal} />
                    </li>
                    {hosts?.map((host) => (
                      <li key={host.id}>
                        <Button variant="ghost" title={`ssh ${host.destination}${host.port ? ` -p ${host.port}` : ""}`}
                          className="h-6 w-full justify-start gap-1.5 px-2 aria-[current=page]:bg-sidebar-accent aria-[current=page]:font-semibold"
                          aria-current={section === "Spaces" && space === host.id ? "page" : undefined}
                          onClick={() => { setSpace(host.id); setSection("Spaces"); }}>
                          <Server aria-hidden /> <span className="truncate">{host.name}</span>
                        </Button>
                      <SpaceTabs tabs={tabs.filter((tab) => (tab.hostId ?? "") === host.id)} current={section === "Spaces"} onOpen={openTerminal} />
                      </li>
                    ))}
                    <li><HostsDialog hosts={hosts ?? []} onChange={reloadHosts} /></li>
                  </ul>
                )}
              </li>
            );
          })}
        </ul>
        {developer ? <Agents live={live} onSession={openTerminal} /> : <WorkingChats chats={chatActivity.working} onOpen={openChatTab} />}
        <div className="flex shrink-0 items-center gap-1 border-t border-sidebar-border pt-2">
          <Button variant="ghost" size="icon" aria-label="Settings" title="Settings"
            className="aria-[current=page]:bg-sidebar-accent"
            aria-current={section === "Settings" ? "page" : undefined} onClick={() => setSection("Settings")}>
            <SettingsIcon aria-hidden />
          </Button>
          <Button variant="ghost" size="icon" aria-label={dark ? "Switch to light mode" : "Switch to dark mode"}
            title={dark ? "Light mode" : "Dark mode"} onClick={toggleTheme}>
            {dark ? <Sun aria-hidden /> : <Moon aria-hidden />}
          </Button>
          <Button variant="ghost" size="icon" aria-label={developer ? "Switch to simple mode" : "Switch to developer mode"}
            title={developer ? "Developer mode (click for Simple)" : "Simple mode (click for Developer)"} onClick={() => { if (developer && section === "Spaces") setSection("Overview"); toggleDeveloper(); }}>
            {developer ? <Code aria-hidden /> : <MessagesSquare aria-hidden />}
          </Button>
        </div>
      </nav>
      <main className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden p-4">
        {/* Page header with the Orkivo banner on the right, on the Orkivo sky background. */}
        <header aria-label="Page header" className="office-sky office-brand mb-3 flex shrink-0 items-center justify-between gap-3">
          <div className="office-skyline" aria-hidden="true"><span /><span /><span /><span /></div>
          <h1 className="relative font-heading text-xl font-semibold">{section}</h1>
          <div className="relative flex flex-col items-end font-heading text-lg font-bold tracking-widest">
            <div className="flex items-center gap-2.5">
              <span aria-hidden="true" className="orkivo-mark">
                {Array.from({ length: 9 }, (_, index) => <span key={index} />)}
              </span>
              <span>Orkivo</span>
            </div>
            <AppUpdates sessionActive={Object.keys(live).length > 0} toastRoot={toastRoot} />
          </div>
        </header>
        {section === "Overview" && (
          <Office live={live} onSession={openTerminal} onWorkspace={developer ? openShell : openChat} onManage={() => setSection("Workspaces")}>
            <AccountUsage live={live}
              onSession={openTerminal} />
          </Office>
        )}
        {section === "Workspaces" && <Workspaces onStartSession={developer ? setLaunchWorkspace : undefined} onChat={openChat} onTerminal={developer ? openShell : undefined} />}
        {/* Always mounted so live sessions keep their output channel while other pages are shown. */}
        <Workbench kind="terminal" visible={section === "Spaces"} onLive={receiveLive} onTabs={setTabs} request={sessionRequest} focusKey={terminalFocus} onNavigate={navigate}
          space={space} hosts={hosts} />
        {/* Kept mounted so a reply keeps streaming while another page is shown. */}
        <div hidden={section !== "Chats"} className="min-h-0 flex-1 data-hidden:hidden"><Chats visible={section === "Chats"} startIn={chatStart} focus={chatFocus} onActivity={setChatActivity} onFinished={chatFinished} onAsking={chatAsking} /></div>
        {section === "Settings" && <Settings tab={settingsTab} onTab={setSettingsTab} />}
        {!isSessions && (
          <footer className="mt-auto flex shrink-0 flex-wrap items-center justify-between gap-2 border-t border-border pt-2 font-mono text-xs text-muted-foreground">
            <span>Local machine</span>
            <span>{Object.keys(live).length ? `${Object.keys(live).length} active` : "No active terminal"}</span>
          </footer>
        )}
      </main>
      {launchWorkspace && (
        <StartWorkspaceSession workspace={launchWorkspace}
          onClose={() => setLaunchWorkspace(null)}
          onConfirmProvider={() => {
            setLaunchWorkspace(null);
            navigate("Accounts");
          }}
          onStart={(selection, workspaceId) => {
            setLaunchWorkspace(null);
            openSession(workspaceId, selection);
          }} />
      )}
      {onboarding && <Onboarding onDone={finishOnboarding} onError={showError} />}
      <div ref={setToastRoot} className="pointer-events-none fixed right-4 bottom-4 z-[70] flex w-80 max-w-[calc(100vw-2rem)] flex-col gap-2">
        {errors.map((note) => <ErrorToast key={note.id} note={note} onDismiss={dismissError} />)}
        {chatNotes.map((note) => <ChatFinishedToast key={note.id} completion={note} onDismiss={dismissChatNote} onOpen={openChatTab} />)}
        {developer && notifications.map((notification) => (
          <AgentFinishedToast key={notification.id} completion={notification} onDismiss={dismissNotification}
            onSession={live[notification.key]?.id === notification.agent.id ? openTerminal : undefined} />
        ))}
      </div>
    </div>
  );
}

const Empty = ({ text }: { text: string }) => <p className="text-muted-foreground">{text}</p>;

function Providers() {
  const [providers, setProviders] = useState<ProviderStatus[] | null>(null);
  const [profiles, setProfiles] = useState<ConnectionProfile[]>([]);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    Promise.all([api.listProviders(), api.listConnectionProfiles()]).then(([p, c]) => {
      setProviders(p);
      setProfiles(c);
    }, (e) => setError(errorMessage(e)));
  }, []);
  const confirm = (p: ProviderStatus) => {
    setError(null);
    api.confirmExecutable(p.kind).then(
      (c) => setProfiles((all) => [...all.filter((x) => x.providerKind !== c.providerKind), c]),
      (e) => setError(errorMessage(e)),
    );
  };
  if (!providers) return error ? <p role="alert" className="text-destructive">{error}</p> : <p className="text-muted-foreground">Detecting providers…</p>;
  const label = { claudeCode: "Claude Code", codex: "Codex CLI" };
  return (
    <div className="flex flex-col gap-4">
      {error && <p role="alert" className="text-destructive">{error}</p>}
      <div className="grid gap-4 sm:grid-cols-2">
        {providers.map((p) => {
          const profile = profiles.find((c) => c.providerKind === p.kind);
          const unknown = Object.entries(p.capabilities).filter(([, v]) => v === "unknown").length;
          return (
            <Card key={p.kind}>
              <CardHeader>
                <CardTitle className="flex items-center gap-2">
                  {label[p.kind]}
                  <Badge variant={p.detection.status === "found" ? "default" : "outline"}>
                    {p.detection.status === "found" ? "Installed" : "Not found"}
                  </Badge>
                  {profile && <Badge variant="secondary">Confirmed</Badge>}
                </CardTitle>
                <CardDescription>
                  {p.detection.status === "found"
                    ? `${p.detection.version ?? "Version unknown"} · ${p.detection.path}`
                    : "Not found on PATH. Install it with the provider's official instructions, then reopen Orkivo."}
                </CardDescription>
              </CardHeader>
              <CardContent className="flex flex-col gap-2 text-sm text-muted-foreground">
                <p>Terminal launch: {p.capabilities.ptyLaunch}. Other capabilities unknown: {unknown}.</p>
                {profile && <p className="break-all">Confirmed executable: {profile.executablePath}</p>}
                {profile?.pathNow && <p className="break-all">PATH now resolves to {profile.pathNow} (likely an update). Re-confirm to use it.</p>}
                <p>Sign-in happens in the provider's own CLI. Orkivo does not read credentials.</p>
                {p.detection.status === "found" && (
                  <Button variant="outline" size="sm" className="self-start" onClick={() => confirm(p)}>
                    {profile ? "Re-confirm executable" : "Confirm executable"}
                  </Button>
                )}
              </CardContent>
            </Card>
          );
        })}
      </div>
    </div>
  );
}

/** Add or remove SSH hosts. Orkivo stores only the target; `ssh` handles keys and host verification. */
function HostsDialog({ hosts, onChange }: { hosts: SshHost[]; onChange: () => void }) {
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [destination, setDestination] = useState("");
  const [port, setPort] = useState("");
  const [error, setError] = useState<string | null>(null);
  const add = (e: FormEvent) => {
    e.preventDefault();
    setError(null);
    api.addSshHost(name.trim(), destination.trim(), port.trim() ? Number(port) : null).then(
      () => { setName(""); setDestination(""); setPort(""); onChange(); },
      (failure) => setError(errorMessage(failure)),
    );
  };
  const remove = (id: string) => api.removeSshHost(id).then(onChange, (failure) => setError(errorMessage(failure)));
  return (
    <Dialog.Root open={open} onOpenChange={(next) => { setOpen(next); setError(null); }}>
      <Dialog.Trigger render={<Button variant="ghost" title="Add an SSH host"
        className="h-6 w-full justify-start gap-1.5 px-2 text-muted-foreground" />}>
        <Plus aria-hidden /> Add host
      </Dialog.Trigger>
      <DialogContent title="SSH hosts" description="Remote spaces open with your system ssh, so keys, passwords and ~/.ssh/config work as usual. Orkivo stores only the host name and port.">
        <form onSubmit={add} aria-label="Add SSH host" className="flex flex-col gap-2">
          <Input aria-label="Host name" placeholder="vps" value={name} onChange={(e) => setName(e.target.value)} />
          <Input aria-label="SSH destination" placeholder="user@example.com or ssh-config alias" value={destination} onChange={(e) => setDestination(e.target.value)} />
          <Input aria-label="Port" placeholder="Port (optional, default 22)" inputMode="numeric" value={port} onChange={(e) => setPort(e.target.value)} />
          {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
          <Button type="submit" disabled={!name.trim() || !destination.trim()}><Plus aria-hidden /> Add host</Button>
        </form>
        {hosts.length > 0 && (
          <ul aria-label="SSH hosts" className="mt-3 flex flex-col gap-1 border-t pt-3">
            {hosts.map((host) => (
              <li key={host.id} className="flex items-center gap-2 text-sm">
                <Server aria-hidden className="size-4 shrink-0" />
                <span className="font-medium">{host.name}</span>
                <span className="mr-auto truncate font-mono text-xs text-muted-foreground">{host.destination}{host.port ? `:${host.port}` : ""}</span>
                <Button variant="ghost" size="icon" aria-label={`Remove ${host.name}`} title="Remove host (closes its tabs)"
                  onClick={() => void remove(host.id)}><Trash2 aria-hidden /></Button>
              </li>
            ))}
          </ul>
        )}
      </DialogContent>
    </Dialog.Root>
  );
}

function Settings({ tab, onTab }: { tab: SettingsTab; onTab: (tab: SettingsTab) => void }) {
  return (
    <Tabs.Root value={tab} onValueChange={(value) => onTab(value as SettingsTab)} className="flex min-h-0 flex-1 flex-col gap-3">
      <Tabs.List aria-label="Settings sections" className="flex shrink-0 gap-2 border-b border-border pb-1">
        {SETTINGS_TABS.map((name) => (
          <Tabs.Tab key={name} value={name} className="px-3 py-1.5 text-sm font-medium text-muted-foreground data-active:bg-accent data-active:text-foreground">
            {name}
          </Tabs.Tab>
        ))}
      </Tabs.List>
      <Tabs.Panel value="Accounts" className="flex min-h-0 flex-1 flex-col"><Accounts providerSetup={<Providers />} /></Tabs.Panel>
      <Tabs.Panel value="MCP" className="flex min-h-0 flex-1 flex-col"><Mcp /></Tabs.Panel>
      <Tabs.Panel value="Databases" className="flex min-h-0 flex-1 flex-col"><Databases /></Tabs.Panel>
      <Tabs.Panel value="Plugins" className="flex min-h-0 flex-1 flex-col"><Plugins /></Tabs.Panel>
      <Tabs.Panel value="Skills" className="flex min-h-0 flex-1 flex-col"><Skills /></Tabs.Panel>
      <Tabs.Panel value="General" className="flex min-h-0 flex-1 flex-col">
        <ul aria-label="Settings" tabIndex={0} className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto overscroll-contain p-1">
          <li><PrivacyCard /></li>
          <li><HostCard /></li>
          <li><RemoteCard /></li>
          <li><UninstallCard /></li>
        </ul>
      </Tabs.Panel>
    </Tabs.Root>
  );
}

function Workspaces({ onStartSession, onChat, onTerminal }: { onStartSession?: (workspace: Workspace) => void; onChat: (workspace: Workspace) => void; onTerminal?: (workspace: Workspace) => void }) {
  const [items, setItems] = useState<Workspace[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [rootPath, setRootPath] = useState("");

  const reload = () => api.listWorkspaces().then(setItems, (e) => setError(errorMessage(e)));
  useEffect(() => void reload(), []);

  const create = (e: FormEvent) => {
    e.preventDefault();
    setError(null);
    api.createWorkspace(name, rootPath.trim() || null).then(
      () => (setName(""), setRootPath(""), reload()),
      (e) => setError(errorMessage(e)),
    );
  };
  const pickFolder = async () => {
    const dir = await api.pickFolder().catch((e) => (setError(errorMessage(e)), null));
    if (dir) setRootPath(dir);
  };

  return (
    <div className="flex min-h-0 w-full min-w-0 flex-1 flex-col gap-4">
      <Card className="shrink-0">
        <CardHeader>
          <CardTitle>New workspace</CardTitle>
          <CardDescription>
            Orkivo stores only metadata. Choosing a folder does not sandbox agents, and removing a workspace never deletes files.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <form onSubmit={create} className="grid gap-3 sm:grid-cols-[12rem_1fr]" aria-label="Create workspace">
            <label className="flex flex-col gap-1 text-sm font-medium">
              Name
              <Input aria-label="Workspace name" placeholder="My project" value={name} onChange={(e) => setName(e.target.value)} />
            </label>
            <div className="flex flex-col gap-1 text-sm font-medium">
              <label htmlFor="ws-folder">Folder (optional, needed for terminal sessions)</label>
              <div className="flex gap-2">
                <Input id="ws-folder" aria-label="Folder path" placeholder="/absolute/folder/path" value={rootPath} onChange={(e) => setRootPath(e.target.value)} />
                <Button type="button" variant="outline" onClick={pickFolder}>
                  <FolderOpen /> Choose folder…
                </Button>
              </div>
            </div>
            <div className="sm:col-span-2">
              <Button type="submit">Create</Button>
            </div>
          </form>
        </CardContent>
      </Card>
      {error && <p role="alert" className="text-destructive">{error}</p>}
      {items?.length === 0 && <Empty text="No workspaces yet. Create one to get started." />}
      <ul className="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto overscroll-contain p-1" aria-label="Workspaces" tabIndex={0}>
        {items?.map((w) => (
          <li key={w.id} className="flex items-center gap-3 rounded-lg neo-surface bg-card p-3">
            <Folder aria-hidden className="size-4 shrink-0 text-muted-foreground" />
            <div className="min-w-0 flex-1">
              <div className="font-medium">{w.name}</div>
              <div className="truncate text-xs text-muted-foreground">{w.rootPath ?? "No folder"}</div>
              {!w.rootPath && (
                <div className="text-xs text-muted-foreground">
                  Terminal sessions need a folder. Create a workspace with a folder above (Choose folder…) to start one.
                </div>
              )}
            </div>
            {w.rootPath && <>
              {onTerminal && <Button variant="outline" size="icon" aria-label={`Open terminal in ${w.name}`} title="Open terminal"
                onClick={() => onTerminal(w)}><SquareTerminal aria-hidden /></Button>}
              {onStartSession
                ? <Button size="icon" aria-label={`New agent in ${w.name}`} title="New agent"
                  onClick={() => onStartSession(w)}><Bot aria-hidden /></Button>
                : <Button size="icon" aria-label={`New chat in ${w.name}`} title="New chat in this folder"
                  onClick={() => onChat(w)}><MessagesSquare aria-hidden /></Button>}
            </>}
            <RenameWorkspace w={w} onDone={reload} />
            <RemoveWorkspace w={w} onDone={reload} />
          </li>
        ))}
      </ul>
    </div>
  );
}

function RenameWorkspace({ w, onDone }: { w: Workspace; onDone: () => void }) {
  const [open, setOpen] = useState(false);
  const [name, setName] = useState(w.name);
  const [error, setError] = useState<string | null>(null);
  const submit = (e: FormEvent) => {
    e.preventDefault();
    api.renameWorkspace(w.id, name).then(() => (setOpen(false), onDone()), (e) => setError(errorMessage(e)));
  };
  return (
    <Dialog.Root open={open} onOpenChange={(o) => (setOpen(o), o && (setName(w.name), setError(null)))}>
      <Dialog.Trigger render={<Button variant="outline" size="icon" aria-label="Rename" title="Rename" />}><Pencil aria-hidden /></Dialog.Trigger>
      <DialogContent title="Rename workspace" description={`Current name: ${w.name}`}>
        <form onSubmit={submit} className="flex flex-col gap-3">
          <Input aria-label="New name" value={name} onChange={(e) => setName(e.target.value)} />
          {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
          <div className="flex justify-end gap-2">
            <Dialog.Close render={<Button type="button" variant="ghost" />}>Cancel</Dialog.Close>
            <Button type="submit">Save</Button>
          </div>
        </form>
      </DialogContent>
    </Dialog.Root>
  );
}

function RemoveWorkspace({ w, onDone }: { w: Workspace; onDone: () => void }) {
  const [open, setOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const remove = () =>
    api.deleteWorkspace(w.id).then(() => (setOpen(false), onDone()), (e) => setError(errorMessage(e)));
  return (
    <AlertDialog.Root open={open} onOpenChange={(o) => (setOpen(o), setError(null))}>
      <AlertDialog.Trigger render={<Button variant="destructive" size="icon" aria-label="Remove" title="Remove" />}><Trash2 aria-hidden /></AlertDialog.Trigger>
      <AlertDialogContent
        title={`Remove “${w.name}”?`}
        description={`Its conversations and session history are removed from Orkivo. Files${w.rootPath ? ` in ${w.rootPath}` : ""} are not touched.`}
      >
        {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
        <div className="flex justify-end gap-2">
          <AlertDialog.Close render={<Button variant="ghost" />}>Cancel</AlertDialog.Close>
          <Button variant="destructive" onClick={remove}>Remove workspace</Button>
        </div>
      </AlertDialogContent>
    </AlertDialog.Root>
  );
}

/** Terminals of one space, listed under it in the sidebar like herdr. */
function SpaceTabs({ tabs, current, onOpen }: { tabs: TabInfo[]; current: boolean; onOpen: (key: string) => void }) {
  if (tabs.length === 0) return null;
  return (
    <ul aria-label="Terminals" className="ml-3 flex flex-col border-l border-sidebar-border pl-1">
      {tabs.map((tab) => (
        <li key={tab.key}>
          <Button variant="ghost" title={tab.label}
            className="h-5 w-full justify-start gap-1 px-1.5 text-[10px]! aria-[current=true]:bg-sidebar-accent aria-[current=true]:font-semibold"
            aria-current={current && tab.selected ? "true" : undefined} onClick={() => onOpen(tab.key)}>
            {tab.provider ? <ProviderIcon label={tab.provider} /> : <SquareTerminal aria-hidden className="size-3!" />}
            <span className="truncate">{tab.label}</span>
          </Button>
        </li>
      ))}
    </ul>
  );
}
