import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  extractBrowserErrorCode,
  onBrowserDownloadUpdated,
  revealDownloadedFile,
  type DownloadRecord,
  type DownloadStatus,
} from "../lib/browserTauri";
import { pauseBrowserDownload } from "../lib/browserSystem";
import { browserErrorText, describeBrowserError, logBrowserError } from "../lib/browserErrorText";
import { AlertCircle, Download, X } from "lucide-react";
import { BrowserDownloadRow } from "./BrowserDownloadRow";

export { extractDownloadName, formatBytes, sanitizeDownloadFilename } from "./BrowserDownloadRow";

export const MAX_RENDERED_DOWNLOADS = 10;

export type { DownloadRecord, DownloadStatus };

export interface BrowserDownloadsShelfProps {
  /** The pane's tab: the shelf lists only the downloads this tab started. */
  browserId: string;
  onClose?: () => void;
  className?: string;
  /**
   * Change signal from the owning pane. The download registry exposes no lifecycle event of its
   * own, so the pane forwards the app's existing `browser_download_requested` event and its own
   * post-save refresh here; the shelf never polls the registry on a fixed timer.
   */
  refreshToken?: number;
}

/** Merges a registry list into the rendered records by id. A record already rendered from a
 * newer `browser_download_updated` event wins over an older copy in the list, and records only
 * known from events are kept. */
export function mergeDownloadRecords(current: DownloadRecord[], incoming: DownloadRecord[]): DownloadRecord[] {
  const currentById = new Map(current.map((record) => [record.id, record]));
  const incomingIds = new Set(incoming.map((record) => record.id));
  const merged = incoming.map((record) => {
    const existing = currentById.get(record.id);
    return existing && existing.updatedAtMs > record.updatedAtMs ? existing : record;
  });
  return [...current.filter((record) => !incomingIds.has(record.id)), ...merged];
}

/**
 * A missing download target is reported by `cmd_open_file_path` as code `INVALID_PATH` carrying the
 * structured `details.reason = "missing"` marker that `prepare_launch` attaches
 * (src-tauri/src/ipc/file_link.rs). `INVALID_PATH` alone also covers malformed path tokens, so the
 * reason field is what separates "gone from disk" from every other rejection. Nothing here reads
 * the error message prose: the backend rejects with `{ code, message, details }`.
 */
export function isMissingFilePathError(error: unknown): boolean {
  if (extractBrowserErrorCode(error) !== "INVALID_PATH") return false;
  if (!error || typeof error !== "object") return false;
  const details = (error as { details?: unknown }).details;
  if (!details || typeof details !== "object") return false;
  return (details as { reason?: unknown }).reason === "missing";
}

/** The download registry's records, kept current from `browser_download_updated` events and
 * re-read whenever `refreshToken` changes. */
export function useBrowserDownloads(refreshToken = 0) {
  const [downloads, setDownloads] = useState<DownloadRecord[]>([]);
  const [loadErrorCode, setLoadErrorCode] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  // Overlapping list reads can resolve out of order; only the newest request may apply.
  const fetchSeqRef = useRef(0);
  const lastLoadErrorSeqRef = useRef(0);

  // A failed read must not look like an empty registry: the failure is kept and rendered as an
  // inline row, because "no downloads" and "the list could not be read" are different states.
  const fetchDownloads = useCallback(async () => {
    const seq = ++fetchSeqRef.current;
    try {
      const records = await invoke<DownloadRecord[]>("cmd_browser_download_list");
      if (seq !== fetchSeqRef.current) return;
      setDownloads((current) => mergeDownloadRecords(current, records));
      if (seq > lastLoadErrorSeqRef.current) setLoadErrorCode(null);
    } catch (error) {
      if (seq === fetchSeqRef.current) {
        lastLoadErrorSeqRef.current = seq;
        logBrowserError("downloads-list", error);
        setLoadErrorCode(extractBrowserErrorCode(error));
      }
    }
  }, []);

  // The download registry exposes no lifecycle event of its own, so the shelf reads it once when
  // it opens and again only when its owner signals a change (the app's existing
  // `browser_download_requested` event, or a finished save). `refreshToken` is that signal: the
  // ref records which signal the currently rendered data belongs to, so only the first read
  // toggles the loading placeholder and no fixed timer polls the registry.
  const loadedRefreshTokenRef = useRef<number | null>(null);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;

    void onBrowserDownloadUpdated((record) => {
      if (disposed) return;
      setDownloads((prev) => {
        const index = prev.findIndex((item) => item.id === record.id);
        if (index >= 0) {
          const next = [...prev];
          next[index] = record;
          return next;
        }
        return [record, ...prev];
      });
    })
      .then((cleanup) => {
        if (disposed) cleanup();
        else unlisten = cleanup;
      })
      .catch((error: unknown) => {
        if (!disposed) {
          const seq = ++fetchSeqRef.current;
          lastLoadErrorSeqRef.current = seq;
          logBrowserError("downloads-listener", error);
          setLoadErrorCode(extractBrowserErrorCode(error));
        }
      });

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    const isInitialLoad = loadedRefreshTokenRef.current === null;
    loadedRefreshTokenRef.current = refreshToken;
    if (isInitialLoad) setLoading(true);
    void fetchDownloads().finally(() => {
      if (isInitialLoad) setLoading(false);
    });
  }, [fetchDownloads, refreshToken]);

  const clearLoadError = useCallback(() => setLoadErrorCode(null), []);

  return { downloads, loadErrorCode, clearLoadError, loading };
}

