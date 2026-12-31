import {
  ArrowDownToLine,
  ArrowUpToLine,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  ChevronUp,
  Copy,
  Radio,
  Search,
  WrapText,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";

import { SupervisorReconnecting } from "./supervisorPanel/SupervisorReconnecting";
import { ErrorNote } from "./ui/ErrorNote";
import { cn } from "../lib/cn";
import { copyTextToClipboard } from "../lib/clipboard";
import {
  formatPreviewBytes,
  readFilePreviewSlice,
  type FilePreviewSliceMode,
  type FilePreviewSliceResponse,
} from "../lib/filePreviewExtras";
import type { RemotePreviewOrigin } from "../lib/filePreviewTypes";
import { findPreviewMatches, splitPreviewLines } from "../lib/previewMarkdown";
import { isSupervisorConnectionFailure } from "../lib/supervisorConnection";
import { plainError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";

const SLICE_STEP_BYTES = 256 * 1024;
const FOLLOW_INTERVAL_MS = 2000;

export type FilePreviewLargeTextProps = {
  readonly path: string;
  readonly backendSessionId: string;
  readonly workspaceId: string | null;
  readonly remote?: RemotePreviewOrigin;
  readonly initialMode?: FilePreviewSliceMode;
  readonly visible?: boolean;
};

/**
 * Bounded slice viewer for text/log files exceeding the 2 MiB / 50,000-line inline preview cap.
 * Reads constant-memory Head / Tail / Prev / Next byte windows on both local and remote hosts,
 * with live Follow Tail refresh.
 */
export function FilePreviewLargeText({
  path,
  backendSessionId,
  workspaceId,
  remote,
  initialMode = "tail",
  visible = true,
}: FilePreviewLargeTextProps) {
  const [slice, setSlice] = useState<FilePreviewSliceResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<PlainError | null>(null);
  const [pollWarning, setPollWarning] = useState<PlainError | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  const [following, setFollowing] = useState(false);
  const [wordWrap, setWordWrap] = useState(true);
  const [query, setQuery] = useState("");
  const [activeMatchIdx, setActiveMatchIdx] = useState(0);
  const [copied, setCopied] = useState(false);

  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const seqRef = useRef(0);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const remoteWorkspaceId = remote?.workspaceId;
  const remotePath = remote?.path;
  const remoteSessionId = remote?.sessionId ?? null;
  const remoteCwd = remote?.cwd ?? null;

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  const loadSlice = useCallback(
    async (mode: FilePreviewSliceMode, offset?: number, silent = false) => {
      const seq = ++seqRef.current;
      if (!silent) {
        setLoading(true);
        setError(null);
      }
      try {
        const result = await readFilePreviewSlice({
          path,
          backendSessionId,
          workspaceId,
          remote:
            remoteWorkspaceId && remotePath
              ? {
                  workspaceId: remoteWorkspaceId,
                  path: remotePath,
                  sessionId: remoteSessionId,
                  cwd: remoteCwd,
                }
              : undefined,
          mode,
          offset: offset ?? null,
          maxBytes: SLICE_STEP_BYTES,
        });
        if (seq !== seqRef.current) return;
        setSlice(result);
        setError(null);
        setPollWarning(null);
        setReconnecting(false);
      } catch (err) {
        if (seq !== seqRef.current) return;
        if (silent) {
          if (isSupervisorConnectionFailure(err)) {
            setReconnecting(true);
            setPollWarning(null);
          } else {
            setReconnecting(false);
            setPollWarning(plainError(err, tr("Live refresh paused.", "실시간 새로 고침이 일시 중지되었습니다.")));
          }
        } else {
          setReconnecting(false);
          setError(plainError(err, tr("Couldn't load this part of the file.", "파일의 이 부분을 불러오지 못했습니다.")));
        }
      } finally {
        if (seq === seqRef.current) setLoading(false);
      }
    },
    [backendSessionId, path, remoteCwd, remotePath, remoteSessionId, remoteWorkspaceId, workspaceId],
  );

  useEffect(() => {
    void loadSlice(initialMode);
  }, [loadSlice, initialMode]);

  // Chained timeout prevents slow SSH reads (>2s) from overlapping and cancelling themselves.
  useEffect(() => {
    if (!following || !visible) return;
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const schedule = () => {
      timer = setTimeout(() => {
        void loadSlice("tail", undefined, true).finally(() => {
          if (alive) schedule();
        });
      }, FOLLOW_INTERVAL_MS);
    };
    schedule();
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
  }, [following, visible, loadSlice]);

  useEffect(() => {
    if (!following || !scrollerRef.current) return;
    scrollerRef.current.scrollTop = scrollerRef.current.scrollHeight;
  }, [following, slice?.text]);

  const lines = useMemo(() => (slice ? splitPreviewLines(slice.text) : []), [slice]);
  const matches = useMemo(() => findPreviewMatches(lines, query), [lines, query]);
  const activeMatch = matches.length === 0 ? -1 : Math.min(activeMatchIdx, matches.length - 1);

  useEffect(() => {
    setActiveMatchIdx(0);
  }, [query, slice?.byteOffset]);

  useEffect(() => {
    if (activeMatch < 0 || !scrollerRef.current) return;
    const target = scrollerRef.current.querySelector(`[data-testid="large-text-match-${activeMatch}"]`);
    if (target instanceof HTMLElement) target.scrollIntoView({ block: "center" });
  }, [activeMatch, matches]);

  const matchesByLine = useMemo(() => {
    const map = new Map<number, { start: number; end: number; flatIndex: number }[]>();
    matches.forEach((m, idx) => {
      const list = map.get(m.line);
      const item = { start: m.start, end: m.end, flatIndex: idx };
      if (list) list.push(item);
      else map.set(m.line, [item]);
    });
    return map;
  }, [matches]);

  const stepMatch = useCallback(
    (dir: 1 | -1) =>
      setActiveMatchIdx((cur) => {
        if (matches.length === 0) return cur;
        return (Math.min(cur, matches.length - 1) + dir + matches.length) % matches.length;
      }),
    [matches.length],
  );

  const handleCopy = useCallback(() => {
    if (!slice) return;
    void copyTextToClipboard(slice.text).then((ok) => {
      if (!ok) return;
      setCopied(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => setCopied(false), 1500);
    });
  }, [slice]);

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
      event.preventDefault();
      event.stopPropagation();
      searchRef.current?.focus();
      searchRef.current?.select();
    }
  }, []);

  return (
    <div
      data-testid="file-preview-large-text"
      onKeyDown={handleKeyDown}
      className="flex h-full min-h-0 w-full flex-col bg-card text-foreground"
    >
      <div className="flex h-9 shrink-0 items-center gap-1.5 overflow-x-auto border-b border-border px-2 text-[11px] text-muted-foreground">
        <div className="flex shrink-0 items-center gap-0.5">
          <button
            type="button"
            data-testid="large-text-head"
            title="Jump to start of file"
            disabled={loading || !slice?.hasMoreBefore}
            onClick={() => {
              setFollowing(false);
              void loadSlice("head");
            }}
            className="inline-flex h-6 items-center gap-1 rounded px-1.5 hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <ArrowUpToLine className="size-3" aria-hidden />
            Head
          </button>
          <button
            type="button"
            data-testid="large-text-prev"
            title="Previous 256 KB slice"
            disabled={loading || !slice?.hasMoreBefore}
            onClick={() => {
              if (!slice) return;
              setFollowing(false);
              void loadSlice("offset", Math.max(0, slice.byteOffset - SLICE_STEP_BYTES));
            }}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <ChevronLeft className="size-3.5" aria-hidden />
          </button>
          <button
            type="button"
            data-testid="large-text-next"
            title="Next 256 KB slice"
            disabled={loading || !slice?.hasMoreAfter}
            onClick={() => {
              if (!slice) return;
              setFollowing(false);
              void loadSlice("offset", slice.byteOffset + slice.byteLength);
            }}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <ChevronRight className="size-3.5" aria-hidden />
          </button>
          <button
            type="button"
            data-testid="large-text-tail"
            title="Jump to end of file"
            disabled={loading || !slice?.hasMoreAfter}
            onClick={() => void loadSlice("tail")}
            className="inline-flex h-6 items-center gap-1 rounded px-1.5 hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <ArrowDownToLine className="size-3" aria-hidden />
            Tail
          </button>
        </div>

        {slice ? (
          <span
            data-testid="large-text-range"
            className="whitespace-nowrap border-l border-border/60 pl-1.5 font-mono text-[11px] tabular-nums"
          >
            {formatPreviewBytes(slice.byteOffset)}–{formatPreviewBytes(slice.byteOffset + slice.byteLength)} /{" "}
            {formatPreviewBytes(slice.totalBytes)}
          </span>
        ) : null}

        <div className="ml-auto flex shrink-0 items-center gap-1">
          <label className="flex h-7 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
            <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
            <span className="sr-only">Search slice</span>
            <input
              ref={searchRef}
              type="search"
              data-testid="large-text-search"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.preventDefault();
                  if (query) setQuery("");
                  else event.currentTarget.blur();
                } else if (event.key === "Enter") {
                  event.preventDefault();
                  stepMatch(event.shiftKey ? -1 : 1);
                }
              }}
              placeholder="Search slice"
              className="h-6 w-28 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
            />
          </label>
          {query.trim() ? (
            <>
              <span className="whitespace-nowrap font-mono text-[11px] tabular-nums">
                {matches.length === 0 ? "0" : `${activeMatch + 1}/${matches.length}`}
              </span>
              <button
                type="button"
                aria-label="Previous slice match"
                disabled={matches.length === 0}
                onClick={() => stepMatch(-1)}
                className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
              >
                <ChevronUp className="size-3.5" aria-hidden />
              </button>
              <button
                type="button"
                aria-label="Next slice match"
                disabled={matches.length === 0}
                onClick={() => stepMatch(1)}
                className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
              >
                <ChevronDown className="size-3.5" aria-hidden />
              </button>
            </>
          ) : null}
          <button
            type="button"
            data-testid="large-text-follow"
            aria-pressed={following}
            onClick={() => {
              setFollowing((prev) => {
                const next = !prev;
                if (next) void loadSlice("tail", undefined, true);
                return next;
              });
            }}
            className={cn(
              "inline-flex h-7 items-center gap-1 rounded-md px-2 text-[11px] hover:bg-accent hover:text-foreground",
              following && "bg-accent text-foreground",
            )}
          >
            <Radio className={cn("size-3.5", following && "text-status-working animate-pulse")} aria-hidden />
            Follow
          </button>
          <button
            type="button"
            aria-label="Toggle word wrap"
            aria-pressed={wordWrap}
            onClick={() => setWordWrap((v) => !v)}
            className={cn(
              "inline-flex size-7 items-center justify-center rounded-md hover:bg-accent hover:text-foreground",
              wordWrap && "bg-accent text-foreground",
            )}
          >
            <WrapText className="size-3.5" aria-hidden />
          </button>
          <button
            type="button"
            onClick={handleCopy}
            className="inline-flex h-7 items-center gap-1 rounded-md px-2 text-[11px] hover:bg-accent hover:text-foreground"
          >
            <Copy className="size-3.5" aria-hidden />
            {copied ? "Copied" : "Copy"}
          </button>
        </div>
      </div>

      {reconnecting && following && slice ? (
        <div className="border-b border-border bg-muted/30 px-3 py-1">
          <SupervisorReconnecting />
        </div>
      ) : pollWarning && slice ? (
        <ErrorNote
          error={pollWarning}
          className="border-b border-amber-500/20 bg-amber-500/10 px-3 py-1 text-[11px] text-amber-200"
        />
      ) : null}

      {error ? (
        <ErrorNote error={error} className="p-4 text-xs" />
      ) : loading && !slice ? (
        <div className="flex flex-1 items-center justify-center text-xs text-muted-foreground">
          Loading file slice…
        </div>
      ) : (
        <div
          ref={scrollerRef}
          role="document"
          aria-readonly="true"
          className="selectable min-h-0 flex-1 overflow-auto px-3 py-2 font-mono text-[12px] leading-5"
        >
          {lines.map((line, index) => {
            const hits = matchesByLine.get(index);
            return (
              <div
                key={index}
                className={cn(
                  "flex items-start gap-3",
                  wordWrap ? "whitespace-pre-wrap break-words" : "whitespace-pre",
                )}
              >
                <span aria-hidden className="w-10 shrink-0 select-none text-right text-muted-foreground/60 tabular-nums">
                  {index + 1}
                </span>
                <span className="min-w-0 flex-1">
                  {hits
                    ? (() => {
                        const parts = [];
                        let cursor = 0;
                        for (const hit of hits) {
                          if (hit.start > cursor) parts.push(<span key={`t${cursor}`}>{line.slice(cursor, hit.start)}</span>);
                          parts.push(
                            <mark
                              key={`m${hit.flatIndex}`}
                              data-testid={`large-text-match-${hit.flatIndex}`}
                              className={cn(
                                "rounded-sm",
                                hit.flatIndex === activeMatch
                                  ? "bg-status-warning text-background"
                                  : "bg-status-warning/30 text-foreground",
                              )}
                            >
                              {line.slice(hit.start, hit.end)}
                            </mark>,
                          );
                          cursor = hit.end;
                        }
                        if (cursor < line.length) parts.push(<span key={`t${cursor}`}>{line.slice(cursor)}</span>);
                        return parts;
                      })()
                    : line || " "}
                </span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
