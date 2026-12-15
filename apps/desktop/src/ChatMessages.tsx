import { useEffect, useState, type ReactNode } from "react";
import { Check, FileText, Globe, PencilLine, Plug, Search, Shrink, SquareTerminal } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Markdown } from "@/Markdown";
import { type AgentQuestion, type ChatMsg, type ChatStep, type ChatWait } from "@/ipc";

const STEP_ICONS = { read: FileText, edit: PencilLine, search: Search, web: Globe, command: SquareTerminal, tool: Plug, compact: Shrink } as const;

export type Ask = { id: string; tool: string; step: ChatStep; detail: string; questions?: AgentQuestion[]; answer?: "allow" | "session" | "deny"; answers?: Record<string, string> };
/** Asked every time: leaving Plan, and Codex's extra permissions (one name for every grant). */
export const ASK_EVERY_TIME = new Set(["ExitPlanMode", "Permissions"]);

export function Bubble({ message, waiting, streaming = false, asks = [], onAnswer, actions }: {
  message: ChatMsg;
  /** Shown under a saved reply (fork, go back). */
  actions?: ReactNode;
  waiting?: string | null;
  streaming?: boolean;
  asks?: Ask[];
  onAnswer?: (ask: Ask, choice: NonNullable<Ask["answer"]>, answers?: Record<string, string>) => void;
}) {
  if (message.role === "user") {
    return (
      <article aria-label="You" className="flex flex-col items-end gap-1">
        {!!message.attachments?.length && (
          <ul aria-label="Attached files" className="flex flex-wrap justify-end gap-1">
            {message.attachments.map((name) => <li key={name} className="flex items-center gap-1 rounded-lg border bg-muted px-2 py-1 text-xs"><FileText aria-hidden className="size-3.5" />{name}</li>)}
          </ul>
        )}
        {message.text && <div className="max-w-[85%] whitespace-pre-wrap break-words rounded-2xl bg-muted px-4 py-2.5 text-[15px] leading-relaxed">{message.text}</div>}
      </article>
    );
  }
  return (
    <article aria-label="Assistant" className="flex flex-col gap-2 text-[15px] leading-relaxed">
      {message.steps.length > 0 && <Steps steps={message.steps} streaming={streaming} />}
      {asks.map((ask) => ask.questions ? <Questions key={ask.id} ask={ask} onAnswer={onAnswer} /> : (
        <div key={ask.id} role="alertdialog" aria-label={`Allow: ${ask.step.label}?`} className="rounded-xl border bg-card p-3 text-sm">
          <p className="font-medium">The AI wants to: {ask.step.label}</p>
          <details className="mt-1 text-xs text-muted-foreground"><summary className="cursor-pointer">Details</summary>
            <pre className="mt-1 max-h-48 overflow-auto whitespace-pre-wrap rounded bg-muted p-2">{ask.detail}</pre></details>
          {ask.answer === undefined ? (
            <div className="mt-2 flex flex-wrap gap-2">
              <Button size="sm" onClick={() => onAnswer?.(ask, "allow")}><Check aria-hidden /> Allow</Button>
              {!ASK_EVERY_TIME.has(ask.tool) && <Button size="sm" variant="outline" title={`Don't ask again for ${ask.tool} in this chat until Orkivo closes`} onClick={() => onAnswer?.(ask, "session")}>Allow in this session</Button>}
              <Button size="sm" variant="ghost" onClick={() => onAnswer?.(ask, "deny")}>Deny</Button>
            </div>
          ) : <p className="mt-1 text-xs text-muted-foreground">{{ allow: "Allowed", session: "Allowed for this session", deny: "Denied" }[ask.answer]}</p>}
        </div>
      ))}
      {message.text && <div><Markdown text={message.text} /></div>}
      {streaming && asks.every((a) => a.answer !== undefined) && <Working label={waiting} />}
      {message.wait && <SlowReply wait={message.wait} />}
      {message.usage && <p className="text-xs text-muted-foreground" title={`${message.usage.reasoning.toLocaleString()} of the output tokens were reasoning`}>
        {message.usage.input.toLocaleString()} tokens in{message.usage.cachedInput > 0 && ` (${message.usage.cachedInput.toLocaleString()} cached)`} · {message.usage.output.toLocaleString()} out
      </p>}
      {message.error && <p role="alert" className="text-sm text-destructive">{message.error}</p>}
      {message.stopped && <p className="text-sm text-muted-foreground">Stopped.</p>}
      {actions}
    </article>
  );
}