/** Cancel, pause/resume, open and reveal for download rows, with each row's last error. */
export function useBrowserDownloadActions() {
  const [missingFileIds, setMissingFileIds] = useState<Set<string>>(() => new Set());
  const [actionErrors, setActionErrors] = useState<Record<string, { seq: number; message: string }>>({});
  const actionSeqRef = useRef<Record<string, number>>({});
  const lastSuccessSeqRef = useRef<Record<string, number>>({});

  const clearActionError = (id: string, seq?: number) => {
    setActionErrors((prev) => {
      const existing = prev[id];
      if (!existing) return prev;
      if (seq !== undefined && seq <= existing.seq) return prev;
      const next = { ...prev };
      delete next[id];
      return next;
    });
  };

  const setActionError = (id: string, seq: number, message: string) => {
    if (seq < (lastSuccessSeqRef.current[id] ?? 0)) return;
    setActionErrors((prev) => {
      const existing = prev[id];
      if (existing && seq < existing.seq) return prev;
      return { ...prev, [id]: { seq, message } };
    });
  };

  const handleCancel = async (id: string) => {
    const seq = (actionSeqRef.current[id] = (actionSeqRef.current[id] ?? 0) + 1);
    try {
      await invoke<boolean>("cmd_browser_download_cancel", { downloadId: id });
      lastSuccessSeqRef.current[id] = Math.max(lastSuccessSeqRef.current[id] ?? 0, seq);
      clearActionError(id, seq);
    } catch (error) {
      setActionError(id, seq, describeBrowserError(error, { context: "Cancel download" }));
    }
  };

  const handlePause = async (id: string, pause: boolean) => {
    const seq = (actionSeqRef.current[id] = (actionSeqRef.current[id] ?? 0) + 1);
    try {
      await pauseBrowserDownload(id, pause);
      lastSuccessSeqRef.current[id] = Math.max(lastSuccessSeqRef.current[id] ?? 0, seq);
      clearActionError(id, seq);
    } catch (error) {
      setActionError(id, seq, describeBrowserError(error, { context: pause ? "Pause download" : "Resume download" }));
    }
  };

  const handleOpen = async (record: DownloadRecord) => {
    if (missingFileIds.has(record.id)) return;
    const seq = (actionSeqRef.current[record.id] = (actionSeqRef.current[record.id] ?? 0) + 1);
    try {
      await invoke<boolean>("cmd_open_file_path", {
        path: record.filePath,
        editor: "system",
      });
      lastSuccessSeqRef.current[record.id] = Math.max(lastSuccessSeqRef.current[record.id] ?? 0, seq);
      clearActionError(record.id, seq);
    } catch (error) {
      if (isMissingFilePathError(error)) {
        setMissingFileIds((prev) => new Set(prev).add(record.id));
        logBrowserError("open-download", error);
        setActionError(record.id, seq, "File missing on disk");
      } else {
        setActionError(record.id, seq, describeBrowserError(error, { context: "Open download" }));
      }
    }
  };

  const handleReveal = async (record: DownloadRecord) => {
    const seq = (actionSeqRef.current[record.id] = (actionSeqRef.current[record.id] ?? 0) + 1);
    try {
      await revealDownloadedFile(record.filePath);
      lastSuccessSeqRef.current[record.id] = Math.max(lastSuccessSeqRef.current[record.id] ?? 0, seq);
      clearActionError(record.id, seq);
    } catch (error) {
      setActionError(record.id, seq, describeBrowserError(error, { context: "Reveal download" }));
    }
  };

  const flatActionErrors = useMemo(() => {
    const out: Record<string, string> = {};
    for (const [id, entry] of Object.entries(actionErrors)) out[id] = entry.message;
    return out;
  }, [actionErrors]);

  return { missingFileIds, actionErrors: flatActionErrors, clearActionError, handleCancel, handlePause, handleOpen, handleReveal };
}

