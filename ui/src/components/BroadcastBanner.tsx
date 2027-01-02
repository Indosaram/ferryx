import { Radio, RotateCcw, Send, X } from "lucide-react";
import { useState, type KeyboardEvent } from "react";

import { isBroadcastActive, type BroadcastReceipt } from "../state/paneBroadcast";

export type BroadcastBannerProps = {
  selectedLeafIds: ReadonlySet<string>;
  /** Distinct backend sessions the selection reaches (mirrors of one session count once). */
  targetSessionCount: number;
  receipt: BroadcastReceipt | null;
  /** Re-sends to `receipt.retryableLeafIds`; never offered for `sent` or `unknown` targets. */
  onRetryFailed: (leafIds: readonly string[]) => void;
  /** Leaves broadcast mode (button or Escape while the banner has focus). */
  onExit: () => void;
  retrying?: boolean;
  /** Sends one line to every selected pane; omitted, the banner offers no input. */
  onSend?: (text: string) => void;
  sending?: boolean;
};

function outcomeSummary(receipt: BroadcastReceipt): string[] {
  const { sent, queued, failed, unknown, deduplicated } = receipt.counts;
  const parts: string[] = [];
  if (sent > 0) parts.push(`${sent} sent`);
  if (queued > 0) parts.push(`${queued} queued`);
  if (failed > 0) parts.push(`${failed} failed`);
  if (unknown > 0) parts.push(`${unknown} unknown — excluded from retry`);
  if (deduplicated > 0) parts.push(`${deduplicated} deduplicated`);
  return parts;
}

/** Compact bar shown while two or more panes receive broadcast input. */
export function BroadcastBanner({
  selectedLeafIds,
  targetSessionCount,
  receipt,
  onRetryFailed,
  onExit,
  retrying = false,
  onSend,
  sending = false,
}: BroadcastBannerProps) {
  const [draft, setDraft] = useState("");
  if (!isBroadcastActive(selectedLeafIds)) return null;
  const retryable = receipt?.retryableLeafIds ?? [];
  const summary = receipt ? outcomeSummary(receipt) : [];
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    onExit();
  };
  const send = () => {
    if (!onSend || sending || draft.length === 0) return;
    onSend(draft);
    setDraft("");
  };

  return (
    <div
      role="status"
      aria-live="polite"
      data-testid="broadcast-banner"
      onKeyDown={onKeyDown}
      style={{ paddingLeft: "calc(0.75rem + var(--workspace-traffic-light-clearance, 0px))" }}
      className="flex items-center gap-2 border-b border-border bg-card px-3 py-1.5 text-[12px] text-card-foreground"
    >
      <Radio className="size-3.5 shrink-0 text-primary" aria-hidden />
      <span className="font-medium">
        Broadcasting to {targetSessionCount} {targetSessionCount === 1 ? "session" : "sessions"}
      </span>
      {summary.length > 0 ? (
        <span data-testid="broadcast-banner-summary" className="truncate text-muted-foreground">
          {summary.join(" · ")}
        </span>
      ) : null}
      {onSend ? (
        <form
          className="flex min-w-0 flex-1 items-center gap-1"
          onSubmit={(event) => {
            event.preventDefault();
            send();
          }}
        >
          <input
            type="text"
            data-testid="broadcast-banner-input"
            aria-label="Broadcast input"
            placeholder="Type a line for every selected pane"
            value={draft}
            disabled={sending}
            onChange={(event) => setDraft(event.currentTarget.value)}
            className="h-6 min-w-0 flex-1 rounded-md border border-border bg-background px-2 text-[12px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
          />
          <button
            type="submit"
            data-testid="broadcast-banner-send"
            disabled={sending || draft.length === 0}
            className="inline-flex items-center gap-1 rounded-md border border-border px-2 py-0.5 hover:bg-accent disabled:opacity-50"
          >
            <Send className="size-3" aria-hidden />
            Send
          </button>
        </form>
      ) : null}
      <div className="ml-auto flex items-center gap-1.5">
        {retryable.length > 0 ? (
          <button
            type="button"
            data-testid="broadcast-banner-retry"
            disabled={retrying}
            onClick={() => onRetryFailed(retryable)}
            className="inline-flex items-center gap-1 rounded-md border border-border px-2 py-0.5 text-destructive hover:bg-accent disabled:opacity-50"
          >
            <RotateCcw className="size-3" aria-hidden />
            Retry failed ({retryable.length})
          </button>
        ) : null}
        <button
          type="button"
          data-testid="broadcast-banner-exit"
          onClick={onExit}
          aria-label="Exit broadcast"
          className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <X className="size-3" aria-hidden />
          Exit
        </button>
      </div>
    </div>
  );
}
