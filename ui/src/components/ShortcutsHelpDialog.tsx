import { AlertTriangle, Keyboard, Search, X } from "lucide-react";
import { useId, useMemo, useState } from "react";

import { filterFuzzy } from "../lib/fuzzy";
import type { ShortcutOverrides } from "../lib/shortcutOverrides";
import { buildShortcutHelpGroups, resolvedShortcuts, type ShortcutPreset } from "../lib/shortcuts";
import { useModalDialog } from "./useModalDialog";

export type ShortcutsHelpDialogProps = {
  isMac: boolean;
  /** The browser client remaps chords the browser reserves; the list shows what actually fires. */
  isWeb: boolean;
  overrides: ShortcutOverrides;
  preset: ShortcutPreset;
  onClose: () => void;
  /** Opens Settings > Keyboard Shortcuts, where bindings are changed. */
  onOpenShortcutSettings: () => void;
};

type HelpRow = ReturnType<typeof buildShortcutHelpGroups>[number]["shortcuts"][number] & { group: string };

/**
 * Read-only cheat sheet for the `SHORTCUTS` registry (`help.showShortcuts`): every command with
 * its effective binding on this platform, the user's overrides and any chord two commands share.
 */
export function ShortcutsHelpDialog({
  isMac,
  isWeb,
  overrides,
  preset,
  onClose,
  onOpenShortcutSettings,
}: ShortcutsHelpDialogProps) {
  const titleId = useId();
  const [query, setQuery] = useState("");
  const { dialogRef } = useModalDialog({ onEscape: onClose });

  const rows = useMemo<HelpRow[]>(
    () =>
      // The registry resolves as the desktop table; `isWeb` applies the browser remap exactly once.
      buildShortcutHelpGroups(resolvedShortcuts(overrides, preset, isMac, true), isMac, isWeb).flatMap(({ group, shortcuts }) =>
        shortcuts.map((shortcut) => ({ ...shortcut, group })),
      ),
    [isMac, isWeb, overrides, preset],
  );
  const groups = useMemo(() => {
    const trimmed = query.trim();
    const visible = trimmed
      ? filterFuzzy(rows, trimmed, (row) => row.title, (row) => [row.group, row.label, ...row.aliases]).map(
          (result) => result.item,
        )
      : rows;
    const byGroup = new Map<string, HelpRow[]>();
    for (const row of visible) byGroup.set(row.group, [...(byGroup.get(row.group) ?? []), row]);
    return [...byGroup];
  }, [query, rows]);

  return (
    <div className="fixed inset-0 z-50 flex items-start justify-center bg-black/40 pt-[10vh]" onMouseDown={onClose}>
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        className="flex max-h-[75vh] w-[min(640px,92vw)] flex-col overflow-hidden rounded-lg border border-border bg-popover text-popover-foreground shadow-2xl"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <header className="flex items-center gap-2 border-b border-border px-4 py-3">
          <Keyboard className="size-4 text-muted-foreground" aria-hidden="true" />
          <h2 id={titleId} className="text-sm font-semibold">
            Keyboard shortcuts
          </h2>
          <span
            data-testid="shortcuts-help-platform"
            className="rounded border border-border px-1.5 py-0.5 text-[10px] text-muted-foreground"
          >
            {isMac ? "macOS: ⌘ Command, ⌥ Option" : "Windows/Linux: Ctrl, Alt"}
          </span>
          <button
            type="button"
            aria-label="Close keyboard shortcuts"
            onClick={onClose}
            className="ml-auto rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <X className="size-4" />
          </button>
        </header>
        <div className="flex items-center gap-2 border-b border-border px-4 py-2">
          <Search className="size-3.5 text-muted-foreground" aria-hidden="true" />
          <input
            autoFocus
            type="search"
            aria-label="Filter shortcuts"
            placeholder="Filter by command, group or key"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            className="h-7 min-w-0 flex-1 bg-transparent text-[13px] outline-none placeholder:text-muted-foreground/70"
          />
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-2 scrollbar-sleek">
          {groups.length === 0 ? (
            <p role="status" className="py-6 text-center text-[13px] text-muted-foreground">
              No shortcuts match “{query.trim()}”.
            </p>
          ) : (
            groups.map(([group, groupRows]) => (
              <section key={group} aria-label={group} className="py-2">
                <h3 className="mb-1 text-[10px] font-semibold uppercase tracking-[0.08em] text-muted-foreground/70">{group}</h3>
                <ul className="space-y-0.5">
                  {groupRows.map((row) => (
                    <li key={row.id} data-shortcut-id={row.id} className="flex items-center gap-2 py-1 text-[13px]">
                      <span className="min-w-0 flex-1 truncate">{row.title}</span>
                      {row.overridden ? (
                        <span className="rounded bg-accent px-1.5 py-0.5 text-[10px] text-accent-foreground">Custom</span>
                      ) : null}
                      {row.conflict ? (
                        <span
                          title="Another command uses the same keys"
                          className="flex items-center gap-1 rounded border border-destructive/50 px-1.5 py-0.5 text-[10px] text-destructive"
                        >
                          <AlertTriangle className="size-3" aria-hidden="true" />
                          Conflict
                        </span>
                      ) : null}
                      {row.label ? (
                        [row.label, ...row.aliases].map((label, index) => (
                          <kbd
                            key={`${label}-${index}`}
                            className="rounded border border-border bg-muted px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground"
                          >
                            {label}
                          </kbd>
                        ))
                      ) : (
                        <span className="text-[11px] text-muted-foreground/70">Unbound</span>
                      )}
                    </li>
                  ))}
                </ul>
              </section>
            ))
          )}
        </div>
        <footer className="flex justify-end border-t border-border px-4 py-2">
          <button
            type="button"
            onClick={onOpenShortcutSettings}
            className="rounded px-2 py-1 text-[12px] text-primary hover:bg-accent"
          >
            Customize in Settings
          </button>
        </footer>
      </div>
    </div>
  );
}