export function BrowserDownloadsShelf({ browserId, onClose, className = "", refreshToken = 0 }: BrowserDownloadsShelfProps) {
  const { downloads, loadErrorCode, clearLoadError } = useBrowserDownloads(refreshToken);
  const { missingFileIds, actionErrors, clearActionError, handleCancel, handlePause, handleOpen, handleReveal } =
    useBrowserDownloadActions();
  const [dismissedIds, setDismissedIds] = useState<Set<string>>(() => new Set());

  const visibleDownloads = useMemo(() => {
    return downloads
      .filter((record) => record.browserId === browserId && !dismissedIds.has(record.id))
      .slice(0, MAX_RENDERED_DOWNLOADS);
  }, [downloads, dismissedIds, browserId]);

  const handleDismiss = (id: string) => {
    setDismissedIds((prev) => new Set(prev).add(id));
  };

  // A tab that started no download shows no shelf, not even while the list loads.
  if (visibleDownloads.length === 0 && !loadErrorCode) {
    return null;
  }

  return (
    <div
      className={`border-b border-border bg-popover text-popover-foreground px-3 py-2 text-xs shadow-sm ${className}`}
      data-testid="browser-downloads-shelf"
    >
      <div className="flex items-center justify-between pb-1.5 border-b border-border/50 mb-1.5">
        <div className="flex items-center gap-1.5 font-medium text-[11px] text-muted-foreground uppercase tracking-wider">
          <Download className="size-3.5" />
          <span>Downloads ({visibleDownloads.length})</span>
        </div>
        {onClose ? (
          <button
            type="button"
            aria-label="Close downloads shelf"
            onClick={onClose}
            className="rounded p-0.5 hover:bg-accent text-muted-foreground hover:text-foreground"
          >
            <X className="size-3.5" />
          </button>
        ) : null}
      </div>

      <div className="flex flex-col gap-1.5 max-h-48 overflow-y-auto">
        {loadErrorCode ? (
          <div
            role="alert"
            className="flex items-center gap-2 rounded border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-[11px] text-destructive"
            data-testid="downloads-load-error"
            data-error-code={loadErrorCode}
          >
            <AlertCircle className="size-3.5 shrink-0" />
            <span className="min-w-0 flex-1 truncate">
              Could not read the download list: {browserErrorText(loadErrorCode)}
            </span>
            <button
              type="button"
              aria-label="Dismiss"
              onClick={clearLoadError}
              className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <X className="size-3" aria-hidden="true" />
            </button>
          </div>
        ) : null}

        {visibleDownloads.map((item) => (
          <div key={item.id} className="flex flex-col gap-1">
            <BrowserDownloadRow
              record={item}
              missing={missingFileIds.has(item.id)}
              actionError={actionErrors[item.id]}
              onCancel={(id) => void handleCancel(id)}
              onPause={(id, pause) => void handlePause(id, pause)}
              onOpen={(record) => void handleOpen(record)}
              onReveal={(record) => void handleReveal(record)}
              onDismiss={handleDismiss}
            />
            {actionErrors[item.id] ? (
              <div className="flex justify-end px-1">
                <button
                  type="button"
                  aria-label={`Dismiss error for ${item.filePath.split(/[\\/]/).pop() || item.url}`}
                  onClick={() => clearActionError(item.id)}
                  className="text-[10px] text-muted-foreground underline hover:text-foreground"
                >
                  Dismiss error
                </button>
              </div>
            ) : null}
          </div>
        ))}
      </div>
    </div>
  );
}