/** Claude's AskUserQuestion, like the CLI: pick options (or write your own) for each question, then Submit. */
function Questions({ ask, onAnswer }: { ask: Ask; onAnswer?: (ask: Ask, choice: "allow" | "deny", answers?: Record<string, string>) => void }) {
  const questions = (ask.questions ?? []).slice(0, 20);
  const [picked, setPicked] = useState<Record<string, string[]>>({});
  const [other, setOther] = useState<Record<string, string>>({});
  const value = (q: AgentQuestion) => [...(picked[q.question] ?? []), ...(other[q.question]?.trim() ? [other[q.question].trim()] : [])].join(", ");
  const done = ask.answer !== undefined;
  const ready = questions.every((q) => value(q));
  const toggle = (q: AgentQuestion, label: string) => {
    if (!q.multiSelect) setOther((o) => ({ ...o, [q.question]: "" }));
    setPicked((p) => {
      const now = p[q.question] ?? [];
      return { ...p, [q.question]: !q.multiSelect ? [label] : now.includes(label) ? now.filter((l) => l !== label) : [...now, label] };
    });
  };
  return (
    <form role="alertdialog" aria-label="The AI has questions" className="grid gap-4 rounded-xl border bg-card p-4 text-sm"
      onSubmit={(e) => { e.preventDefault(); if (ready && !done) onAnswer?.(ask, "allow", Object.fromEntries(questions.map((q) => [q.question, value(q)]))); }}>
      {questions.map((q, n) => (
        <fieldset key={n} disabled={done} className="grid gap-2">
          <legend className="mb-1 font-medium">
            {q.header && <span className="mr-2 rounded bg-muted px-1.5 py-0.5 text-xs text-muted-foreground">{q.header}</span>}
            {q.question}
          </legend>
          <div className="grid gap-1.5">
            {(q.options ?? []).map((o) => {
              const on = (picked[q.question] ?? []).includes(o.label);
              return (
                <button key={o.label} type="button" aria-pressed={on} onClick={() => toggle(q, o.label)}
                  className={`cursor-pointer rounded-lg border px-3 py-2 text-left hover:border-ring ${on ? "border-brand bg-brand/10" : ""}`}>
                  <span className="font-medium">{o.label}</span>
                  {o.description && <span className="block text-xs text-muted-foreground">{o.description}</span>}
                </button>
              );
            })}
            <input aria-label={`Other answer: ${q.question}`} placeholder="Other…" value={other[q.question] ?? ""} maxLength={2000}
              onChange={(e) => { const v = e.target.value; setOther((o) => ({ ...o, [q.question]: v })); if (!q.multiSelect && v) setPicked((p) => ({ ...p, [q.question]: [] })); }}
              className="h-9 rounded-lg border bg-background px-3 outline-none focus:border-ring" />
          </div>
        </fieldset>
      ))}
      {done ? (
        <p className="text-xs text-muted-foreground">{ask.answer === "deny" ? "Skipped" : "Answered"}</p>
      ) : (
        <div className="flex gap-2">
          <Button type="submit" size="sm" disabled={!ready}>Submit</Button>
          <Button type="button" size="sm" variant="ghost" onClick={() => onAnswer?.(ask, "deny")}>Skip</Button>
        </div>
      )}
    </form>
  );
}

const VERBS = ["Thinking", "Pondering", "Musing", "Brewing", "Noodling", "Crafting", "Mulling", "Tinkering", "Percolating", "Conjuring"];

const SLOW_MS = 15_000;
const duration = (ms: number) => { const s = Math.round(ms / 1000); return s < 60 ? `${s}s` : `${Math.floor(s / 60)}m ${s % 60}s`; };

