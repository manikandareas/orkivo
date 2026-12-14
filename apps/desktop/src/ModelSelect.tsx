import { useEffect, useState } from "react";
import { Menu } from "@base-ui/react/menu";
import { Check, ChevronDown, Loader2, RotateCw } from "lucide-react";
import { api, errorMessage, needsReconfirm, PROVIDERS, type ModelInfo, type ProviderKind } from "@/ipc";
import { cn } from "cn";
import { ProviderIcon } from "@/ProviderIcon";

// One request per provider login per page load; the list rarely changes while the app is open.
const cache = new Map<string, Promise<ModelInfo[]>>();
function loadModels(provider: ProviderKind, accountId: string | null) {
  // Each login reports its own list (its plan may offer different models).
  const key = `${provider}:${accountId ?? ""}`;
  let request = cache.get(key);
  if (!request) {
    request = api.listModels(provider, accountId);
    cache.set(key, request);
    request.catch(() => cache.delete(key));
  }
  return request;
}

type State = { key: string; models?: ModelInfo[]; error?: string; reconfirm?: boolean };

/** The login's model list; `refresh` asks the provider again, e.g. after a CLI update. */
function useModels(provider: ProviderKind, accountId: string | null) {
  const key = `${provider}:${accountId ?? ""}`;
  const [state, setState] = useState<State>({ key });
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let active = true;
    loadModels(provider, accountId).then(
      (models) => { if (active) setState({ key, models }); },
      (error) => { if (active) setState({ key, error: `Model list unavailable: ${errorMessage(error)}`, reconfirm: needsReconfirm(error) }); },
    );
    return () => { active = false; };
  }, [provider, accountId, key, attempt]);
  const current = state.key === key ? state : { key };
  return { ...current, refresh: () => { cache.delete(key); setState({ key }); setAttempt((n) => n + 1); } };
}

/** Confirms the CLI found on PATH again, e.g. after an update replaced the confirmed one. */
export function ConfirmAgain({ provider, onDone }: { provider: ProviderKind; onDone: () => void }) {
  const [failed, setFailed] = useState("");
  const name = PROVIDERS.find((p) => p.kind === provider)?.label ?? provider;
  return (
    <span className="inline-flex flex-wrap items-center gap-2">
      <button type="button" className="rounded-md border px-2 py-0.5 text-xs text-foreground hover:bg-accent"
        onClick={() => void api.confirmExecutable(provider).then(() => { setFailed(""); onDone(); }, (e) => setFailed(errorMessage(e)))}>
        Confirm {name} again
      </button>
      {failed && <span role="alert" className="text-xs text-destructive">{failed}</span>}
    </span>
  );
}

/** Model picker filled from the provider. Falls back to free text when the list is unavailable. */
export function ModelSelect({ provider, accountId, value, onChange, defaultLabel, className, ariaLabel }: {
  provider: ProviderKind;
  accountId: string | null;
  value: string;
  onChange: (model: string) => void;
  defaultLabel: string;
  className: string;
  ariaLabel?: string;
}) {
  const current = useModels(provider, accountId);

  if (current.error) {
    return (
      <span className="flex min-w-0 flex-col gap-0.5">
        <CustomModel ariaLabel={ariaLabel} className={className} value={value} placeholder={defaultLabel} title={current.error} onChange={onChange} />
        <span className="text-xs font-normal text-muted-foreground">{current.error}</span>
        {current.reconfirm && <ConfirmAgain provider={provider} onDone={current.refresh} />}
      </span>
    );
  }
  const models = current.models ?? [];
  return (
    <select aria-label={ariaLabel} className={className} value={value} disabled={!current.models}
      onChange={(e) => onChange(e.target.value)}>
      <option value="">{current.models ? defaultLabel : "Loading models…"}</option>
      {value && !models.some((model) => model.id === value) && <option value={value}>{value}</option>}
      {models.map((model) => (
        <option key={model.id} value={model.id} title={model.description ?? model.id}>
          {model.displayName}{model.isDefault ? " · default" : ""}
        </option>
      ))}
    </select>
  );
}

