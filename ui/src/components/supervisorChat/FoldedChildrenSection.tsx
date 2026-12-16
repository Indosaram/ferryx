// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4): the child threads of a thread, folded to
// one row each with their latest reply. The props are frozen by task 1.
import { ChevronDown, ChevronRight } from "lucide-react";
import { useState } from "react";

import { cn } from "../../lib/cn";
import type { FoldedChildSummary } from "../../lib/supervisorChatTypes";

export type FoldedChildrenSectionProps = {
  readonly items: readonly FoldedChildSummary[];
  readonly onOpenChild: (threadId: string) => void;
  readonly defaultOpen?: boolean;
  readonly variant: "desktop" | "mobile";
};

export function FoldedChildrenSection({ items, onOpenChild, defaultOpen = false, variant }: FoldedChildrenSectionProps) {
  const [open, setOpen] = useState(defaultOpen);
  const mobile = variant === "mobile";
  if (items.length === 0) return null;

  return (
    <div data-testid="folded-children" className="flex flex-col gap-1">
      <button
        type="button"
        data-testid="folded-children-toggle"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
        className={cn(
          "flex items-center gap-1.5 self-start rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          mobile ? "min-h-11 px-2 text-phone-label" : "min-h-7 px-2 text-xs",
        )}
      >
        {open ? <ChevronDown aria-hidden className="size-4 shrink-0" /> : <ChevronRight aria-hidden className="size-4 shrink-0" />}
        <span>
          {items.length} {items.length === 1 ? "child thread" : "child threads"}
        </span>
      </button>
      {open ? (
        <ul className="flex flex-col gap-1">
          {items.map((child) => (
            <li key={child.threadId}>
              <button
                type="button"
                data-testid="folded-child-row"
                data-thread-id={child.threadId}
                onClick={() => onOpenChild(child.threadId)}
                className={cn(
                  "flex w-full min-w-0 flex-col gap-0.5 rounded-lg border border-chat-border bg-chat-surface-raised text-left transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  mobile ? "min-h-11 px-3 py-2" : "px-2.5 py-2",
                )}
              >
                <span className="flex min-w-0 items-center gap-2">
                  <span className={cn("min-w-0 flex-1 truncate font-medium text-chat-foreground", mobile ? "text-phone-body" : "text-[13px]")}>
                    {child.title}
                  </span>
                  <span className={cn("shrink-0 tabular-nums text-chat-foreground-tertiary", mobile ? "text-xs" : "text-[11px]")}>
                    {child.turnCount} {child.turnCount === 1 ? "turn" : "turns"}
                  </span>
                </span>
                <span className={cn("flex min-w-0 items-center gap-2 text-chat-foreground-tertiary", mobile ? "text-xs" : "text-[11px]")}>
                  <span className="shrink-0">{child.harnessId}</span>
                  <span aria-hidden>·</span>
                  <span className="shrink-0">{child.status}</span>
                </span>
                {child.latestReply ? (
                  <span className={cn("truncate text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>{child.latestReply}</span>
                ) : null}
              </button>
            </li>
          ))}
        </ul>
      ) : null}
    </div>
  );
}
