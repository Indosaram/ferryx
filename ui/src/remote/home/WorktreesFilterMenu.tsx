import { Check, Search, SlidersHorizontal, X } from "lucide-react";
import { useEffect, useRef } from "react";

import { cn } from "../../lib/cn";
import { useOverlayHistory } from "./usePhoneNavigation";

export type WorktreesFilterMachine = {
  readonly machineId: string;
  readonly label: string;
  readonly online: boolean;
};

export type WorktreesFilterButtonProps = {
  readonly open: boolean;
  readonly hasActiveFilter: boolean;
  readonly onToggle: () => void;
};

export function WorktreesFilterButton({ open, hasActiveFilter, onToggle }: WorktreesFilterButtonProps) {
  return (
    <button
      type="button"
      data-testid="worktrees-filter-button"
      aria-label="Filter worktrees"
      title="Filter & search"
      aria-expanded={open}
      aria-haspopup="dialog"
      onClick={onToggle}
      className={cn(
        "relative grid size-11 shrink-0 place-items-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        open || hasActiveFilter
          ? "bg-chat-surface-raised text-chat-foreground"
          : "text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
      )}
    >
      <SlidersHorizontal aria-hidden="true" className="size-[19px]" />
      {hasActiveFilter ? (
        <span
          aria-hidden="true"
          data-testid="worktrees-filter-active-dot"
          className="absolute right-2.5 top-2.5 size-2 rounded-full bg-status-working ring-2 ring-chat-screen"
        />
      ) : null}
    </button>
  );
}

export type WorktreesFilterPopoverProps = {
  readonly open: boolean;
  readonly onClose: () => void;
  readonly query: string;
  readonly onQueryChange: (query: string) => void;
  readonly machines: readonly WorktreesFilterMachine[];
  readonly selectedMachineId: string | "all";
  readonly onSelectedMachineChange: (machineId: string | "all") => void;
};

export function WorktreesFilterPopover({
  open,
  onClose,
  query,
  onQueryChange,
  machines,
  selectedMachineId,
  onSelectedMachineChange,
}: WorktreesFilterPopoverProps) {
  const inputRef = useRef<HTMLInputElement | null>(null);
  const hasActiveFilter = query.trim().length > 0 || selectedMachineId !== "all";

  useOverlayHistory(open, onClose);

  useEffect(() => {
    if (!open) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open, onClose]);

  if (!open) return null;

  return (
    <>
      <button
        type="button"
        aria-label="Close filter menu"
        data-testid="worktrees-filter-backdrop"
        onClick={onClose}
        className="fixed inset-0 z-40 bg-black/30"
      />
      <div
        role="dialog"
        aria-label="Filter worktrees"
        data-testid="worktrees-filter-popover"
        className="fixed right-[max(1rem,env(safe-area-inset-right))] top-[calc(env(safe-area-inset-top,0px)+64px)] z-50 w-[min(320px,calc(100vw-32px))] rounded-2xl border border-chat-border bg-chat-surface-raised p-3 shadow-2xl"
      >
        <div className="relative flex items-center">
          <Search
            aria-hidden="true"
            className="pointer-events-none absolute left-3 size-4 text-chat-foreground-tertiary"
          />
          <input
            ref={inputRef}
            type="search"
            role="searchbox"
            aria-label="Filter worktrees"
            placeholder="Search worktrees…"
            value={query}
            onChange={(event) => onQueryChange(event.target.value)}
            className="h-11 w-full rounded-xl border border-chat-border/70 bg-chat-screen pl-9 pr-11 text-base text-chat-foreground placeholder:text-chat-foreground-tertiary focus:border-chat-border focus:outline-none focus:ring-1 focus:ring-ring"
          />
          {query.length > 0 ? (
            <button
              type="button"
              aria-label="Clear search"
              onClick={() => {
                onQueryChange("");
                inputRef.current?.focus();
              }}
              className="absolute right-0.5 grid size-10 place-items-center rounded-lg text-chat-foreground-tertiary hover:bg-chat-row-hover hover:text-chat-foreground"
            >
              <X aria-hidden="true" className="size-3.5" />
            </button>
          ) : null}
        </div>

        {machines.length > 1 ? (
          <div className="mt-3">
            <div className="px-1 pb-1.5 text-[11px] font-medium uppercase tracking-[0.04em] text-chat-foreground-tertiary">
              Computer
            </div>
            <div
              data-testid="remote-worktrees-host-filter"
              role="tablist"
              aria-label="Filter computers"
              className="flex max-h-[45vh] flex-col gap-0.5 overflow-y-auto"
            >
              <button
                type="button"
                role="tab"
                aria-selected={selectedMachineId === "all"}
                onClick={() => onSelectedMachineChange("all")}
                className={cn(
                  "flex min-h-10 w-full items-center justify-between gap-2 rounded-xl px-2.5 text-left text-sm transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  selectedMachineId === "all"
                    ? "bg-chat-row-hover font-medium text-chat-foreground"
                    : "text-chat-foreground-secondary hover:bg-chat-row-hover/60",
                )}
              >
                <span className="truncate">All computers · {machines.length}</span>
                {selectedMachineId === "all" ? (
                  <Check aria-hidden="true" className="size-4 shrink-0 text-status-working" />
                ) : null}
              </button>
              {machines.map((machine) => {
                const selected = selectedMachineId === machine.machineId;
                return (
                  <button
                    key={machine.machineId}
                    type="button"
                    role="tab"
                    aria-selected={selected}
                    onClick={() => onSelectedMachineChange(machine.machineId)}
                    className={cn(
                      "flex min-h-10 w-full items-center justify-between gap-2 rounded-xl px-2.5 text-left text-sm transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      selected
                        ? "bg-chat-row-hover font-medium text-chat-foreground"
                        : "text-chat-foreground-secondary hover:bg-chat-row-hover/60",
                    )}
                  >
                    <span className="flex min-w-0 items-center gap-2">
                      <span
                        aria-hidden="true"
                        className={cn(
                          "size-2 shrink-0 rounded-full",
                          machine.online ? "bg-status-success" : "bg-chat-foreground-tertiary/50",
                        )}
                      />
                      <span className="truncate">{machine.label}</span>
                    </span>
                    {selected ? (
                      <Check aria-hidden="true" className="size-4 shrink-0 text-status-working" />
                    ) : null}
                  </button>
                );
              })}
            </div>
          </div>
        ) : null}

        <div className="mt-3 flex items-center justify-between border-t border-chat-border/50 pt-2">
          {hasActiveFilter ? (
            <button
              type="button"
              onClick={() => {
                onQueryChange("");
                onSelectedMachineChange("all");
              }}
              className="inline-flex min-h-11 items-center rounded-lg px-3 text-xs font-medium text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground"
            >
              Clear filters
            </button>
          ) : (
            <span className="px-1 text-xs text-chat-foreground-tertiary">
              {machines.length <= 1 ? "Filter by name or branch" : "Search or pick a computer"}
            </span>
          )}
          <button
            type="button"
            onClick={onClose}
            className="inline-flex min-h-11 items-center rounded-lg bg-chat-row-hover px-3.5 text-xs font-medium text-chat-foreground hover:bg-chat-surface-hover"
          >
            Done
          </button>
        </div>
      </div>
    </>
  );
}