/** Commits on blur/Enter so an account default is not saved on every keystroke. */
function CustomModel({ value, onChange, className, ariaLabel, placeholder, title }: {
  value: string;
  onChange: (model: string) => void;
  className: string;
  ariaLabel?: string;
  placeholder: string;
  title?: string;
}) {
  return (
    <input key={value} aria-label={ariaLabel} className={className} defaultValue={value} maxLength={64}
      placeholder={placeholder} title={title}
      onBlur={(e) => { if (e.target.value.trim() !== value) onChange(e.target.value.trim()); }}
      // Keys stay in the field: the menu around it would otherwise jump to matching rows.
      onKeyDown={(e) => { e.stopPropagation(); if (e.key === "Enter") e.currentTarget.blur(); }} />
  );
}

export type ModelTarget = { provider: ProviderKind; accountId: string | null };
const keyOf = (t: ModelTarget) => `${t.provider}/${t.accountId ?? ""}`;

const groupLabel = "px-2 pb-0.5 pt-1.5 text-xs text-muted-foreground";
const row = (state: { highlighted: boolean; disabled: boolean }) => cn(
  "flex min-h-7 shrink-0 cursor-default select-none items-center gap-2 rounded-md px-2 py-1 text-[13px] outline-none",
  state.highlighted && "bg-accent text-accent-foreground",
  state.disabled && "pointer-events-none opacity-50",
);

function Row({ value, label, description, hint, icon, disabled, closeOnClick }: { value: string; label: string; description?: string | null; hint?: string; icon?: ProviderKind; disabled?: boolean; closeOnClick?: boolean }) {
  return (
    <Menu.RadioItem value={value} label={label} disabled={disabled} closeOnClick={closeOnClick} className={row}>
      {icon && <ProviderIcon provider={icon} className="size-3.5 shrink-0" />}
      <span className="grid min-w-0 flex-1" title={description ?? label}>
        <span className="truncate">{label}</span>
        {description && <span className="truncate text-xs text-muted-foreground">{description}</span>}
      </span>
      {hint && <span className="shrink-0 text-xs text-muted-foreground">{hint}</span>}
      <Menu.RadioItemIndicator keepMounted className="flex size-4 shrink-0 items-center justify-center data-[unchecked]:invisible">
        <Check aria-hidden className="size-3.5" />
      </Menu.RadioItemIndicator>
    </Menu.RadioItem>
  );
}

/**
 * The composer's one chip for who answers and with which model: accounts on top,
 * that account's models under them, and the list's status pinned at the bottom.
 */