/** Where the time went, under a reply that took long to begin. */
function SlowReply({ wait }: { wait: ChatWait }) {
  if (wait.startMs + wait.modelMs < SLOW_MS) return null;
  return (
    <p className="text-xs text-muted-foreground">
      Slow start: Claude Code and its MCP servers {duration(wait.startMs)}, first answer {duration(wait.modelMs)}.
      {wait.retries > 0 && ` Requests to Anthropic failed and were tried again ${wait.retries} time${wait.retries === 1 ? "" : "s"} (${wait.reason}).`}
      {wait.startMs >= SLOW_MS && wait.mcp.length > 0 && ` MCP servers not connected: ${wait.mcp.join(", ")}.`}
    </p>
  );
}

/** Claude-style progress line: a small pixel buddy, a changing verb and the elapsed time. */
function Working({ label }: { label?: string | null }) {
  const [seconds, setSeconds] = useState(0);
  useEffect(() => {
    const started = Date.now();
    const timer = setInterval(() => setSeconds(Math.floor((Date.now() - started) / 1000)), 1000);
    return () => clearInterval(timer);
  }, []);
  return (
    <p role="status" className="flex items-center gap-2 text-sm text-[#D97757]">
      <PixelBuddy />
      <span className="font-medium">{label ?? VERBS[Math.floor(seconds / 3) % VERBS.length]}…</span>
      <span className="text-xs text-muted-foreground">({seconds}s)</span>
    </p>
  );
}

// An original 9×8 pixel creature: # body, o eye, - legs.
const BUDDY = [
  "..#####..",
  ".#######.",
  "##o###o##",
  "#########",
  ".#######.",
  ".#######.",
  ".-.-.-.-.",
  ".........",
];

/** Orkivo's own pixel critters (drawn for Orkivo, not copied sprites); one is picked at random. */
const CRITTERS = [
  BUDDY,
  // T-rex
  ["....#####", "....#o###", "....#####", "#...###..", "##.#####.", ".#######.", "..#####..", "..-..-..."],
  // Bird
  [".........", "...###...", "..#o####.", "#######..", ".######..", "..####...", "...-.-...", "........."],
  // Running cat
  ["#.#......", "###......", "#o#.....#", "########.", ".#######.", ".#######.", "-.-...-.-", "........."],
  // Hopping frog
  [".........", ".##...##.", "#o#####o#", "#########", ".#######.", "##.###.##", "-.......-", "........."],
];
/** Claude orange and the Orkivo chart palette (index.css). */
const CRITTER_COLORS = ["#D97757", "#B9A0E8", "#E694A8", "#73C7BD", "#8DAFE8", "#E5BC7A"];
const pick = <T,>(list: T[]) => list[Math.floor(Math.random() * list.length)];

function PixelBuddy() {
  const [{ sprite, color }] = useState(() => ({ sprite: pick(CRITTERS), color: pick(CRITTER_COLORS) }));
  return (
    <svg aria-hidden viewBox="0 0 9 8" className="pixel-buddy size-6 shrink-0" shapeRendering="crispEdges">
      {sprite.flatMap((row, y) => [...row].map((c, x) => c === "." ? null : (
        <rect key={`${x}-${y}`} x={x} y={y} width={1} height={1}
          className={c === "o" ? "pixel-eye" : c === "-" ? "pixel-leg" : undefined}
          fill={c === "o" ? "#1f1f1f" : color} />
      )))}
    </svg>
  );
}

/** Tool calls in Claude Code's style: ⏺ per action, folded once the reply is done. */
function Steps({ steps, streaming }: { steps: ChatStep[]; streaming: boolean }) {
  return (
    <details className="font-mono text-xs" open={streaming}>
      <summary className="text-muted-foreground hover:text-foreground">
        {streaming ? `${steps.length} action${steps.length === 1 ? "" : "s"}` : `Used ${steps.length} action${steps.length === 1 ? "" : "s"}`}
      </summary>
      <ul className="mt-1 grid gap-1">
        {steps.map((s, i) => {
          const StepIcon = STEP_ICONS[s.kind] ?? Plug;
          const active = streaming && i === steps.length - 1;
          return (
            <li key={i} className="flex items-center gap-2">
              <span aria-hidden className={active ? "animate-pulse text-[#D97757]" : "text-success"}>⏺</span>
              <StepIcon aria-hidden className="size-3 shrink-0 text-muted-foreground" />
              <span className="truncate">{s.label}</span>
            </li>
          );
        })}
      </ul>
    </details>
  );
}
