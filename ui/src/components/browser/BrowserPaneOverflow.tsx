import { useEffect, useId, useState } from "react";
import { MoreHorizontal, type LucideIcon } from "lucide-react";

import { shortcutLabel, type ShortcutActionId } from "../../lib/shortcuts";

/**
 * One action in a browser pane's overflow menu. Features whose toolbar entry is hidden on a
 * Chromium tab (history, element pick, search suggestions, reader mode, translation, engine
 * switch) each add an item; `id` is stable and becomes the item's `data-overflow-item`.
 */
export type BrowserPaneOverflowItem = {
  readonly id: string;
  readonly label: string;
  readonly icon: LucideIcon;
  readonly onSelect: () => void;
  readonly shortcut?: ShortcutActionId;
  readonly disabled?: boolean;
  readonly pressed?: boolean;
};

type BrowserPaneOverflowProps = {
  items: readonly BrowserPaneOverflowItem[];
};

/**
 * The pane-level "More" menu. It renders inline (it pushes the page view down instead of
 * floating over it), because DOM cannot be drawn above a native page view.
 */
export function BrowserPaneOverflow({ items }: BrowserPaneOverflowProps) {
  const [open, setOpen] = useState(false);
  const menuId = useId();
  useEffect(() => {
    if (!open) return;
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    window.addEventListener("keydown", closeOnEscape);
    return () => window.removeEventListener("keydown", closeOnEscape);
  }, [open]);
  return (
    <div className="flex flex-col items-end">
      <button
        type="button"
        aria-label="More browser actions"
        title="More browser actions"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-controls={open ? menuId : undefined}
        data-testid="browser-pane-overflow"
        onClick={() => setOpen((current) => !current)}
        className="inline-flex size-6 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <MoreHorizontal className="size-3.5" aria-hidden="true" />
      </button>
      {open ? (
        <div id={menuId} role="menu" aria-label="Browser actions" data-testid="browser-pane-overflow-menu" className="flex max-h-32 flex-wrap justify-end gap-1 overflow-y-auto py-1">
          {items.map((item) => {
            const Icon = item.icon;
            const chord = item.shortcut ? shortcutLabel(item.shortcut) : "";
            return (
              <button
                key={item.id}
                type="button"
                role={item.pressed === undefined ? "menuitem" : "menuitemcheckbox"}
                data-overflow-item={item.id}
                data-shortcut={item.shortcut}
                disabled={item.disabled}
                aria-checked={item.pressed}
                title={chord ? `${item.label} (${chord})` : item.label}
                onClick={() => {
                  setOpen(false);
                  item.onSelect();
                }}
                className={`inline-flex h-7 items-center gap-1.5 rounded px-2 text-[11px] text-muted-foreground transition-colors hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-40 ${item.pressed ? "bg-muted text-foreground" : ""}`}
              >
                <Icon className="size-3.5" aria-hidden="true" />
                <span>{item.label}</span>
                {chord ? <kbd className="font-mono text-[10px] text-muted-foreground/80">{chord}</kbd> : null}
              </button>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}