export function ModelPicker({ targets, target, model, onTarget, onModel, effort = "", onEffort, accountsDisabled, switchNote, className }: {
  targets: { target: ModelTarget; label: string }[];
  target: ModelTarget;
  model: string;
  onTarget: (target: ModelTarget) => void;
  onModel: (model: string) => void;
  /** Reasoning effort ("" = the model's default); the Effort group shows only with `onEffort`. */
  effort?: string;
  onEffort?: (effort: string) => void;
  /** E.g. while a reply is running. */
  accountsDisabled?: boolean;
  /** Shown under the accounts: what switching does here. */
  switchNote?: string;
  className?: string;
}) {
  const list = useModels(target.provider, target.accountId);
  const models = list.models ?? [];
  const accountLabel = targets.find((t) => keyOf(t.target) === keyOf(target))?.label ?? keyOf(target);
  const modelLabel = models.find((m) => m.id === model)?.displayName ?? (model || "Default model");
  const known = !model || models.some((m) => m.id === model);
  const current = model ? models.find((m) => m.id === model) : models.find((m) => m.isDefault);
  const efforts = onEffort ? current?.efforts ?? [] : [];

  return (
    <Menu.Root>
      <Menu.Trigger aria-label={`Model and account: ${accountLabel}, ${modelLabel}${effort ? `, ${effort} effort` : ""}`}
        className={cn("flex h-8 min-w-0 max-w-72 items-center gap-1.5 rounded-full border bg-background px-3 text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring data-[popup-open]:text-foreground", className)}>
        <ProviderIcon provider={target.provider} className="size-3.5 shrink-0" />
        <span className="min-w-0 truncate">{accountLabel}</span>
        <span aria-hidden className="opacity-50">·</span>
        <span className="min-w-0 truncate text-foreground">{modelLabel}</span>
        {effort && <span className="shrink-0">{effort}</span>}
        <ChevronDown aria-hidden className="size-3.5 shrink-0 opacity-60" />
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Positioner side="top" align="start" sideOffset={8} collisionPadding={12} className="z-50">
          <Menu.Popup className="flex max-h-[min(var(--available-height),20rem)] w-72 flex-col overflow-hidden rounded-xl border bg-popover text-popover-foreground shadow-lg outline-none transition-[opacity,transform] duration-150 data-[ending-style]:scale-95 data-[ending-style]:opacity-0 data-[starting-style]:scale-95 data-[starting-style]:opacity-0">
            <div className="min-h-0 flex-1 overflow-y-auto p-1">
              <Menu.Group>
                <Menu.GroupLabel className={groupLabel}>Account</Menu.GroupLabel>
                <Menu.RadioGroup value={keyOf(target)} disabled={accountsDisabled} onValueChange={(key: string) => {
                  const next = targets.find((t) => keyOf(t.target) === key)?.target;
                  if (next && key !== keyOf(target)) onTarget(next);
                }}>
                  {/* Stays open after a switch, so the new account's models can be picked next. */}
                  {targets.map((t) => <Row key={keyOf(t.target)} value={keyOf(t.target)} label={t.label} icon={t.target.provider} />)}
                </Menu.RadioGroup>
                {switchNote && <p className="px-2 pb-1 text-xs text-muted-foreground">{switchNote}</p>}
              </Menu.Group>
              <Menu.Separator className="mx-1 my-1 h-px bg-border" />
              <Menu.Group>
                <Menu.GroupLabel className={groupLabel}>Model</Menu.GroupLabel>
                <Menu.RadioGroup value={model} onValueChange={(next: string) => { if (next !== model) onModel(next); }}>
                  <Row value="" label="Default model" closeOnClick />
                  {!known && <Row value={model} label={model} closeOnClick />}
                  {models.map((m) => <Row key={m.id} value={m.id} label={m.displayName} description={m.description} hint={m.isDefault ? "default" : undefined} closeOnClick />)}
                </Menu.RadioGroup>
                {/* Asks the CLI again, so a new model shows without restarting Orkivo. */}
                <Menu.Item closeOnClick={false} disabled={!list.models && !list.error} onClick={list.refresh} className={row}>
                  <RotateCw aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
                  <span className="text-muted-foreground">Refresh model list</span>
                </Menu.Item>
              </Menu.Group>
              {efforts.length > 0 && <>
                <Menu.Separator className="mx-1 my-1 h-px bg-border" />
                <Menu.Group>
                  <Menu.GroupLabel className={groupLabel}>Effort</Menu.GroupLabel>
                  <Menu.RadioGroup value={effort} onValueChange={(next: string) => { if (next !== effort) onEffort?.(next); }}>
                    <Row value="" label="Default effort" hint={current?.defaultEffort ?? undefined} closeOnClick />
                    {efforts.map((e) => <Row key={e.id} value={e.id} label={e.id} description={e.description} closeOnClick />)}
                  </Menu.RadioGroup>
                </Menu.Group>
              </>}
            </div>
            {(list.error || !list.models) && (
              <div className="grid gap-2 border-t p-2 text-xs text-muted-foreground">
                {list.error ? (
                  <>
                    <span role="alert">{list.error}</span>
                    {list.reconfirm && <ConfirmAgain provider={target.provider} onDone={list.refresh} />}
                    <CustomModel ariaLabel="Custom model ID" placeholder="Custom model ID…" value={known ? "" : model} onChange={onModel}
                      className="h-7 w-full rounded-md border bg-background px-2 text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring" />
                  </>
                ) : (
                  <span className="flex items-center gap-1.5"><Loader2 aria-hidden className="size-3 animate-spin" /> Loading models…</span>
                )}
              </div>
            )}
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  );
}
