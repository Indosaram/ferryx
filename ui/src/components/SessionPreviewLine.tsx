import { formatAttentionTime } from "../features/ferryx/attention/attentionModel";
import { cn } from "../lib/cn";
import { sessionPreview, type SessionPreviewSource } from "../lib/sessionPreview";

export type SessionPreviewLineProps = {
  readonly title?: string | null;
  readonly activity?: SessionPreviewSource | null;
  /** Shows the hub summary when there is no `lastAction`; off unless the owner opted in. */
  readonly summariesEnabled?: boolean;
  /** Clock for the summary age; defaults to the render time. */
  readonly now?: number;
  readonly className?: string;
};

/**
 * One safe preview line under a session row, shared by the desktop sidebar and the phone list.
 * `lastAction` renders as a status chip; an opted-in summary renders as text whose tooltip names
 * its age ("Summary · 5m ago") or "Stale". Renders nothing when the preview would repeat the title.
 */
export function SessionPreviewLine({ title, activity, summariesEnabled = false, now, className }: SessionPreviewLineProps) {
  const preview = sessionPreview({ title, activity, summariesEnabled });
  if (!preview) return null;
  const freshness =
    preview.source !== "summary"
      ? null
      : preview.summaryStale
        ? "Stale"
        : preview.summaryUpdatedAtMs !== undefined
          ? `Summary \u00b7 ${formatAttentionTime(preview.summaryUpdatedAtMs, now ?? Date.now())}`
          : "Summary";
  return (
    <div
      data-testid="session-preview-line"
      data-preview-source={preview.source}
      data-summary-stale={preview.summaryStale ? "true" : undefined}
      title={freshness ? `${preview.text}\n${freshness}` : preview.text}
      className={cn("flex min-w-0 items-center gap-1 text-[11px] leading-4 text-muted-foreground", className)}
    >
      {preview.source === "lastAction" ? (
        <span
          data-testid="session-last-action-chip"
          className="max-w-full truncate rounded bg-muted px-1.5 py-px text-[10px] font-medium text-foreground/80"
        >
          {preview.text}
        </span>
      ) : (
        <>
          <span className="min-w-0 truncate">{preview.text}</span>
          {preview.summaryStale ? (
            <span data-testid="session-summary-stale" className="shrink-0 text-[10px] text-status-warning">
              Stale
            </span>
          ) : null}
        </>
      )}
    </div>
  );
}
