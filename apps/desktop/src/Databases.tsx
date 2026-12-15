import { useEffect, useState, type FormEvent } from "react";
import { Database, Download, Pencil, Trash2, Upload } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { ConfirmDialog, type ConfirmRequest } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api, errorMessage, loginKey, PROVIDERS, type Account, type DbhubConnection, type DbhubOutcome, type DbhubShared, type DbhubTarget } from "@/ipc";


/** Database connections through DBHub (an MCP server) for chosen provider accounts; always read-only (ADR 0019). */
export function Databases() {
  const [connections, setConnections] = useState<DbhubConnection[] | null>(null);
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [error, setError] = useState("");
  const [name, setName] = useState("");
  const [dsn, setDsn] = useState("");
  const [showDsn, setShowDsn] = useState(false);
  const [imported, setImported] = useState<DbhubShared[] | null>(null);
  const [notice, setNotice] = useState("");
  const [picked, setPicked] = useState<string[]>([]);
  const [preview, setPreview] = useState<string[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [outcomes, setOutcomes] = useState<DbhubOutcome[] | null>(null);
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  // Accounts of one connection being edited: its name and the picked target keys.
  // `preview`: the provider commands Save would run, shown before anything runs.
  const [editing, setEditing] = useState<{ name: string; keys: string[]; before: string[]; preview?: string[] } | null>(null);
  const reload = () => api.dbhubList().then(setConnections, (e) => setError(errorMessage(e)));
  useEffect(() => {
    void reload();
    void api.listAccounts().then(setAccounts, () => {});
  }, []);

  const targets: { target: DbhubTarget; label: string }[] = [
    ...PROVIDERS.map((p) => ({ target: { provider: p.kind, accountId: null }, label: `${p.label} · default login` })),
    ...accounts.map((a) => ({
      target: { provider: a.providerKind, accountId: a.id },
      label: `${PROVIDERS.find((p) => p.kind === a.providerKind)?.label ?? a.providerKind} · ${a.name}`,
    })),
  ];
  const label = (t: DbhubTarget) => targets.find((x) => loginKey(x.target) === loginKey(t))?.label ?? loginKey(t);
  const chosen = targets.filter((t) => picked.includes(loginKey(t.target))).map((t) => t.target);
  // Any edit invalidates a shown preview, so what was reviewed is what runs.
  const edit = <T,>(set: (v: T) => void) => (v: T) => { set(v); setPreview(null); setOutcomes(null); };

  const review = async (e: FormEvent) => {
    e.preventDefault();
    setError("");
    try {
      setPreview(await api.dbhubPreview(name.trim(), chosen));
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };
  const add = async () => {
    setBusy(true);
    setError("");
    try {
      const result = await api.dbhubAdd(name.trim(), dsn, chosen);
      setOutcomes(result);
      setPreview(null);
      if (result.some((r) => r.ok)) {
        setName("");
        setDsn("");
        setShowDsn(false);
        setPicked([]);
      }
      await reload();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusy(false);
    }
  };
  const pick = (keys: string[]) => targets.filter((t) => keys.includes(loginKey(t.target))).map((t) => t.target);
  const reviewTargets = async () => {
    if (!editing) return;
    setError("");
    try {
      const added = editing.keys.filter((k) => !editing.before.includes(k));
      const removed = editing.before.filter((k) => !editing.keys.includes(k));
      setEditing({ ...editing, preview: await api.dbhubPreview(editing.name, pick(added), pick(removed)) });
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };
  const saveTargets = async () => {
    if (!editing) return;
    setBusy(true);
    setError("");
    try {
      setOutcomes(await api.dbhubSetTargets(editing.name, pick(editing.keys)));
      setEditing(null);
      await reload();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusy(false);
    }
  };
  const exportAll = async () => {
    setError("");
    setNotice("");
    try {
      const path = await api.dbhubExport((connections ?? []).map((c) => c.name));
      if (path) setNotice(`Exported to ${path} (passwords removed).`);
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };
  const openImport = async () => {
    setError("");
    setNotice("");
    try {
      const list = await api.dbhubOpenImport();
      if (list) setImported(list);
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };
  // Fills the form; the user adds the password and accounts, then reviews as usual.
  const use = (c: DbhubShared) => {
    edit(setName)(c.name);
    setDsn(c.dsn);
    setShowDsn(true);
  };
  // window.confirm shows nothing in the app's webview, so the in-app dialog asks instead.
  const askRemove = (conn: DbhubConnection) => setConfirm({
    title: `Remove ${conn.name}?`,
    description: "It is removed from its accounts. The database itself is not touched.",
    action: "Remove", run: () => { setConfirm(null); void remove(conn); },
  });
  const remove = async (conn: DbhubConnection) => {
    setBusy(true);
    try {
      setOutcomes(await api.dbhubRemove(conn.name));
      await reload();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto overscroll-contain p-1 *:shrink-0">
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2"><Database aria-hidden className="size-4" /> Databases</CardTitle>
          <CardDescription>
            Let agents query a database through <a className="underline" href="https://github.com/bytebase/dbhub" target="_blank" rel="noreferrer">DBHub</a>, an MCP server run with <code>npx</code> (Node 22.5+).
            Connections are always read-only: no DML or DDL. Agents are told to show each query with its plan and estimated time,
            and to ask you before running one estimated to take more than 10 seconds. Also use a database user that can only read.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <form aria-label="Add database" className="grid gap-3" onSubmit={review}>
            <label className="grid gap-1 text-sm">Name
              <Input value={name} onChange={(e) => edit(setName)(e.target.value)} placeholder="prod-db" required />
            </label>
            <label className="grid gap-1 text-sm">Connection string (DSN)
              <Input type={showDsn ? "text" : "password"} autoComplete="off" value={dsn} onChange={(e) => edit(setDsn)(e.target.value)}
                placeholder="postgres://readonly_user:password@localhost:5432/mydb" required />
              <span className="text-xs text-muted-foreground">postgres, mysql, mariadb, sqlserver or sqlite. Stored in a private file on this computer, never shown again.</span>
            </label>
            <label className="flex items-center gap-2 text-sm">
              <input type="checkbox" checked={showDsn} onChange={(e) => setShowDsn(e.target.checked)} />
              Show connection string
            </label>
            <fieldset className="grid gap-1 text-sm">
              <legend className="mb-1">Accounts</legend>
              {targets.map(({ target, label: text }) => (
                <label key={loginKey(target)} className="flex items-center gap-2">
                  <input type="checkbox" checked={picked.includes(loginKey(target))}
                    onChange={(e) => edit(setPicked)(e.target.checked ? [...picked, loginKey(target)] : picked.filter((k) => k !== loginKey(target)))} />
                  {text}
                </label>
              ))}
            </fieldset>
            <div><Button type="submit" variant="outline" disabled={!name.trim() || !dsn || chosen.length === 0}>Review</Button></div>
          </form>
          {preview && (
            <section aria-label="Review database" className="mt-3 grid gap-2 border p-3 text-sm">
              <p>Orkivo will save the connection as read-only and run, for each account:</p>
              <pre className="overflow-x-auto bg-muted p-2 text-xs">{preview.join("\n")}</pre>
              <p className="text-xs text-muted-foreground">Agents in these accounts can then start DBHub, which downloads and runs <code>@bytebase/dbhub</code> from npm.</p>
              <div className="flex gap-2">
                <Button onClick={() => void add()} disabled={busy}>Add database</Button>
                <Button variant="ghost" onClick={() => setPreview(null)} disabled={busy}>Cancel</Button>
              </div>
            </section>
          )}
          {error && <p role="alert" className="mt-2 text-sm text-destructive">{error}</p>}
          {notice && <p role="status" className="mt-2 text-sm text-muted-foreground">{notice}</p>}
          {outcomes && (
            <ul aria-label="Results" className="mt-2 grid gap-1 text-sm">
              {outcomes.map((o) => (
                <li key={loginKey(o.target)} className={o.ok ? "text-success" : "text-destructive"}>
                  {label(o.target)}: {o.ok ? "done" : o.message}
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
      <Card>
        <CardHeader className="flex flex-row items-center justify-between gap-2">
          <CardTitle>Connections</CardTitle>
          <div className="flex gap-2">
            <Button variant="outline" size="sm" onClick={() => void openImport()}><Upload aria-hidden /> Import…</Button>
            <Button variant="outline" size="sm" disabled={!connections?.length} onClick={() => void exportAll()}><Download aria-hidden /> Export…</Button>
          </div>
        </CardHeader>
        <CardContent>
          {imported && (
            <section aria-label="Imported connections" className="mb-3 grid gap-2 border p-3 text-sm">
              <p>Choose a connection to fill the form, replace <code>PASSWORD</code> with the real one, pick accounts and review.</p>
              {imported.length === 0 ? <p className="text-muted-foreground">The file has no connections.</p> : (
                <ul className="grid gap-1">
                  {imported.map((c) => (
                    <li key={c.name} className="flex items-center gap-2">
                      <span className="font-medium">{c.name}</span>
                      <code className="min-w-0 flex-1 truncate text-xs text-muted-foreground">{c.dsn}</code>
                      <Button variant="outline" size="sm" aria-label={`Use ${c.name}`} onClick={() => use(c)}>Use</Button>
                    </li>
                  ))}
                </ul>
              )}
              <div><Button variant="ghost" size="sm" onClick={() => setImported(null)}>Close</Button></div>
            </section>
          )}
          {connections === null ? <p className="text-sm text-muted-foreground">Loading…</p>
            : connections.length === 0 ? <p className="text-sm text-muted-foreground">No databases yet.</p>
            : (
              <ul aria-label="Database connections" className="divide-y">
                {connections.map((c) => (
                  <li key={c.name} className="py-2 text-sm">
                    <div className="flex items-center gap-2">
                      <span className="font-medium">{c.name}</span>
                      <Badge variant="outline">{c.engine}</Badge>
                      <Badge variant="outline">read-only</Badge>
                      <span className="min-w-0 flex-1 truncate text-xs text-muted-foreground">{c.targets.map(label).join(", ")}</span>
                      <Button variant="ghost" size="icon" aria-label={`Edit accounts of ${c.name}`} title="Edit accounts" disabled={busy}
                        onClick={() => setEditing(editing?.name === c.name ? null : { name: c.name, keys: c.targets.map(loginKey), before: c.targets.map(loginKey) })}><Pencil aria-hidden /></Button>
                      <Button variant="ghost" size="icon" aria-label={`Remove ${c.name}`} title="Remove" disabled={busy} onClick={() => askRemove(c)}><Trash2 aria-hidden /></Button>
                    </div>
                    {editing?.name === c.name && (
                      <fieldset aria-label={`Accounts of ${c.name}`} className="mt-2 grid gap-1 border p-3">
                        <legend className="px-1 text-xs text-muted-foreground">Accounts that can use {c.name}</legend>
                        {targets.map(({ target, label: text }) => (
                          <label key={loginKey(target)} className="flex items-center gap-2">
                            <input type="checkbox" checked={editing.keys.includes(loginKey(target))}
                              onChange={(e) => setEditing({ ...editing, preview: undefined, keys: e.target.checked ? [...editing.keys, loginKey(target)] : editing.keys.filter((k) => k !== loginKey(target)) })} />
                            {text}
                          </label>
                        ))}
                        {editing.preview && (
                          <section aria-label={`Review accounts of ${c.name}`} className="mt-1 grid gap-1">
                            <p className="text-xs">Orkivo will run:</p>
                            <pre className="overflow-x-auto bg-muted p-2 text-xs">{editing.preview.join("\n") || "Nothing changes."}</pre>
                          </section>
                        )}
                        <div className="mt-1 flex gap-2">
                          {editing.preview
                            ? <Button size="sm" disabled={busy || editing.preview.length === 0} onClick={() => void saveTargets()}>Save</Button>
                            : <Button size="sm" variant="outline" disabled={editing.keys.length === 0} onClick={() => void reviewTargets()}>Review</Button>}
                          <Button size="sm" variant="ghost" disabled={busy} onClick={() => setEditing(null)}>Cancel</Button>
                        </div>
                      </fieldset>
                    )}
                  </li>
                ))}
              </ul>
            )}
        </CardContent>
      </Card>
      <ConfirmDialog request={confirm} onCancel={() => setConfirm(null)} />
    </div>
  );
}
