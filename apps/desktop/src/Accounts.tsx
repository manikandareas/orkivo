import { useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import { Check, FolderOpen, LogIn, Trash2, UserPlus } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { api, type AccountStatus, errorMessage, PROVIDERS, type Account, type ProviderKind } from "@/ipc";
import { ModelSelect } from "@/ModelSelect";
import { docsOf, SignInPanel } from "@/Onboarding";

/** Whether a Codex login is signed in and its plan, as Codex's app-server reports it. */
function CodexSignedIn({ accountId, refresh }: { accountId: string; refresh: number }) {
  const [status, setStatus] = useState<AccountStatus | null>(null);
  useEffect(() => {
    if (!refresh) return;
    let live = true;
    api.accountStatus(accountId).then((s) => { if (live) setStatus(s); }, () => { if (live) setStatus(null); });
    return () => { live = false; };
  }, [accountId, refresh]);
  if (!status) return null;
  return status.signedIn
    ? <Badge variant="secondary">signed in{status.plan ? ` · ${status.plan}` : ""}</Badge>
    : <Badge variant="outline">not signed in</Badge>;
}

export const selectClass = "h-8 border border-input bg-background px-2 text-sm";

/** Named provider logins (ADR 0013). Orkivo keeps only each login's folder and, for Claude, its default model. */
export function Accounts({ providerSetup }: { providerSetup?: ReactNode }) {
  const [items, setItems] = useState<Account[] | null>(null);
  const [provider, setProvider] = useState<ProviderKind>("claudeCode");
  const [name, setName] = useState("");
  const [folder, setFolder] = useState("");
  const [confirm, setConfirm] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState("");
  // The provider's own sign-in for one account; its output carries the link and any code prompt.
  const [signIn, setSignIn] = useState<{ account: Account; lines: string[] } | null>(null);
  const cancelled = useRef(false);
  // Each Codex account's status is read again only after its own sign-in ended.
  const [checked, setChecked] = useState<Record<string, number>>({});
  // A sign-in still running when the page closes would hold the provider's one sign-in slot.
  const running = useRef<ProviderKind | null>(null);
  useEffect(() => { running.current = signIn?.account.providerKind ?? null; });
  useEffect(() => () => { if (running.current) void api.setupCancel(running.current); }, []);

  const reload = () => api.listAccounts().then(setItems, (e) => setError(errorMessage(e)));
  useEffect(() => void reload(), []);
  const act = (p: Promise<unknown>) => {
    setError(null);
    p.then(reload, (e) => setError(errorMessage(e)));
  };
  const startSignIn = (account: Account) => {
    cancelled.current = false;
    setError(null);
    setNote("");
    setSignIn({ account, lines: [] });
    api.providerLogin(account.providerKind, account.id,
      (line) => setSignIn((s) => s && { ...s, lines: [...s.lines, line].slice(-50) }))
      .then(() => setNote(`Signed in to ${account.name}.`),
        (e) => { if (!cancelled.current) setError(`Sign-in didn't finish: ${errorMessage(e)}`); })
      .finally(() => {
        setSignIn(null);
        setChecked((c) => ({ ...c, [account.id]: (c[account.id] ?? 1) + 1 }));
      });
  };
  const cancelSignIn = () => {
    if (!signIn) return;
    cancelled.current = true;
    void api.setupCancel(signIn.account.providerKind);
  };
  const add = (e: FormEvent) => {
    e.preventDefault();
    setError(null);
    const existing = folder.trim();
    api.addAccount(provider, name.trim(), existing || null).then((account) => {
      setName("");
      setFolder("");
      void reload();
      // A new folder has no login yet: sign in right away. An existing folder may already have one.
      if (!existing) startSignIn(account);
    }, (e) => setError(errorMessage(e)));
  };
  const pick = () => void api.pickFolder().then((d) => d && setFolder(d), (e) => setError(errorMessage(e)));

  return (
    <div className="flex min-h-0 w-full min-w-0 flex-1 flex-col gap-4">
      <Card className="shrink-0">
        <CardHeader>
          <CardTitle>Add an account</CardTitle>
          <CardDescription>
            Each account is a separate login with its own settings, Skills and plugins. Adding one opens the provider's sign-in page in
            your browser. Orkivo never reads your login.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <form onSubmit={add} aria-label="Add account" className="flex flex-wrap items-end gap-2">
            <label className="flex flex-col gap-1 text-sm font-medium">
              Provider
              <select aria-label="Provider" className={selectClass} value={provider} onChange={(e) => setProvider(e.target.value as ProviderKind)}>
                {PROVIDERS.map((p) => <option key={p.kind} value={p.kind}>{p.label}</option>)}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-sm font-medium">
              Name
              <Input aria-label="Account name" placeholder="work" value={name} onChange={(e) => setName(e.target.value)} />
            </label>
            <Button type="submit" disabled={!name.trim() || !!signIn}><UserPlus aria-hidden /> {folder.trim() ? "Add" : "Add and sign in"}</Button>
            <details className="w-full text-sm" open={!!folder}>
              <summary className="cursor-pointer text-muted-foreground">Advanced: use a login folder you already have</summary>
              <div className="mt-2 flex flex-col gap-1">
                <label htmlFor="account-folder" className="font-medium">Existing folder</label>
                <div className="flex gap-2">
                  <Input id="account-folder" aria-label="Account folder" placeholder="Leave empty to create a new one" value={folder} onChange={(e) => setFolder(e.target.value)} />
                  <Button type="button" variant="outline" onClick={pick}><FolderOpen aria-hidden /> Choose…</Button>
                </div>
              </div>
            </details>
          </form>
          {signIn && (
            <div role="region" aria-label={`Sign in to ${signIn.account.name}`} className="mt-4 border-t pt-4">
              <p className="mb-2 text-sm font-medium">Signing in to {signIn.account.name}</p>
              <SignInPanel docs={docsOf(signIn.account.providerKind)} lines={signIn.lines} codeEntry={signIn.account.providerKind !== "codex"}
                onCode={(code) => void api.providerLoginInput(signIn.account.providerKind, code).catch((e) => setError(errorMessage(e)))}
                onCancel={cancelSignIn} />
            </div>
          )}
          {note && <p role="status" className="mt-3 text-sm text-muted-foreground">{note}</p>}
        </CardContent>
      </Card>

      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      <div role="region" aria-label="Provider accounts" tabIndex={0} className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto overscroll-contain p-1">
        {PROVIDERS.map((p) => {
          const mine = items?.filter((a) => a.providerKind === p.kind) ?? [];
          return (
            <Card key={p.kind} className="shrink-0">
              <CardHeader>
                <CardTitle>{p.label} accounts</CardTitle>
                <CardDescription>New {p.label} sessions use the default account unless you pick another one.</CardDescription>
              </CardHeader>
              <CardContent className="flex flex-col gap-2">
                <ul aria-label={`${p.label} accounts`} className="flex flex-col gap-2">
                  {items && mine.length === 0 && (
                    <li className="text-sm text-muted-foreground">No accounts yet. Sessions use the provider's own login ({p.home}).</li>
                  )}
                  {mine.map((a) => (
                    <li key={a.id} className="flex flex-wrap items-center gap-2 border bg-card p-2">
                      <span className="font-medium">{a.name}</span>
                      {a.isDefault && <Badge variant="secondary">default</Badge>}
                      {a.providerKind === "codex" && <CodexSignedIn accountId={a.id} refresh={checked[a.id] ?? 1} />}
                      <span className="mr-auto break-all font-mono text-xs text-muted-foreground">{a.configDir}</span>
                      <Button size="sm" variant="outline" disabled={!!signIn} onClick={() => startSignIn(a)}>
                        <LogIn aria-hidden /> Sign in
                      </Button>
                      {!a.isDefault && (
                        <Button size="sm" variant="outline" onClick={() => act(api.setDefaultAccount(a.id))}>
                          <Check aria-hidden /> Make default
                        </Button>
                      )}
                      {a.providerKind === "claudeCode" && (
                        <ModelSelect provider="claudeCode" accountId={a.id} className={selectClass} ariaLabel={`Model for ${a.name}`}
                          value={a.model ?? ""} defaultLabel="Claude default model"
                          onChange={(model) => act(api.setAccountModel(a.id, model || null))} />
                      )}
                      {confirm === a.id ? (
                        <Button size="sm" variant="destructive" onClick={() => (setConfirm(null), act(api.removeAccount(a.id)))}>Confirm remove</Button>
                      ) : (
                        <Button size="sm" variant="ghost" aria-label={`Remove ${a.name}`} onClick={() => setConfirm(a.id)}><Trash2 aria-hidden /></Button>
                      )}
                    </li>
                  ))}
                </ul>
              </CardContent>
            </Card>
          );
        })}
        {providerSetup && <section className="shrink-0 space-y-2" aria-labelledby="provider-setup-heading">
          <h2 id="provider-setup-heading" className="font-heading text-sm font-semibold">Provider setup</h2>
          {providerSetup}
        </section>}
      </div>
      <p className="text-xs text-muted-foreground">Remove only forgets the account in Orkivo; its folder and login stay on this computer.</p>
    </div>
  );
}
