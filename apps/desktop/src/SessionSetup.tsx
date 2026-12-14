import { useEffect, useState, type FormEvent } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent } from "@/components/ui/dialog";
import { ModelSelect } from "@/ModelSelect";
import {
  api,
  errorMessage,
  PROVIDERS,
  type Account,
  type ConnectionProfile,
  type LaunchOptions,
  type ProviderKind,
  type Workspace,
} from "@/ipc";

const sessionSelectClass =
  "h-8 min-w-48 rounded-lg border border-input bg-background px-2 text-sm font-normal text-foreground outline-none focus-visible:border-ring focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50";

export type SessionChoices = { profileId: string; accountId: string | null; model: string };

export type SessionLaunch = {
  choices: SessionChoices;
  providerKind: ProviderKind;
  launch: LaunchOptions;
};

export function resolveSessionLaunch(
  profiles: ConnectionProfile[],
  accounts: Account[],
  choices: SessionChoices,
): SessionLaunch | undefined {
  const profile = profiles.find(({ id }) => id === choices.profileId);
  if (!profile) return;
  const candidates = accounts.filter(({ providerKind }) => providerKind === profile.providerKind);
  const account = choices.accountId === null
    ? candidates.find(({ isDefault }) => isDefault)
    : candidates.find(({ id }) => id === choices.accountId);
  return {
    choices: { ...choices, accountId: account?.id ?? "" },
    providerKind: profile.providerKind,
    launch: {
      accountId: account?.id,
      configDir: account?.configDir ?? "",
      model: choices.model.trim() || account?.model || "",
      ...(profile.providerKind === "claudeCode" && account && !/Windows/i.test(navigator.userAgent)
        ? { collectClaudeUsage: true }
        : {}),
    },
  };
}

function SessionProfileFields({ profiles, accounts, choices, onChange }: {
  profiles: ConnectionProfile[];
  accounts: Account[];
  choices: SessionChoices;
  onChange: (choices: SessionChoices) => void;
}) {
  const selected = resolveSessionLaunch(profiles, accounts, choices);
  const provider = PROVIDERS.find(({ kind }) => kind === selected?.providerKind);
  const providerAccounts = accounts.filter(({ providerKind }) => providerKind === provider?.kind);
  const account = providerAccounts.find(({ id }) => id === selected?.choices.accountId);
  return (
    <>
      <label className="flex min-w-0 flex-col gap-1 text-sm font-medium">
        Connection profile
        <select aria-label="Provider" className={sessionSelectClass} value={choices.profileId}
          onChange={(e) => onChange({ profileId: e.target.value, accountId: null, model: "" })}>
          {profiles.length === 0 && <option value="">No confirmed provider</option>}
          {profiles.map((profile) => <option key={profile.id} value={profile.id}>{profile.label}</option>)}
        </select>
      </label>
      {provider && <>
        <label className="flex min-w-0 flex-col gap-1 text-sm font-medium">
          Account
          <select className={sessionSelectClass} value={account?.id ?? ""}
            onChange={(e) => onChange({ ...choices, accountId: e.target.value, model: "" })}>
            <option value="">{provider.label} login ({provider.home})</option>
            {providerAccounts.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
          </select>
        </label>
        <label className="flex min-w-0 flex-col gap-1 text-sm font-medium">
          Model
          <ModelSelect provider={provider.kind} accountId={account?.id ?? null} className={sessionSelectClass}
            value={choices.model} onChange={(model) => onChange({ ...choices, model })}
            defaultLabel={account?.model ? `Account default (${account.model})` : `${provider.label} default`} />
        </label>
      </>}
    </>
  );
}

export function StartWorkspaceSession({ workspace, workspaceOptions, initialChoices, currentDir, onStart, onClose, onConfirmProvider }: {
  workspace?: Workspace;
  /** The active terminal's folder; when given it is the default place to start. */
  currentDir?: string | null;
  workspaceOptions?: Workspace[];
  initialChoices?: SessionChoices;
  onStart: (launch: SessionLaunch, workspaceId: string) => void;
  onClose: () => void;
  onConfirmProvider: () => void;
}) {
  const [options, setOptions] = useState<{ profiles: ConnectionProfile[]; accounts: Account[] }>();
  const [workspaceId, setWorkspaceId] = useState(workspace?.id ?? workspaceOptions?.[0]?.id ?? "");
  const [choices, setChoices] = useState<SessionChoices>(() =>
    initialChoices ?? { profileId: "", accountId: null, model: "" },
  );
  const [error, setError] = useState("");
  const [inCurrent, setInCurrent] = useState(!!currentDir);
  useEffect(() => {
    let current = true;
    void Promise.all([api.listConnectionProfiles(), api.listAccounts()]).then(([profiles, accounts]) => {
      if (!current) return;
      setOptions({ profiles, accounts });
      const profile = profiles.find(({ providerKind }) =>
        accounts.some((account) => account.providerKind === providerKind && account.isDefault),
      ) ?? profiles[0];
      setChoices((previous) => profiles.some(({ id }) => id === previous.profileId)
        ? previous
        : { profileId: profile?.id ?? "", accountId: null, model: "" });
    }, (failure) => { if (current) setError(errorMessage(failure)); });
    return () => { current = false; };
  }, []);

  const selected = options && resolveSessionLaunch(options.profiles, options.accounts, choices);

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!selected || !workspaceId) return;
    onStart(inCurrent && currentDir ? { ...selected, launch: { ...selected.launch, cwd: currentDir } } : selected, workspaceId);
  }

  return (
    <Dialog.Root open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent title="Start session" description={workspaceOptions ? undefined : workspace?.name}>
        <form className="flex flex-col gap-3" onSubmit={submit}>
          {currentDir && (
            <fieldset className="flex min-w-0 flex-col gap-1 text-sm">
              <legend className="mb-1 font-medium">Start in</legend>
              <label className="flex min-w-0 items-center gap-2">
                <input type="radio" name="start-in" checked={inCurrent} onChange={() => setInCurrent(true)} />
                <span className="min-w-0 truncate">Current terminal folder <code className="text-xs text-muted-foreground" title={currentDir}>{currentDir}</code></span>
              </label>
              <label className="flex items-center gap-2">
                <input type="radio" name="start-in" checked={!inCurrent} onChange={() => setInCurrent(false)} />
                Workspace folder
              </label>
            </fieldset>
          )}
          {workspaceOptions && (!currentDir || !inCurrent) && (
            <label className="flex min-w-0 flex-col gap-1 text-sm font-medium">
              Workspace
              <select className={sessionSelectClass} value={workspaceId} onChange={(e) => setWorkspaceId(e.target.value)}>
                {workspaceOptions.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
              </select>
            </label>
          )}
          {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
          {!options && !error && <p role="status" className="text-sm">Loading profiles…</p>}
          {options?.profiles.length === 0 && (
            <div className="space-y-2 text-sm">
              <p>No provider confirmed yet.</p>
              <Button type="button" variant="outline" onClick={onConfirmProvider}>Confirm executable</Button>
            </div>
          )}
          {!!options?.profiles.length &&
            <SessionProfileFields {...options} choices={choices} onChange={setChoices} />}
          <div className="flex justify-end gap-2">
            <Dialog.Close render={<Button type="button" variant="outline">Cancel</Button>} />
            <Button type="submit" disabled={!selected || !workspaceId}>Start</Button>
          </div>
        </form>
      </DialogContent>
    </Dialog.Root>
  );
}
