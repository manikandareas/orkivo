import { useEffect, useState, type KeyboardEvent, type ReactNode } from "react";
import { Popover } from "@base-ui/react/popover";
import { Check, ChevronDown, Loader2, RotateCw, Search } from "lucide-react";
import { api, errorMessage, INSTALL_COMMAND, type Login, loginKey, needsReconfirm, PROVIDERS, type ModelInfo, type ProviderKind } from "@/ipc";
import { ConfirmDialog, type ConfirmRequest } from "@/components/ui/dialog";
import { cn } from "cn";
import { ProviderIcon } from "@/ProviderIcon";

// One request per provider login per page load; the list rarely changes while the app is open.
const cache = new Map<string, Promise<ModelInfo[]>>();
// Lists already answered, read synchronously so switching back to a login shows its models at once.
const loaded = new Map<string, ModelInfo[]>();
function loadModels(provider: ProviderKind, accountId: string | null) {
  // Each login reports its own list (its plan may offer different models).
  const key = `${provider}:${accountId ?? ""}`;
  let request = cache.get(key);
  if (!request) {
    request = api.listModels(provider, accountId).then((models) => { loaded.set(key, models); return models; });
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
  const current = state.key === key ? state : { key, models: loaded.get(key) };
  return { ...current, refresh: () => { cache.delete(key); loaded.delete(key); setState({ key }); setAttempt((n) => n + 1); } };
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

/** For a CLI older than Orkivo supports: runs its official installer (which installs the
 * latest) once the user saw the command, then confirms the new executable. */
export function UpdateCli({ provider, onDone }: { provider: ProviderKind; onDone: () => void }) {
  const [confirm, setConfirm] = useState<ConfirmRequest | null>(null);
  const [line, setLine] = useState("");
  const [running, setRunning] = useState(false);
  const [failed, setFailed] = useState("");
  const name = PROVIDERS.find((p) => p.kind === provider)?.label ?? provider;
  const update = () => {
    setRunning(true);
    setFailed("");
    void api.installProvider(provider, setLine)
      // The update replaced the executable Orkivo confirmed.
      .then(() => api.confirmExecutable(provider))
      .then(() => { setLine(""); onDone(); }, (e) => setFailed(errorMessage(e)))
      .finally(() => setRunning(false));
  };
  return (
    <span className="inline-flex flex-wrap items-center gap-2">
      <button type="button" disabled={running} className="rounded-md border px-2 py-0.5 text-xs text-foreground hover:bg-accent disabled:opacity-50"
        onClick={() => setConfirm({
          title: `Update ${name}?`,
          description: <>Orkivo runs its official installer, which installs the latest version:<code className="mt-1 block break-all">{INSTALL_COMMAND[provider]}</code></>,
          action: "Update",
          run: update,
        })}>
        {running ? `Updating ${name}…` : `Update ${name}`}
      </button>
      {running && line && <span className="max-w-64 truncate text-xs text-muted-foreground">{line}</span>}
      {failed && <span role="alert" className="text-xs text-destructive">{failed}</span>}
      <ConfirmDialog request={confirm} onCancel={() => setConfirm(null)} />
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
      // Typing stays in the field; Escape still closes the menu or dialog around it.
      onKeyDown={(e) => { if (e.key !== "Escape") e.stopPropagation(); if (e.key === "Enter") e.currentTarget.blur(); }} />
  );
}


/** "Claude - Manik" → "Manik": the rail already shows the provider's icon. */
const shortName = (label: string) => label.split(" - ").slice(1).join(" - ") || label;

const EFFORT_NAMES: Record<string, string> = { xhigh: "Extra high", minimal: "Minimal", low: "Low", medium: "Medium", high: "High", max: "Max" };
export const effortName = (id: string) => EFFORT_NAMES[id] ?? id.charAt(0).toUpperCase() + id.slice(1);

/** One choice in a picker column: a radio, so a screen reader hears which one is on. */
function Option({ label, description, hint, icon, checked, disabled, onPick }: {
  label: string; description?: string | null; hint?: string; icon?: ProviderKind; checked: boolean; disabled?: boolean; onPick: () => void;
}) {
  return (
    <button type="button" role="radio" aria-checked={checked} tabIndex={checked ? 0 : -1} title={description ?? label} onClick={onPick} disabled={disabled && !checked}
      className={cn("flex w-full items-center gap-2.5 rounded-md px-2 py-1.5 text-left text-sm text-muted-foreground outline-none hover:bg-accent hover:text-accent-foreground focus-visible:bg-accent focus-visible:text-accent-foreground disabled:opacity-40 disabled:hover:bg-transparent",
        checked && "text-foreground")}>
      {icon && <ProviderIcon provider={icon} className="size-4 shrink-0" />}
      <span className="grid min-w-0 flex-1">
        <span className="truncate">{label}</span>
        {description && <span className="truncate text-xs text-muted-foreground">{description}</span>}
      </span>
      {hint && <span className="shrink-0 text-xs text-muted-foreground">{hint}</span>}
      <Check aria-hidden className={cn("size-4 shrink-0", !checked && "invisible")} />
    </button>
  );
}

/** Arrow keys, Home and End move the focus through a radio group; Tab leaves it (one stop each). */
function moveFocus(e: KeyboardEvent<HTMLElement>) {
  const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[e.key];
  if (step === undefined && e.key !== "Home" && e.key !== "End") return;
  const radios = [...e.currentTarget.querySelectorAll<HTMLButtonElement>('[role="radio"]:not(:disabled)')];
  if (radios.length === 0) return;
  e.preventDefault();
  const at = radios.indexOf(document.activeElement as HTMLButtonElement);
  const next = e.key === "Home" ? 0 : e.key === "End" ? radios.length - 1 : (Math.max(at, 0) + step! + radios.length) % radios.length;
  radios[next].focus();
}

const chip = "flex h-8 min-w-0 items-center gap-1.5 rounded-full px-2.5 text-sm outline-none hover:bg-accent hover:text-accent-foreground focus-visible:ring-2 focus-visible:ring-ring data-[popup-open]:bg-accent";

/**
 * Who answers, with which model and how much reasoning: one composer chip that opens the picker
 * (accounts in a rail, the account's models with a search, the model's reasoning levels beside).
 */
export function ModelPicker({ targets, target, model, onTarget, onModel, effort = "", onEffort, locked, switchNote, side = "bottom", children }: {
  targets: { target: Login; label: string }[];
  target: Login;
  model: string;
  onTarget: (target: Login) => void;
  onModel: (model: string) => void;
  /** Reasoning effort ("" = the model's default); the Reasoning column shows only with `onEffort`. */
  effort?: string;
  onEffort?: (effort: string) => void;
  /** Nothing can be picked, e.g. while a reply runs (the app refuses every change then). */
  locked?: boolean;
  /** Shown in the picker's footer: what switching accounts does here. */
  switchNote?: string;
  /** Where the picker opens; "top" when the composer sits at the bottom of the window. */
  side?: "top" | "bottom";
  /** Places the chip. */
  children: (chip: ReactNode) => ReactNode;
}) {
  const [handle] = useState(() => Popover.createHandle());
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const list = useModels(target.provider, target.accountId);
  const models = list.models ?? [];
  const accountLabel = targets.find((t) => loginKey(t.target) === loginKey(target))?.label ?? loginKey(target);
  const modelLabel = models.find((m) => m.id === model)?.displayName ?? (model || "Default model");
  const known = !model || models.some((m) => m.id === model);
  const current = model ? models.find((m) => m.id === model) : models.find((m) => m.isDefault);
  const efforts = onEffort ? current?.efforts ?? [] : [];
  const q = query.trim().toLowerCase();
  const shown = models.filter((m) => !q || m.displayName.toLowerCase().includes(q) || m.id.toLowerCase().includes(q));
  const pickModel = (next: string) => {
    if (next !== model) onModel(next);
    // Stays open while the model offers reasoning levels to pick next.
    const picked = next ? models.find((m) => m.id === next) : models.find((m) => m.isDefault);
    if (!onEffort || !picked?.efforts?.length) setOpen(false);
  };
  const pickEffort = (next: string) => {
    if (next !== effort) onEffort?.(next);
    setOpen(false);
  };

  const trigger = (
    <Popover.Trigger handle={handle} aria-label={`Model: ${modelLabel}${effort ? `, ${effortName(effort)} reasoning` : ""}, ${accountLabel}`}
      title={accountLabel} className={cn(chip, "max-w-80")}>
      <ProviderIcon provider={target.provider} className="size-4 shrink-0" />
      <span className="min-w-0 max-w-28 truncate text-muted-foreground">{shortName(accountLabel)}</span>
      <span aria-hidden className="text-muted-foreground/60">·</span>
      <span className="min-w-0 truncate text-foreground">{modelLabel}</span>
      {effort && <span className="shrink-0 text-muted-foreground">{effortName(effort)}</span>}
      <ChevronDown aria-hidden className="size-3.5 shrink-0 opacity-60" />
    </Popover.Trigger>
  );

  return <>
    {children(trigger)}
    <Popover.Root handle={handle} open={open} onOpenChange={(next) => { setOpen(next); if (!next) setQuery(""); }}>
      <Popover.Portal>
        {/* Always on `side`: flipping with the space left made it jump between sides. */}
        <Popover.Positioner side={side} align="end" sideOffset={8} collisionPadding={12}
          collisionAvoidance={{ side: "none", align: "shift", fallbackAxisSide: "none" }} className="z-50">
          <Popover.Popup aria-label="Account and model"
            className="flex max-h-[min(var(--available-height),26rem)] w-[min(var(--available-width),34rem)] flex-col overflow-hidden rounded-xl border bg-popover text-popover-foreground shadow-lg outline-none transition-[opacity,transform] duration-150 data-[ending-style]:scale-95 data-[ending-style]:opacity-0 data-[starting-style]:scale-95 data-[starting-style]:opacity-0">
            <div className="flex min-h-0 flex-1">
              <div role="radiogroup" aria-label="Account" onKeyDown={moveFocus} className="flex w-16 shrink-0 flex-col gap-1 overflow-y-auto border-r p-1">
                {targets.map((t) => {
                  const on = loginKey(t.target) === loginKey(target);
                  return (
                    <button key={loginKey(t.target)} type="button" role="radio" aria-checked={on} tabIndex={on ? 0 : -1} aria-label={t.label} title={t.label}
                      disabled={locked && !on} onClick={() => { if (!on) { onTarget(t.target); setQuery(""); } }}
                      className={cn("relative flex flex-col items-center gap-1 rounded-md px-1 py-2 text-[11px] text-muted-foreground outline-none hover:bg-accent hover:text-accent-foreground focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-40",
                        on && "bg-accent text-accent-foreground")}>
                      {on && <span aria-hidden className="absolute inset-y-2 right-0 w-0.5 bg-primary" />}
                      <ProviderIcon provider={t.target.provider} className="size-5" />
                      <span className="w-full truncate text-center">{shortName(t.label)}</span>
                    </button>
                  );
                })}
              </div>
              <div className="flex min-w-0 flex-1 flex-col">
                <label className="flex shrink-0 items-center gap-2 border-b px-3 focus-within:border-primary">
                  <Search aria-hidden className="size-4 shrink-0 text-muted-foreground" />
                  <input aria-label="Search models" placeholder="Search models…" value={query} onChange={(e) => setQuery(e.target.value)}
                    className="h-10 w-full min-w-0 bg-transparent text-sm outline-none placeholder:text-muted-foreground" />
                </label>
                <div role="radiogroup" aria-label="Model" onKeyDown={moveFocus} className="min-h-0 flex-1 overflow-y-auto p-1.5">
                  {!q && <Option label="Default model" checked={!model} disabled={locked} onPick={() => pickModel("")} />}
                  {!known && <Option label={model} checked onPick={() => pickModel(model)} />}
                  {shown.map((m) => <Option key={m.id} icon={target.provider} label={m.displayName} description={m.description}
                    hint={m.isDefault ? "default" : undefined} checked={m.id === model} disabled={locked} onPick={() => pickModel(m.id)} />)}
                  {q && list.models && shown.length === 0 && <p className="px-2 py-3 text-sm text-muted-foreground">No model matches “{query.trim()}”.</p>}
                </div>
              </div>
              {efforts.length > 0 && (
                <div className="flex w-40 shrink-0 flex-col border-l">
                  <div className="flex h-10 shrink-0 items-center justify-between gap-2 border-b px-3 text-sm text-muted-foreground">
                    <span>Reasoning</span><span className="min-w-0 truncate text-xs">{current?.displayName}</span>
                  </div>
                  <div role="radiogroup" aria-label="Reasoning" onKeyDown={moveFocus} className="min-h-0 flex-1 overflow-y-auto p-1.5">
                    <Option label="Default" hint={current?.defaultEffort ? effortName(current.defaultEffort) : undefined} checked={!effort} disabled={locked} onPick={() => pickEffort("")} />
                    {efforts.map((e) => <Option key={e.id} label={effortName(e.id)} description={e.description} checked={e.id === effort} disabled={locked} onPick={() => pickEffort(e.id)} />)}
                  </div>
                </div>
              )}
            </div>
            <div className="grid shrink-0 gap-2 border-t px-2 py-1.5 text-xs text-muted-foreground">
              <div className="flex flex-wrap items-center gap-2">
                {/* Asks the CLI again, so a new model shows without restarting Orkivo. */}
                <button type="button" disabled={!list.models && !list.error} onClick={list.refresh}
                  className="flex h-7 items-center gap-1.5 rounded-md px-2 outline-none hover:bg-accent hover:text-accent-foreground focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50">
                  <RotateCw aria-hidden className="size-3.5" /> Refresh model list
                </button>
                {!list.models && !list.error && <span className="flex items-center gap-1.5"><Loader2 aria-hidden className="size-3 animate-spin" /> Loading models…</span>}
                {switchNote && <span className="ml-auto min-w-0">{switchNote}</span>}
              </div>
              {list.error && <>
                <span role="alert">{list.error}</span>
                {list.reconfirm && <ConfirmAgain provider={target.provider} onDone={list.refresh} />}
                <CustomModel ariaLabel="Custom model ID" placeholder="Custom model ID…" value={known ? "" : model} onChange={onModel}
                  className="h-7 w-full rounded-md border bg-background px-2 text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring" />
              </>}
            </div>
          </Popover.Popup>
        </Popover.Positioner>
      </Popover.Portal>
    </Popover.Root>
  </>;
}
