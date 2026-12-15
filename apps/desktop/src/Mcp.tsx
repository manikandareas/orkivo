import { useEffect, useState, type FormEvent } from "react";
import { Plug, Plus, RefreshCw, Trash2, X } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { ConfirmDialog, type ConfirmRequest } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api, errorMessage, loginKey, PROVIDERS, type Account, type DbhubOutcome, type DbhubTarget, type McpAccount, type McpSpec, type ProviderKind } from "@/ipc";

type Pair = [string, string];

/** Name/value rows; values are hidden like passwords since they often hold tokens. */
function Pairs({ legend, names, sep, rows, onChange }: { legend: string; names: string; sep: string; rows: Pair[]; onChange: (rows: Pair[]) => void }) {
  const set = (i: number, pair: Pair) => onChange(rows.map((r, j) => (j === i ? pair : r)));
  return (
    <fieldset className="grid gap-1 text-sm">
      <legend className="mb-1">{legend}</legend>
      {rows.map(([k, v], i) => (
        <div key={i} className="flex items-center gap-1">
          <Input aria-label={`${names} ${i + 1}`} value={k} onChange={(e) => set(i, [e.target.value, v])} className="min-w-0 flex-1" />
          <span aria-hidden>{sep}</span>
          <Input aria-label={`Value ${i + 1} of ${legend}`} type="password" autoComplete="off" value={v} onChange={(e) => set(i, [k, e.target.value])} className="min-w-0 flex-1" />
          <Button type="button" variant="ghost" size="icon" aria-label={`Remove row ${i + 1} of ${legend}`} onClick={() => onChange(rows.filter((_, j) => j !== i))}><X aria-hidden /></Button>
        </div>
      ))}
      <div><Button type="button" variant="outline" size="sm" onClick={() => onChange([...rows, ["", ""]])}><Plus aria-hidden /> Add {names.toLowerCase()}</Button></div>
    </fieldset>
  );
}

