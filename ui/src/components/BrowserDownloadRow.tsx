import { AlertCircle, CheckCircle2, ExternalLink, Folder, Pause, Play, RotateCw, X, XCircle } from "lucide-react";
import type { DownloadRecord } from "../lib/browserTauri";
import type { PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { ErrorNote } from "./ui/ErrorNote";

function plainDownloadFailureLabel(failure: string | null | undefined): string {
  switch (failure) {
    case "diskFull":
      return tr("Disk full", "디스크 공간 부족");
    case "accessDenied":
      return tr("Folder not writable", "폴더에 쓸 수 없음");
    case "network":
      return tr("Network error", "네트워크 오류");
    case "server":
      return tr("Server refused", "서버에서 거부함");
    default:
      return tr("Failed", "실패");
  }
}

export function sanitizeDownloadFilename(raw: string): string {
  if (!raw || typeof raw !== "string") return "download";
  const base = raw.split(/[?#]/)[0] ?? "";
  const parts = base.split(/[/\\]/).filter(Boolean);
  const candidate = parts.pop() || "download";
  const sanitized = candidate
    .replace(/[\x00-\x1f\x7f]/g, "")
    .replace(/\.\.+/g, "")
    .replace(/[<>:"/\\|?*]/g, "_")
    .trim();
  const noLeadingDot = sanitized.replace(/^\.+/, "");
  return noLeadingDot.length > 0 ? noLeadingDot : "download";
}

export function extractDownloadName(filePath: string, url: string): string {
  if (filePath && filePath.trim()) {
    const fromPath = sanitizeDownloadFilename(filePath);
    if (fromPath !== "download") return fromPath;
  }
  return sanitizeDownloadFilename(url);
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export interface BrowserDownloadRowProps {
  record: DownloadRecord;
  /** The finished file is gone from disk. */
  missing?: boolean;
  actionError?: PlainError | string;
  onClearError?: (id: string) => void;
  onCancel: (id: string) => void;
  /** Pause (true) or resume (false). */
  onPause: (id: string, pause: boolean) => void;
  onOpen: (record: DownloadRecord) => void;
  onReveal: (record: DownloadRecord) => void;
  /** Without it the row has no dismiss button. */
  onDismiss?: (id: string) => void;
}

/** One download with its status, progress and the controls its engine supports: Pause/Resume
 * only with `canPause`, Cancel unless `canCancel` is false. */
export function BrowserDownloadRow({
  record: item,
  missing: isMissing = false,
  actionError,
  onClearError,
  onCancel,
  onPause,
  onOpen,
  onReveal,
  onDismiss,
}: BrowserDownloadRowProps) {
  const name = extractDownloadName(item.filePath, item.url);
  const percent =
    item.totalBytes && item.totalBytes > 0
      ? Math.min(100, Math.round((item.receivedBytes / item.totalBytes) * 100))
      : null;
  const isPaused = item.status === "paused";
  const isInProgress = item.status === "inProgress" || item.status === "pending" || isPaused;
  const canCancel = item.canCancel !== false;
  const isCompleted = item.status === "completed";
  const isFailed = item.status === "failed";
  const isCancelled = item.status === "cancelled";

  return (
    <div
      className="flex items-center gap-2 rounded border border-border/60 bg-background/80 px-2.5 py-1.5 text-[11px]"
      data-testid={`download-row-${item.id}`}
    >
      <div className="shrink-0">
        {isCompleted && !isMissing ? (
          <CheckCircle2 className="size-3.5 text-status-success" />
        ) : isMissing ? (
          <AlertCircle className="size-3.5 text-status-warning" />
        ) : isFailed ? (
          <XCircle className="size-3.5 text-destructive" />
        ) : isCancelled ? (
          <XCircle className="size-3.5 text-muted-foreground" />
        ) : isPaused ? (
          <Pause className="size-3.5 text-muted-foreground" />
        ) : (
          <RotateCw className="size-3.5 text-primary animate-spin" />
        )}
      </div>

      <div className="min-w-0 flex-1">
        <div className="flex items-center gap-1.5">
          <span className="font-medium truncate max-w-[220px]" title={item.filePath || item.url}>
            {name}
          </span>
          {isMissing ? (
            <span className="rounded bg-status-warning-container px-1 py-0.2 text-[10px] text-status-warning-on">
              Deleted on disk
            </span>
          ) : isFailed ? (
            <span
              className="rounded bg-destructive/10 px-1 py-0.2 text-[10px] text-destructive"
              data-testid={`download-failure-${item.id}`}
              data-failure={item.failure ?? undefined}
            >
              {plainDownloadFailureLabel(item.failure)}
            </span>
          ) : isCancelled ? (
            <span className="rounded bg-muted px-1 py-0.2 text-[10px] text-muted-foreground">Cancelled</span>
          ) : isPaused ? (
            <span className="rounded bg-muted px-1 py-0.2 text-[10px] text-muted-foreground">Paused</span>
          ) : null}
        </div>

        {isInProgress ? (
          <div className="mt-1 flex items-center gap-2">
            <div className="h-1 flex-1 rounded-full bg-secondary overflow-hidden">
              <div className="h-full bg-primary transition-all duration-200" style={{ width: `${percent ?? 100}%` }} />
            </div>
            <span className="shrink-0 text-[10px] text-muted-foreground">
              {percent !== null ? `${percent}%` : formatBytes(item.receivedBytes)}
            </span>
          </div>
        ) : null}

        {actionError ? (
          <div className="mt-0.5 flex items-start justify-between gap-2">
            <ErrorNote error={actionError} className="min-w-0 flex-1 text-[10px]" />
            {onClearError ? (
              <button
                type="button"
                aria-label={tr(`Dismiss error for ${name}`, `${name} 오류 닫기`)}
                onClick={() => onClearError(item.id)}
                className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                <X className="size-2.5" aria-hidden="true" />
              </button>
            ) : null}
          </div>
        ) : null}
      </div>

      <div className="flex items-center gap-1 shrink-0">
        {isInProgress && item.canPause ? (
          <button
            type="button"
            aria-label={isPaused ? "Resume download" : "Pause download"}
            onClick={() => onPause(item.id, !isPaused)}
            className="rounded border border-border p-1 hover:bg-accent text-muted-foreground hover:text-foreground"
          >
            {isPaused ? <Play className="size-3" /> : <Pause className="size-3" />}
          </button>
        ) : null}

        {isInProgress && canCancel ? (
          <button
            type="button"
            onClick={() => onCancel(item.id)}
            className="rounded border border-border px-1.5 py-0.5 text-[10px] hover:bg-destructive/10 hover:text-destructive"
          >
            Cancel
          </button>
        ) : null}

        {isCompleted && !isMissing ? (
          <button
            type="button"
            onClick={() => onOpen(item)}
            className="flex items-center gap-1 rounded border border-border px-1.5 py-0.5 text-[10px] hover:bg-accent"
          >
            <ExternalLink className="size-3" />
            Open
          </button>
        ) : null}

        {isCompleted && !isMissing ? (
          <button
            type="button"
            onClick={() => onReveal(item)}
            aria-label="Reveal in folder"
            className="rounded border border-border p-1 hover:bg-accent text-muted-foreground hover:text-foreground"
          >
            <Folder className="size-3" />
          </button>
        ) : null}

        {onDismiss ? (
          <button
            type="button"
            aria-label="Dismiss download"
            onClick={() => onDismiss(item.id)}
            className="rounded p-1 hover:bg-accent text-muted-foreground hover:text-foreground"
          >
            <X className="size-3" />
          </button>
        ) : null}
      </div>
    </div>
  );
}
