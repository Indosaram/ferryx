import { Radio, RotateCcw, X } from "lucide-react";
import type { KeyboardEvent } from "react";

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
}: BroadcastBannerProps) {
  if (!isBroadcastActive(selectedLeafIds)) return null;
  const retryable = receipt?.retryableLeafIds ?? [];
  const summary = receipt ? outcomeSummary(receipt) : [];
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    onExit();
  };

  return (
    <div
      role="status"
      aria-live="polite"
      data-testid="broadcast-banner"
      onKeyDown={onKeyDown}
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