/** MCP servers per account, and a form that installs one in several accounts through the provider CLI (ADR 0022). */
export function Mcp() {
  const [installed, setInstalled] = useState<McpAccount[] | null>(null);
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [managed, setManaged] = useState<string[]>([]);
  const [error, setError] = useState("");
  const [provider, setProvider] = useState<ProviderKind>("claudeCode");
  const [picked, setPicked] = useState<string[]>([]);
  const [name, setName] = useState("");
  const [type, setType] = useState<McpSpec["type"]>("http");
  const [url, setUrl] = useState("");
  const [headers, setHeaders] = useState<Pair[]>([]);
  const [command, setCommand] = useState("");
  const [args, setArgs] = useState("");
  const [env, setEnv] = useState<Pair[]>([]);
  const [preview, setPreview] = useState<string[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [outcomes, setOutcomes] = useState<DbhubOutcome[] | null>(null);
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  // Result of a remove or refresh, shown beside the list rather than under the form.
  const [notice, setNotice] = useState<{ text: string; failed?: boolean } | null>(null);

  const load = () => api.mcpInstalled().then(setInstalled, (e) => { setInstalled([]); setNotice({ text: errorMessage(e), failed: true }); });
  const reload = () => { setInstalled(null); void load(); };
  useEffect(() => {
    void load();
    void api.listAccounts().then(setAccounts, () => {});
    void api.dbhubList().then((list) => setManaged(list.map((c) => c.name)), () => {});
  }, []);

  const providerLabel = (kind: string) => PROVIDERS.find((p) => p.kind === kind)?.label ?? kind;
  const label = (t: DbhubTarget) =>
    `${providerLabel(t.provider)} · ${t.accountId === null ? "default login" : accounts.find((a) => a.id === t.accountId)?.name ?? t.accountId}`;
  const targets: DbhubTarget[] = [
    { provider, accountId: null },
    ...accounts.filter((a) => a.providerKind === provider).map((a) => ({ provider, accountId: a.id })),
  ];
  const chosen = targets.filter((t) => picked.includes(loginKey(t)));
  const filled = (rows: Pair[]) => rows.filter(([k, v]) => k.trim() || v).map(([k, v]): Pair => [k.trim(), v]);
  const spec: McpSpec = type === "http"
    ? { type, url: url.trim(), headers: filled(headers) }
    : { type, command: command.trim(), args: args.split("\n").map((a) => a.trim()).filter(Boolean), env: filled(env) };
  // Any edit drops a shown preview, so what was reviewed is what runs.
  const edit = <T,>(set: (v: T) => void) => (v: T) => { set(v); setPreview(null); setOutcomes(null); };

  const review = async (e: FormEvent) => {
    e.preventDefault();
    setError("");
    try {
      setPreview(await api.mcpPreview(name.trim(), spec, chosen));
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };
  const install = async () => {
    setBusy(true);
    setError("");
    try {
      const result = await api.mcpInstall(name.trim(), spec, chosen);
      setOutcomes(result);
      setPreview(null);
      if (result.every((r) => r.ok)) {
        setName(""); setUrl(""); setHeaders([]); setCommand(""); setArgs(""); setEnv([]); setPicked([]);
      }
      reload();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusy(false);
    }
  };
  // window.confirm shows nothing in the app's webview, so the in-app dialog asks instead.
  const askRemove = (server: string, target: DbhubTarget) => setConfirm({
    title: `Remove ${server}?`,
    description: `Orkivo runs the provider's mcp remove for ${label(target)}. Other accounts keep it.`,
    action: "Remove", run: () => { setConfirm(null); void remove(server, target); },
  });
  const remove = async (server: string, target: DbhubTarget) => {
    setBusy(true);
    setError("");
    setNotice(null);
    try {
      await api.mcpRemove(server, target);
      setNotice({ text: `Removed ${server} from ${label(target)}.` });
      reload();
    } catch (failure) {
      setNotice({ text: `Could not remove ${server}: ${errorMessage(failure)}`, failed: true });
    } finally {
      setBusy(false);
    }
  };

  const ready = name.trim() && chosen.length > 0 && (type === "http" ? url.trim() : command.trim());
  return (
    <div className="grid min-h-0 flex-1 auto-rows-max grid-cols-[minmax(0,1fr)] content-start gap-4 overflow-y-auto overscroll-contain p-1 lg:auto-rows-auto lg:grid-cols-[minmax(0,3fr)_minmax(0,1fr)] lg:grid-rows-[minmax(0,1fr)] lg:overflow-hidden">
      <Card className="lg:max-h-full lg:self-start lg:overflow-y-auto lg:overscroll-contain">
        <CardHeader className="flex flex-row items-center justify-between gap-2">
          <div className="grid gap-1">
            <CardTitle className="flex items-center gap-2"><Plug aria-hidden className="size-4" /> Installed MCP servers</CardTitle>
            <CardDescription>What each account has at user scope. Values of headers and environment variables are never shown.</CardDescription>
          </div>
          <Button variant="outline" size="sm" disabled={installed === null} onClick={reload}><RefreshCw aria-hidden /> Refresh</Button>
        </CardHeader>
        <CardContent>
          {notice && <p role={notice.failed ? "alert" : "status"} className={`mb-2 text-sm ${notice.failed ? "text-destructive" : "text-muted-foreground"}`}>{notice.text}</p>}
          {installed === null ? <p className="text-sm text-muted-foreground">Loading…</p> : (
            <ul aria-label="Accounts" className="grid grid-cols-[minmax(0,1fr)] gap-3">
              {installed.map((acc) => (
                <li key={loginKey(acc.target)}>
                  <section aria-label={label(acc.target)} className="grid grid-cols-[minmax(0,1fr)] gap-1 text-sm">
                    <h3 className="font-medium">{label(acc.target)}</h3>
                    {acc.error ? <p className="text-xs text-muted-foreground">Not read: {acc.error}</p>
                      : acc.servers.length === 0 ? <p className="text-xs text-muted-foreground">No MCP servers.</p>
                      : (
                        <ul className="divide-y border-l pl-2">
                          {acc.servers.map((s) => (
                            <li key={s.name} className="flex items-center gap-2 py-1">
                              <span className="font-medium">{s.name}</span>
                              <Badge variant="outline">{s.transport}</Badge>
                              {managed.includes(s.name) && <Badge variant="outline">managed by Databases</Badge>}
                              <code className="min-w-0 flex-1 truncate text-xs text-muted-foreground" title={s.address}>
                                {[s.address, ...s.headerKeys.map((h) => `${h}: ••••`), ...s.envKeys.map((k) => `${k}=••••`)].join("  ")}
                              </code>
                              <Button variant="ghost" size="icon" aria-label={`Remove ${s.name} from ${label(acc.target)}`} title="Remove"
                                disabled={busy || managed.includes(s.name)} onClick={() => askRemove(s.name, acc.target)}><Trash2 aria-hidden /></Button>
                            </li>
                          ))}
                        </ul>
                      )}
                  </section>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
      <Card className="lg:max-h-full lg:self-start lg:overflow-y-auto lg:overscroll-contain">
        <CardHeader>
          <CardTitle>Install MCP server</CardTitle>
          <CardDescription>
            Orkivo runs the provider's own <code>mcp add</code> in each account you pick. An MCP server runs with your permissions:
            install only servers you trust. Header and environment values are saved by the provider in the account's config file as plain text.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <form aria-label="Install MCP server" className="grid gap-3" onSubmit={review}>
            <fieldset className="flex gap-4 text-sm">
              <legend className="mb-1">Provider</legend>
              {PROVIDERS.map((p) => (
                <label key={p.kind} className="flex items-center gap-2">
                  <input type="radio" name="mcp-provider" checked={provider === p.kind} onChange={() => { edit(setProvider)(p.kind); setPicked([]); }} />
                  {p.label}
                </label>
              ))}
            </fieldset>
            <fieldset className="grid gap-1 text-sm">
              <legend className="mb-1">Accounts</legend>
              {targets.map((t) => (
                <label key={loginKey(t)} className="flex items-center gap-2">
                  <input type="checkbox" checked={picked.includes(loginKey(t))}
                    onChange={(e) => edit(setPicked)(e.target.checked ? [...picked, loginKey(t)] : picked.filter((k) => k !== loginKey(t)))} />
                  {label(t)}
                </label>
              ))}
            </fieldset>
            <label className="grid gap-1 text-sm">Name
              <Input value={name} onChange={(e) => edit(setName)(e.target.value)} placeholder="my-server" required />
            </label>
            <fieldset className="flex gap-4 text-sm">
              <legend className="mb-1">Type</legend>
              <label className="flex items-center gap-2"><input type="radio" name="mcp-type" checked={type === "http"} onChange={() => edit(setType)("http")} /> Remote (HTTP)</label>
              <label className="flex items-center gap-2"><input type="radio" name="mcp-type" checked={type === "stdio"} onChange={() => edit(setType)("stdio")} /> Local command (stdio)</label>
            </fieldset>
            {type === "http" ? (
              <>
                <label className="grid gap-1 text-sm">URL
                  <Input value={url} onChange={(e) => edit(setUrl)(e.target.value)} placeholder="https://example.com/mcp" required />
                  <span className="text-xs text-muted-foreground">https://, or http:// for 127.0.0.1 and localhost only.</span>
                </label>
                {provider === "codex"
                  ? <p className="text-xs text-muted-foreground">Codex cannot set headers from its CLI.</p>
                  : <Pairs legend="Headers" names="Header" sep=":" rows={headers} onChange={edit(setHeaders)} />}
              </>
            ) : (
              <>
                <label className="grid gap-1 text-sm">Command
                  <Input value={command} onChange={(e) => edit(setCommand)(e.target.value)} placeholder="npx" required />
                </label>
                <label className="grid gap-1 text-sm">Arguments (one per line)
                  <textarea className="min-h-16 border bg-transparent p-2 font-mono text-xs" value={args} onChange={(e) => edit(setArgs)(e.target.value)} placeholder={"-y\n@scope/server"} />
                </label>
                <Pairs legend="Environment variables" names="Variable" sep="=" rows={env} onChange={edit(setEnv)} />
              </>
            )}
            <div><Button type="submit" variant="outline" disabled={!ready}>Review</Button></div>
          </form>
          {preview && (
            <section aria-label="Review MCP server" className="mt-3 grid gap-2 border p-3 text-sm">
              <p>Orkivo will run, for each account:</p>
              <pre className="overflow-x-auto bg-muted p-2 text-xs">{preview.join("\n")}</pre>
              <div className="flex gap-2">
                <Button onClick={() => void install()} disabled={busy}>Install</Button>
                <Button variant="ghost" onClick={() => setPreview(null)} disabled={busy}>Cancel</Button>
              </div>
            </section>
          )}
          {error && <p role="alert" className="mt-2 text-sm text-destructive">{error}</p>}
          {outcomes && (
            <ul aria-label="Results" className="mt-2 grid gap-1 text-sm">
              {outcomes.map((o) => (
                <li key={loginKey(o.target)} className={o.ok ? "text-success" : "text-destructive"}>{label(o.target)}: {o.ok ? "installed" : o.message}</li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
      <ConfirmDialog request={confirm} onCancel={() => setConfirm(null)} />
    </div>
  );
}
