import { useEffect, useRef } from "react";
import { cn } from "cn";

/** One row of the composer's `/` or `@` menu. */
export type MenuItem = {
  key: string;
  label: string;
  description?: string | null;
  group: string;
  /** Where it comes from, e.g. "plugin" or "project". */
  badge?: string | null;
  disabled?: boolean;
  /** An image URL, e.g. a file-type icon. */
  icon?: string;
};

/** A command Orkivo runs itself; it never reaches the AI. */
export type SlashCommand = { name: string; description: string; run: () => void; disabled?: boolean };

/** Items whose label starts with `query` first, then those containing it (label or description). */
export function filterItems<T extends MenuItem>(items: T[], query: string): T[] {
  const q = query.toLowerCase();
  if (!q) return items;
  const starts = items.filter((i) => i.label.toLowerCase().startsWith(q));
  const rest = items.filter((i) => !starts.includes(i) && (i.label.toLowerCase().includes(q) || i.description?.toLowerCase().includes(q)));
  return [...starts, ...rest];
}

/** By place, not by key: two paths that differ only in punctuation must never share an id. */
export const menuOptionId = (index: number) => `composer-menu-option-${index}`;

/** The list above the message box; the textarea keeps focus and drives it with the keyboard. */
export function SlashMenu({ id, label, items, active, empty, onPick, onHover }: {
  id: string;
  label: string;
  items: MenuItem[];
  active: number;
  /** Shown when nothing matches (or while loading). */
  empty: string;
  onPick: (item: MenuItem) => void;
  onHover: (index: number) => void;
}) {
  const list = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const el = items[active] && list.current?.querySelector(`#${menuOptionId(active)}`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [active, items]);
  return (
    // Pressing anywhere in it (its scrollbar too) keeps the textarea focused, so the menu stays.
    <div ref={list} id={id} role="listbox" aria-label={label} onMouseDown={(e) => e.preventDefault()}
      className="absolute inset-x-0 bottom-full z-20 mb-1.5 max-h-64 overflow-y-auto rounded-xl border bg-popover p-1 text-popover-foreground shadow-lg">
      {items.length === 0 && <p className="px-2 py-1.5 text-xs text-muted-foreground">{empty}</p>}
      {items.map((item, i) => (
        <div key={item.key}>
          {item.group !== items[i - 1]?.group && <div role="presentation" className="px-2 pt-1.5 pb-0.5 text-[11px] font-medium text-muted-foreground">{item.group}</div>}
          <div id={menuOptionId(i)} role="option" aria-label={[item.label, item.description, item.badge].filter(Boolean).join(", ")} aria-selected={i === active} aria-disabled={item.disabled || undefined}
            // Keep the textarea focused: the pick happens on mouse down.
            onMouseDown={(e) => { e.preventDefault(); if (!item.disabled) onPick(item); }}
            // Only a moving pointer picks the row: rows sliding under a still one while the keys scroll do not.
            onMouseMove={(e) => { if (e.movementX || e.movementY) onHover(i); }}
            className={cn("flex h-7 cursor-pointer items-center gap-2 rounded-md px-2 text-xs",
              i === active && "bg-accent text-accent-foreground", item.disabled && "cursor-default opacity-50")}>
            {item.icon && <img src={item.icon} alt="" className="size-4 shrink-0" />}
            <span className="shrink-0 font-medium">{item.label}</span>
            {item.description && <span className="min-w-0 flex-1 truncate text-muted-foreground">{item.description}</span>}
            {item.badge && <span className="ml-auto max-w-32 shrink-0 truncate rounded border px-1 text-[10px] text-muted-foreground">{item.badge}</span>}
          </div>
        </div>
      ))}
    </div>
  );
}
