import React, { useEffect, useRef, useState } from "react";
import { ChevronRight, GitBranch, Layers, MoreHorizontal, Trash2, Undo2 } from "lucide-react";
import { cn } from "../../../lib/cn";
import { useChatDensity } from "../ChatDensityContext";
import { MobileSheet } from "../MobileSheet";

export interface StructuredSessionActionsMenuProps {
  readonly running: boolean;
  readonly canRewind: boolean;
  readonly rewindAvailable: boolean;
  readonly revertFilesSupported: boolean;
  readonly compactOffered: boolean;
  readonly canNavigateTree: boolean;
  readonly drawerOpen: boolean;
  readonly onUndo: () => void;
  readonly onRevertFiles: () => void;
  readonly onCompact: () => void;
  readonly onToggleTree: () => void;
  readonly onClear: () => void;
}

/**
 * The structured session's actions behind one ⋯ button in the chat header, in place of the row
 * of lane buttons the composer used to carry. Desktop opens a popover that leaves the native
 * terminal drawing (`data-native-terminal-yield="off"`); mobile opens the same list in a sheet.
 */
export function StructuredSessionActionsMenu({
  running,
  canRewind,
  rewindAvailable,
  revertFilesSupported,
  compactOffered,
  canNavigateTree,
  drawerOpen,
  onUndo,
  onRevertFiles,
  onCompact,
  onToggleTree,
  onClear,
}: StructuredSessionActionsMenuProps) {
  const desktop = useChatDensity() === "desktop";
  const [open, setOpen] = useState(false);
  const [undoOpen, setUndoOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    if (!open) setUndoOpen(false);
    if (!open || !desktop) return;
    const onPointerDown = (event: PointerEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    rootRef.current?.querySelector<HTMLElement>('[role="menuitem"]:not([disabled])')?.focus();
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [desktop, open]);

  const run = (action: () => void) => () => {
    setOpen(false);
    action();
  };
  const row = cn(
    "flex w-full items-center gap-2.5 rounded-lg px-2.5 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:bg-chat-surface-hover focus-visible:outline-none disabled:pointer-events-none disabled:opacity-40",
    desktop ? "min-h-8 text-[13px]" : "min-h-11 text-[15px]",
  );
  const icon = "size-3.5 shrink-0 text-chat-foreground-secondary";

  const items = (
    <div
      role="menu"
      aria-label="Session actions"
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          setOpen(false);
          triggerRef.current?.focus();
          return;
        }
        if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
        const all = Array.from(event.currentTarget.querySelectorAll<HTMLElement>('[role="menuitem"]:not([disabled])'));
        if (all.length === 0) return;
        event.preventDefault();
        const at = all.indexOf(document.activeElement as HTMLElement);
        all[event.key === "ArrowDown" ? (at + 1) % all.length : (at - 1 + all.length) % all.length]?.focus();
      }}
      className="flex flex-col"
    >
      {canRewind ? (
        <>
          <button
            type="button"
            role="menuitem"
            data-testid="structured-undo-button"
            aria-haspopup="menu"
            aria-expanded={undoOpen}
            aria-label="Undo the last turn"
            disabled={running || !rewindAvailable}
            onClick={() => setUndoOpen((value) => !value)}
            className={row}
          >
            <Undo2 aria-hidden="true" className={icon} />
            <span className="flex-1">Undo</span>
            <ChevronRight aria-hidden="true" className={cn("size-3 text-chat-foreground-tertiary transition-transform", undoOpen && "rotate-90")} />
          </button>
          {undoOpen ? (
            <div role="menu" aria-label="Undo" data-testid="structured-undo-menu" className="ml-6 flex flex-col border-l border-chat-border pl-1">
              <button type="button" role="menuitem" data-testid="structured-undo-keep-changes" onClick={run(onUndo)} className={row}>
                Revert and keep changes
              </button>
              {revertFilesSupported ? (
                <button type="button" role="menuitem" data-testid="structured-undo-revert-files" onClick={run(onRevertFiles)} className={row}>
                  Revert files too
                </button>
              ) : null}
            </div>
          ) : null}
        </>
      ) : null}
      {compactOffered ? (
        <button type="button" role="menuitem" data-testid="structured-compact-button" disabled={running} onClick={run(onCompact)} className={row}>
          <Layers aria-hidden="true" className={icon} />
          Compact
        </button>
      ) : null}
      {canNavigateTree ? (
        <button
          type="button"
          role="menuitem"
          data-testid="structured-tree-button"
          aria-expanded={drawerOpen}
          aria-label="Show the session branches and actions"
          onClick={run(onToggleTree)}
          className={row}
        >
          <GitBranch aria-hidden="true" className={icon} />
          Branches
        </button>
      ) : null}
      <button type="button" role="menuitem" data-testid="structured-clear-button" disabled={running} onClick={run(onClear)} className={row}>
        <Trash2 aria-hidden="true" className={icon} />
        Clear
      </button>
    </div>
  );

  return (
    <div ref={rootRef} className="relative flex shrink-0">
      <button
        ref={triggerRef}
        type="button"
        data-testid="structured-session-actions"
        aria-label="Session actions"
        aria-haspopup="menu"
        aria-expanded={open}
        title="Session actions"
        onClick={() => setOpen((value) => !value)}
        className={cn(
          "flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          desktop ? "size-7" : "size-11",
          open && "bg-chat-surface-hover text-chat-foreground",
        )}
      >
        <MoreHorizontal aria-hidden="true" className="size-4" />
      </button>
      {desktop && open ? (
        <div
          data-testid="structured-session-actions-popover"
          data-slot="popover-popup"
          data-native-terminal-yield="off"
          className="absolute right-0 top-full z-30 mt-1 w-56 rounded-xl border border-chat-border bg-chat-surface-raised p-1 shadow-lg"
        >
          {items}
        </div>
      ) : null}
      {!desktop ? (
        <MobileSheet
          open={open}
          onOpenChange={setOpen}
          title="Session actions"
          ariaLabel="Session actions"
          testId="structured-session-actions-sheet"
        >
          {open ? items : null}
        </MobileSheet>
      ) : null}
    </div>
  );
}
