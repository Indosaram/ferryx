// The phone's read-only file viewer: a chat or terminal file link opens one file of the session's
// worktree, read through POST /api/v1/workspace/worktree-file-read, scrolled to the linked line.
// It shows a single file only; there is no tree and no editing.
import { Check, ChevronDown, ChevronUp, Code2, Copy, Eye, List, RotateCw, Search, X } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { copyTextToClipboard } from "../lib/clipboard";
import { cn } from "../lib/cn";
import { findPreviewMatches, splitPreviewLines } from "../lib/previewMarkdown";
import { useLineWindow } from "../lib/useLineWindow";
import { extractMarkdownHeadingIndex } from "../lib/markdownToc";
import { resolveMarkdownDocumentPath } from "../lib/markdownDocLink";
import type { FilePreviewKind, FilePreviewPayload } from "../lib/filePreviewTypes";
import {
  DocumentImage,
  DocumentLink,
  documentHeadings,
  keepDocumentUrl,
  scrollToAnchor,
  useAssetLoader,
} from "../components/preview/documentAssets";
import {
  readWholeFile,
  remoteAssetReader,
  errorCode,
  type FileRead,
  type FileReadResponse,
  type FileReadSend,
  type FileReadSendOptions,
} from "./remoteFileRead";
import { FilePreviewAudio } from "../components/FilePreviewAudio";
import { FilePreviewCsv } from "../components/FilePreviewCsv";
import { FilePreviewHtml } from "../components/FilePreviewHtml";
import { FilePreviewImage } from "../components/FilePreviewImage";
import { FilePreviewNotebook } from "../components/FilePreviewNotebook";
import { FilePreviewPdf } from "../components/FilePreviewPdf";
import { FilePreviewVideo } from "../components/FilePreviewVideo";
import { MarkdownDocument } from "../components/markdown/MarkdownDocument";
import {
  highlighterLanguageOf,
  highlightLinesSync,
  isCodeBlockTooLarge,
  isHighlightLoaded,
  languageForPathSync,
  loadHighlight,
} from "./chat/messages/codeHighlight";
import { MobileSheet } from "./chat/MobileSheet";
import { useEdgeSwipeBack } from "./home/useEdgeSwipeBack";
import { userFacingCode, userFacingError } from "./userFacingError";

export const WORKTREE_FILE_READ_ROUTE = "/api/v1/workspace/worktree-file-read";

/** Remote text files above this line count mount only the visible window plus overscan. */
export const REMOTE_FILE_WINDOW_THRESHOLD = 500;
const REMOTE_LINE_HEIGHT = 19;
const REMOTE_ASYNC_HIGHLIGHT_LINE_THRESHOLD = 600;
const REMOTE_ASYNC_HIGHLIGHT_BYTE_THRESHOLD = 32 * 1024;
const REMOTE_INITIAL_HIGHLIGHT_WINDOW = 160;

const MAX_LINE_U32 = 0xffff_ffff;
const COPY_FEEDBACK_MS = 2_000;

/** A chat or terminal file link to open: the path as written, read under that session or worktree root. */
export type FileViewerTarget =
  | {
      readonly sessionId: string;
      readonly worktreeId?: undefined;
      readonly path: string;
      readonly line?: number;
      readonly machineId?: string | null;
      /** The chat's agent, so the computer can read that session's transcript. */
      readonly registryId?: string;
    }
  | {
      readonly sessionId?: undefined;
      readonly worktreeId: string;
      readonly path: string;
      readonly line?: number;
      readonly machineId?: string | null;
      readonly registryId?: undefined;
    };

export type { FileReadResponse, FileReadSend, FileReadSendOptions };

/** A read file, with the Blob URL of a binary kind; the sheet revokes it. */
type ViewerFile = FileRead & { readonly mediaUrl: string | null };

type ViewState =
  | { readonly kind: "loading"; readonly progress?: number }
  | { readonly kind: "ready"; readonly file: ViewerFile }
  | { readonly kind: "error"; readonly code: string | null; readonly message: string; readonly retryable: boolean };

export const FILE_READ_ERROR_COPY: Readonly<Record<string, string>> = {
  FILE_OUTSIDE_WORKTREE: "This file is outside the worktree, so it can't be opened from the phone.",
  FILE_NOT_SHOWN_IN_SESSION: "This file is outside the worktree and wasn't shown in this session's chat or terminal output.",
  FILE_NOT_FOUND: "This file doesn't exist in the worktree anymore.",
  FILE_BINARY: "This is a binary file, so there is no text to show.",
  FILE_TOO_LARGE: "This file is too large to show on the phone. Images open up to 32 MB, audio, video and PDF up to 8 MB, text up to 2 MB.",
  FILE_CHANGED: "This file changed while it was being loaded.",
  PAYLOAD_TOO_LARGE: "This file is too large to show on the phone.",
  UNSUPPORTED_REMOTE_FILE: "This session runs on another machine, so its files can't be opened from the phone.",
  SESSION_NOT_FOUND: "That session has closed, so its files can't be opened.",
  WORKTREE_NOT_FOUND: "That worktree no longer exists.",
  PERMISSION_DENIED: "Your computer doesn't allow reading this file.",
  INVALID_REQUEST: "That link doesn't name a file that can be opened.",
  E2E_CHANNEL_REQUIRED: "Opening files over a relay requires an encrypted connection. Sign in with your Ferryx account.",
  REPAIR_REQUIRED: "Opening files over a relay requires an encrypted connection. Sign in with your Ferryx account.",
};

const UNREACHABLE_COPY = "Couldn't reach that computer. Check that Ferryx is running on it.";
const RELAY_E2E_FORBIDDEN_COPY = "Opening files over a relay requires an encrypted connection, or that computer's Ferryx needs an update.";

const RETRYABLE_ERROR_CODES = new Set([
  "FILE_CHANGED",
  "TIMEOUT",
  "REQUEST_TIMEOUT",
  "RELAY_TIMEOUT",
  "RELAY_UNREACHABLE",
  "NETWORK",
  "STREAM_CLOSED",
  "SOCKET_CLOSED",
  "TUNNEL_CLOSED",
  "MACHINE_SERVICE_UNAVAILABLE",
  "MACHINE_OFFLINE",
  "HOST_UNAVAILABLE",
  "CAPACITY_EXCEEDED",
  "RATE_LIMITED",
]);

function isAbortError(reason: unknown): boolean {
  if (reason instanceof DOMException && reason.name === "AbortError") return true;
  if (typeof reason !== "object" || reason === null) return false;
  const record = reason as { name?: unknown; code?: unknown };
  return record.name === "AbortError" || record.code === "HTTP_ABORTED";
}

function isRetryableFailure(status: number, code: string | null): boolean {
  if (code !== null && RETRYABLE_ERROR_CODES.has(code)) return true;
  if (code !== null && code in FILE_READ_ERROR_COPY) return false;
  return status === 408 || status === 429 || status >= 500;
}

function isMarkdownPath(path: string, language: string | null): boolean {
  const lower = path.toLowerCase();
  return language === "markdown" || lower.endsWith(".md") || lower.endsWith(".markdown");
}

function isHtmlPath(path: string, language: string | null): boolean {
  const lower = path.toLowerCase();
  return language === "html" || lower.endsWith(".html") || lower.endsWith(".htm") || lower.endsWith(".xhtml");
}

function isCsvPath(path: string): boolean {
  const lower = path.toLowerCase();
  return lower.endsWith(".csv") || lower.endsWith(".tsv");
}

function isNotebookPath(path: string): boolean {
  return path.toLowerCase().endsWith(".ipynb");
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

/** The request fields that name the session or worktree and the file. */
function documentRequest(target: FileViewerTarget) {
  return target.sessionId !== undefined
    ? {
        sessionId: target.sessionId,
        path: target.path,
        ...(target.registryId ? { registryId: target.registryId } : {}),
      }
    : { worktreeId: target.worktreeId, path: target.path };
}

/** A document link as a path the host can read: relative ones start from the document's folder. */
function linkedDocumentPath(documentPath: string, reference: string): string {
  let path = reference.split(/[?#]/)[0]!.replace(/^file:\/\/(localhost)?/i, "");
  if (/^(?:[^%]|%[0-9a-f]{2})*$/i.test(path)) path = decodeURIComponent(path);
  return /^(?:[\\/]|[a-z]:|~)/i.test(path) ? path : resolveMarkdownDocumentPath(documentPath, path);
}

function openExternal(url: string): void {
  window.open(url, "_blank", "noopener,noreferrer");
}

function revokeAfterPaint(url: string): void {
  requestAnimationFrame(() => requestAnimationFrame(() => URL.revokeObjectURL(url)));
}

function downloadFile(url: string, name: string): void {
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = name;
  anchor.click();
}

function validRequestLine(line: number | undefined): number | undefined {
  return typeof line === "number" && Number.isSafeInteger(line) && line > 0 && line <= MAX_LINE_U32
    ? line
    : undefined;
}

/** Display lines: a trailing line break ends the last line, it does not open an empty one. */
function documentLines(text: string): string[] {
  if (text.length === 0) return [];
  const lines = splitPreviewLines(text);
  if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
  return lines;
}

type HighlightedFileState = {
  readonly full: readonly string[] | null;
  readonly partialStart: number;
  readonly partial: readonly string[] | null;
  readonly hasHighlight: boolean;
};

const EMPTY_HIGHLIGHT_STATE: HighlightedFileState = {
  full: null,
  partialStart: 0,
  partial: null,
  hasHighlight: false,
};

function useHighlightedLines(
  file: ViewerFile | null,
  lines: readonly string[],
  focusLine: number | null,
): HighlightedFileState {
  const [loaded, setLoaded] = useState(isHighlightLoaded);
  const tooLarge = file !== null && isCodeBlockTooLarge(file.text);
  useEffect(() => {
    if (!file || tooLarge || loaded) return;
    let alive = true;
    void loadHighlight().then((module) => {
      if (alive && module) setLoaded(true);
    });
    return () => {
      alive = false;
    };
  }, [file, tooLarge, loaded]);

  const lang = useMemo(() => {
    if (!file || tooLarge || !loaded || lines.length === 0) return null;
    return (file.language && highlighterLanguageOf(file.language)) || languageForPathSync(file.relPath);
  }, [file, tooLarge, loaded, lines.length]);

  const shouldDeferFull =
    file !== null &&
    lang !== null &&
    (lines.length > REMOTE_ASYNC_HIGHLIGHT_LINE_THRESHOLD || file.text.length > REMOTE_ASYNC_HIGHLIGHT_BYTE_THRESHOLD);

  const deferredFocusIndex = shouldDeferFull && focusLine !== null ? Math.max(0, focusLine - 1) : 0;

  const syncState = useMemo<{
    readonly full: readonly string[] | null;
    readonly partialStart: number;
    readonly partial: readonly string[] | null;
  }>(() => {
    if (!file || !lang) return { full: null, partialStart: 0, partial: null };
    if (!shouldDeferFull) {
      const { lines: highlighted } = highlightLinesSync(file.text, lang);
      return { full: highlighted ? highlighted.slice(0, lines.length) : null, partialStart: 0, partial: null };
    }
    const partialStart = Math.max(0, deferredFocusIndex - 60);
    const partialEnd = Math.min(lines.length, partialStart + REMOTE_INITIAL_HIGHLIGHT_WINDOW);
    const sliceText = lines.slice(partialStart, partialEnd).join("\n");
    const { lines: highlighted } = highlightLinesSync(sliceText, lang);
    return {
      full: null,
      partialStart,
      partial: highlighted ? highlighted.slice(0, partialEnd - partialStart) : null,
    };
  }, [file, lang, lines, shouldDeferFull, deferredFocusIndex]);

  const [asyncFull, setAsyncFull] = useState<{
    readonly file: ViewerFile;
    readonly lang: string;
    readonly lines: readonly string[] | null;
  } | null>(null);

  useEffect(() => {
    if (!shouldDeferFull || !file || !lang) return;
    let cancelled = false;
    const timer = setTimeout(() => {
      if (cancelled) return;
      const { lines: highlighted } = highlightLinesSync(file.text, lang);
      if (!cancelled) {
        setAsyncFull({
          file,
          lang,
          lines: highlighted ? highlighted.slice(0, lines.length) : null,
        });
      }
    }, 0);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [shouldDeferFull, file, lang, lines.length]);

  const full =
    syncState.full ??
    (asyncFull && asyncFull.file === file && asyncFull.lang === lang ? asyncFull.lines : null);

  if (!full && !syncState.partial) return EMPTY_HIGHLIGHT_STATE;
  return {
    full,
    partialStart: syncState.partialStart,
    partial: syncState.partial,
    hasHighlight: true,
  };
}

function FileLines({ file, focusLine }: { file: ViewerFile; focusLine: number | null }) {
  const lines = useMemo(() => documentLines(file.text), [file.text]);
  const highlighted = useHighlightedLines(file, lines, focusLine);
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const emptyRef = useRef<HTMLParagraphElement | null>(null);
  const targetRef = useRef<HTMLDivElement | null>(null);
  const gutter = `calc(${String(Math.max(lines.length, 1)).length}ch + 1.25rem)`;

  const lineWindow = useLineWindow({
    count: lines.length,
    enabled: lines.length > REMOTE_FILE_WINDOW_THRESHOLD,
    estimatedRowHeight: REMOTE_LINE_HEIGHT,
    contentKey: `${file.relPath}:${file.text.length}`,
  });
  const { scrollRef: setWindowScroller, scrollToIndex, active: windowed, start: windowStart, end: windowEnd } = lineWindow;
  const setScrollerElement = useCallback(
    (element: HTMLDivElement | null) => {
      scrollerRef.current = element;
      const verticalScroller =
        element?.closest<HTMLElement>('[data-testid="file-viewer-sheet-body"]') ?? element;
      setWindowScroller(verticalScroller);
    },
    [setWindowScroller],
  );

  const pendingFocusRef = useRef<{ index: number; attempted: boolean } | null>(null);
  useLayoutEffect(() => {
    const scroller = scrollerRef.current;
    if (scroller) scroller.scrollLeft = 0;
    if (focusLine !== null) {
      pendingFocusRef.current = { index: Math.max(0, Math.min(lines.length - 1, focusLine - 1)), attempted: false };
    } else {
      pendingFocusRef.current = null;
      const sheetBody = (scroller ?? emptyRef.current)?.closest('[data-testid="file-viewer-sheet-body"]');
      if (sheetBody instanceof HTMLElement) sheetBody.scrollTop = 0;
    }
  }, [file, focusLine, lines.length]);

  // Jump once per opened file/focusLine, before the first paint (retrying once if the window
  // needs to seek to mount the target row).
  useLayoutEffect(() => {
    const pending = pendingFocusRef.current;
    if (!pending) return;
    if (targetRef.current) {
      targetRef.current.scrollIntoView({ block: "center", inline: "nearest" });
      pendingFocusRef.current = null;
    } else if (windowed && !pending.attempted) {
      pending.attempted = scrollToIndex(pending.index, "center");
    } else {
      pendingFocusRef.current = null;
    }
  }, [file, focusLine, windowed, windowStart, windowEnd, scrollToIndex]);

  if (lines.length === 0) {
    return (
      <p
        ref={emptyRef}
        role="status"
        data-testid="file-viewer-empty"
        className="px-4 py-6 text-sm text-chat-foreground-secondary"
      >
        This file is empty.
      </p>
    );
  }

  return (
    <div
      ref={setScrollerElement}
      role="region"
      aria-label={`Contents of ${file.relPath}`}
      data-testid="file-viewer-code"
      data-highlighted={highlighted.hasHighlight ? "true" : "false"}
      data-windowed={windowed ? "true" : undefined}
      className="overflow-x-auto scrollbar-sleek"
    >
      <div
        ref={lineWindow.listRef}
        className={cn("min-w-full w-max py-1 font-mono text-[13px] leading-[19px] text-chat-foreground", highlighted.hasHighlight && "hljs")}
      >
        {lineWindow.padTop > 0 ? (
          <div aria-hidden="true" data-testid="file-viewer-window-spacer-top" style={{ height: lineWindow.padTop }} />
        ) : null}
        {lines.slice(windowStart, windowEnd).map((text, offset) => {
          const index = windowStart + offset;
          const number = index + 1;
          const current = number === focusLine;
          const html = highlighted.full
            ? highlighted.full[index]
            : highlighted.partial &&
                index >= highlighted.partialStart &&
                index < highlighted.partialStart + highlighted.partial.length
              ? highlighted.partial[index - highlighted.partialStart]
              : undefined;
          return (
            <div
              key={index}
              ref={current ? targetRef : undefined}
              data-line={number}
              data-line-window-row=""
              aria-current={current ? "location" : undefined}
              data-testid={current ? "file-viewer-current-line" : undefined}
              className={cn(
                "flex",
                current ? "bg-chat-primary/15" : "[contain-intrinsic-block-size:auto_19px] [content-visibility:auto]",
              )}
            >
              <span
                aria-hidden="true"
                style={{ width: gutter }}
                className="sticky left-0 shrink-0 select-none bg-chat-surface text-right tabular-nums"
              >
                <span
                  className={cn(
                    "block h-full pr-3 pl-2",
                    current ? "bg-chat-primary/15 text-chat-foreground" : "text-chat-foreground-tertiary",
                  )}
                >
                  {number}
                </span>
              </span>
              {html !== undefined ? (
                <span className="whitespace-pre pr-4" dangerouslySetInnerHTML={{ __html: html }} />
              ) : (
                <span className="whitespace-pre pr-4">{text.length > 0 ? text : " "}</span>
              )}
            </div>
          );
        })}
        {lineWindow.padBottom > 0 ? (
          <div aria-hidden="true" data-testid="file-viewer-window-spacer-bottom" style={{ height: lineWindow.padBottom }} />
        ) : null}
      </div>
    </div>
  );
}

function viewerPayload(file: ViewerFile, kind: FilePreviewKind, byteLength: number): FilePreviewPayload {
  return {
    // Only an identity for the viewers' load tracking; no desktop capability exists here.
    handle: file.mediaUrl ?? file.relPath,
    displayName: baseName(file.relPath),
    kind,
    byteLength,
    encoding: null,
    mediaType: file.mediaType,
    mediaUrl: file.mediaUrl,
    text: kind === "html" ? file.text : null,
    lineCount: null,
    target: null,
    resolvedPath: null,
  };
}

function BinaryViewer({ file, generation, onReload }: { file: ViewerFile; generation: number; onReload: () => void }) {
  const [failure, setFailure] = useState<{ file: ViewerFile; message: string } | null>(null);
  const props = {
    payload: viewerPayload(file, file.kind as FilePreviewKind, file.size ?? file.bytes?.length ?? 0),
    generation,
    onReload,
    onExternalOpen: () => {
      if (file.mediaUrl) downloadFile(file.mediaUrl, baseName(file.relPath));
    },
    onFailure: (next: { message: string }) => setFailure({ file, message: next.message }),
  };
  return (
    <>
      {failure?.file === file ? (
        <p role="alert" data-testid="file-viewer-media-error" className="px-4 py-3 text-sm">
          {failure.message}
        </p>
      ) : null}
      {file.kind === "image" ? (
        <FilePreviewImage {...props} />
      ) : file.kind === "audio" ? (
        <FilePreviewAudio {...props} />
      ) : file.kind === "video" ? (
        <FilePreviewVideo {...props} />
      ) : (
        <FilePreviewPdf {...props} />
      )}
    </>
  );
}

export type RemoteFileViewerSheetProps = {
  readonly target: FileViewerTarget | null;
  readonly send: FileReadSend;
  readonly onClose: () => void;
  /** Opens a file a document links to, under the same session or worktree. */
  readonly onOpenFile?: (path: string) => void;
  /** Install the left-edge back swipe (only where the app owns that edge). */
  readonly edgeSwipe: boolean;
};

type SettledView = {
  readonly target: FileViewerTarget | null;
  readonly openCycle: number;
  readonly attempt: number;
  readonly view: ViewState;
};

type OpenSnapshot = {
  readonly view: ViewState;
  readonly path: string;
  readonly line: number | null;
};

export function RemoteFileViewerSheet({ target, send, onClose, onOpenFile, edgeSwipe }: RemoteFileViewerSheetProps) {
  const [prevTarget, setPrevTarget] = useState<FileViewerTarget | null>(target);
  const [openCycle, setOpenCycle] = useState(() => (target ? 1 : 0));
  const [attempt, setAttempt] = useState(0);
  const [settled, setSettled] = useState<SettledView>({ target: null, openCycle: 0, attempt: 0, view: { kind: "loading" } });
  const [copied, setCopied] = useState(false);
  const [sourceMode, setSourceMode] = useState(false);
  const [tocOpen, setTocOpen] = useState(false);
  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState("");
  if (target !== prevTarget) {
    setPrevTarget(target);
    setCopied(false);
    setSourceMode(Boolean(validRequestLine(target?.line)));
    setTocOpen(false);
    setFindOpen(false);
    setFindQuery("");
    if (target !== null) {
      setOpenCycle((cycle) => cycle + 1);
      setAttempt(0);
    }
  }
  const sendRef = useRef(send);
  sendRef.current = send;
  const targetRef = useRef(target);
  targetRef.current = target;
  const lastOpenTargetRef = useRef(target);
  if (target !== null) lastOpenTargetRef.current = target;
  const lastOpenRef = useRef<OpenSnapshot>({ view: { kind: "loading" }, path: "", line: null });
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const open = target !== null;

  // Back (Android, the browser) and the edge swipe close the sheet, never the session under it.
  const edgeRef = useEdgeSwipeBack({ enabled: edgeSwipe && open, onBack: onClose, exitOnCommit: true });

  const clearCopyTimer = useCallback(() => {
    if (copyTimerRef.current !== null) {
      clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
  }, []);

  useEffect(() => clearCopyTimer, [clearCopyTimer]);

  useEffect(() => {
    clearCopyTimer();
    setCopied(false);
    if (!target) return;
    let alive = true;
    const controller = new AbortController();
    const line = validRequestLine(target.line);
    const request = {
      ...documentRequest(target),
      ...(line ? { line } : {}),
    };
    const currentCycle = openCycle;
    const currentAttempt = attempt;
    let mediaUrl: string | null = null;
    readWholeFile(sendRef.current, request, {
      signal: controller.signal,
      machineId: target.machineId,
      onProgress: (loaded, total) => {
        if (alive) {
          setSettled({
            target,
            openCycle: currentCycle,
            attempt: currentAttempt,
            view: { kind: "loading", progress: Math.floor((loaded / total) * 100) },
          });
        }
      },
    })
      .then((outcome) => {
        if (!alive) return;
        const response = outcome && !outcome.ok ? outcome.response : null;
        if (outcome && !outcome.ok && !response) {
          setSettled({
            target,
            openCycle: currentCycle,
            attempt: currentAttempt,
            view: { kind: "error", code: null, message: UNREACHABLE_COPY, retryable: true },
          });
          return;
        }
        if (!response) {
          if (outcome?.ok) {
            const { bytes, mediaType } = outcome.file;
            mediaUrl = bytes && mediaType
              ? URL.createObjectURL(new Blob([bytes as BlobPart], { type: mediaType }))
              : null;
            setSettled({
              target,
              openCycle: currentCycle,
              attempt: currentAttempt,
              view: { kind: "ready", file: { ...outcome.file, mediaUrl } },
            });
            return;
          }
          console.warn("Worktree file read returned an unreadable payload");
          setSettled({
            target,
            openCycle: currentCycle,
            attempt: currentAttempt,
            view: {
              kind: "error",
              code: null,
              message: userFacingError({ status: 200 }, { action: "open the file" }),
              retryable: true,
            },
          });
          return;
        }
        const code = errorCode(response.body);
        console.warn("Worktree file read refused", response.status, code);
        const bodylessRelay403 = response.status === 403 && code === null && response.body.trim().length === 0;
        setSettled({
          target,
          openCycle: currentCycle,
          attempt: currentAttempt,
          view: {
            kind: "error",
            code,
            message: bodylessRelay403
              ? RELAY_E2E_FORBIDDEN_COPY
              : (code && FILE_READ_ERROR_COPY[code]) ??
                userFacingError({ status: response.status, ...(code ? { code } : {}) }, { action: "open the file" }),
            retryable: !bodylessRelay403 && isRetryableFailure(response.status, code),
          },
        });
      })
      .catch((reason: unknown) => {
        if (!alive || isAbortError(reason)) return;
        console.warn("Worktree file read failed", reason);
        const reasonCode =
          typeof reason === "object" && reason !== null && typeof (reason as { code?: unknown }).code === "string"
            ? (reason as { code: string }).code
            : null;
        const mappedCode = userFacingCode(reason);
        const permanent =
          (reasonCode !== null && reasonCode in FILE_READ_ERROR_COPY) ||
          (mappedCode !== null && mappedCode in FILE_READ_ERROR_COPY);
        const retryable = !permanent && (
          reasonCode === null ||
          RETRYABLE_ERROR_CODES.has(reasonCode) ||
          (mappedCode !== null && RETRYABLE_ERROR_CODES.has(mappedCode))
        );
        setSettled({
          target,
          openCycle: currentCycle,
          attempt: currentAttempt,
          view: {
            kind: "error",
            code: reasonCode,
            message:
              (reasonCode && FILE_READ_ERROR_COPY[reasonCode]) ??
              userFacingError(reason, { action: "open the file" }),
            retryable,
          },
        });
      });
    return () => {
      alive = false;
      controller.abort();
      // The closing sheet still shows this file; the URL is released after its exit paint.
      if (mediaUrl) revokeAfterPaint(mediaUrl);
    };
  }, [target, openCycle, attempt, clearCopyTimer]);

  // While open for a new target (or retry / re-open), show loading synchronously on the very
  // first frame so a previous file or error never flashes. While closing (`target === null`),
  // freeze the last rendered open snapshot through MobileSheet's exit animation so closing
  // mid-load never reveals a previously settled file.
  let snapshot: OpenSnapshot;
  if (target !== null) {
    const activeView: ViewState =
      settled.target === target && settled.openCycle === openCycle && settled.attempt === attempt
        ? settled.view
        : { kind: "loading" };
    const activeFile = activeView.kind === "ready" ? activeView.file : null;
    snapshot = {
      view: activeView,
      path: activeFile?.relPath ?? target.path,
      line: activeFile ? activeFile.line : validRequestLine(target.line) ?? null,
    };
  } else {
    snapshot = lastOpenRef.current;
  }

  useLayoutEffect(() => {
    if (target !== null) {
      lastOpenRef.current = snapshot;
    }
  }, [target, snapshot]);

  const { view, path: shownPath, line: shownLine } = snapshot;
  const file = view.kind === "ready" ? view.file : null;
  const isMarkdown = file !== null && !file.kind && isMarkdownPath(file.relPath, file.language);
  const isHtml = file !== null && !file.kind && isHtmlPath(file.relPath, file.language);
  const isCsv = file !== null && !file.kind && isCsvPath(file.relPath);
  const isNotebook = file !== null && !file.kind && isNotebookPath(file.relPath);
  const headings = useMemo(
    () => (isMarkdown && file ? extractMarkdownHeadingIndex(file.text) : null),
    [isMarkdown, file],
  );
  const toc = headings?.headings ?? [];
  const matchLines = useMemo(() => {
    if (!file || file.kind) return [];
    const matches = findPreviewMatches(documentLines(file.text), findQuery);
    return Array.from(new Set(matches.map((match) => match.line + 1)));
  }, [file, findQuery]);
  const matchCount = useMemo(
    () => (file && !file.kind ? findPreviewMatches(documentLines(file.text), findQuery).length : 0),
    [file, findQuery],
  );
  // A match or a heading picked while reading; it outranks the linked line.
  const [jump, setJump] = useState<{ file: ViewerFile; line: number } | null>(null);
  const focusLine = file ? (jump?.file === file ? jump.line : file.line) : null;
  const jumpTo = (line: number) => {
    if (!file) return;
    setSourceMode(true);
    setJump({ file, line });
  };
  const findStep = (step: 1 | -1) => {
    if (matchLines.length === 0) return;
    const at = jump?.file === file ? matchLines.indexOf(jump.line) : -1;
    const next = at < 0 ? (step === 1 ? 0 : matchLines.length - 1) : (at + step + matchLines.length) % matchLines.length;
    jumpTo(matchLines[next]!);
  };

  const documentRef = useRef<HTMLDivElement | null>(null);
  const relPath = file && !file.kind ? file.relPath : null;
  const openTarget = target ?? lastOpenTargetRef.current;
  const readAsset = useMemo(
    () =>
      relPath && openTarget
        ? remoteAssetReader(
            (body, options) => sendRef.current(body, options),
            { ...documentRequest(openTarget), path: relPath },
            openTarget.machineId,
          )
        : null,
    [relPath, openTarget],
  );
  const assets = useAssetLoader(isMarkdown ? readAsset : null);
  const markdownComponents = useMemo(
    () => ({
      ...documentHeadings(headings?.slugByLine ?? new Map<number, string>()),
      img: ({ src, alt, width }: { src?: unknown; alt?: string; width?: number | string }) => (
        <DocumentImage src={typeof src === "string" ? src : ""} alt={alt ?? ""} width={width} loader={assets} />
      ),
      a: ({ href, children }: { href?: string; children?: ReactNode }) => (
        <DocumentLink
          href={href ?? ""}
          onFragment={(id) => scrollToAnchor(documentRef.current, id)}
          onOpenExternal={openExternal}
          onOpenDocument={(reference) => {
            if (relPath) onOpenFile?.(linkedDocumentPath(relPath, reference));
          }}
        >
          {children}
        </DocumentLink>
      ),
    }),
    [headings, assets, relPath, onOpenFile],
  );

  const copyPath = async () => {
    if (!shownPath) return;
    const requestedTarget = targetRef.current;
    const ok = await copyTextToClipboard(shownPath);
    if (targetRef.current !== requestedTarget) return;
    clearCopyTimer();
    setCopied(ok);
    if (ok) {
      copyTimerRef.current = setTimeout(() => {
        copyTimerRef.current = null;
        setCopied(false);
      }, COPY_FEEDBACK_MS);
    }
  };

  return (
    <MobileSheet
      open={open}
      onOpenChange={(next) => {
        if (!next) onClose();
      }}
      title={baseName(shownPath)}
      ariaLabel="File viewer"
      closeAriaLabel="Close file"
      testId="file-viewer-sheet"
      fullHeight
      bodyPadding={false}
      panelCallbackRef={edgeRef}
    >
      <div className="flex min-h-full flex-col">
        <div className="sticky top-0 z-10 flex items-center gap-2 border-b border-chat-border bg-chat-surface py-1 pl-4 pr-2">
          <p data-testid="file-viewer-path" className="min-w-0 flex-1 break-all font-mono text-[12px] leading-4 text-chat-foreground-secondary">
            {shownPath}
            {shownLine ? <span className="text-chat-foreground-tertiary">:{shownLine}</span> : null}
          </p>
          {isMarkdown || isHtml ? (
            <>
              <button
                type="button"
                data-testid="file-viewer-toggle-source"
                aria-label={sourceMode ? "Rendered view" : "Source view"}
                title={sourceMode ? "Rendered view" : "Source view"}
                onClick={() => setSourceMode((v) => !v)}
                className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                {sourceMode ? <Eye className="size-4" aria-hidden="true" /> : <Code2 className="size-4" aria-hidden="true" />}
              </button>
              {toc.length > 0 ? (
                <button
                  type="button"
                  data-testid="file-viewer-toc-toggle"
                  aria-label="Table of contents"
                  title="Table of contents"
                  onClick={() => setTocOpen((v) => !v)}
                  className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <List className="size-4" aria-hidden="true" />
                </button>
              ) : null}
            </>
          ) : null}
          {file && !file.kind ? (
            <button
              type="button"
              data-testid="file-viewer-find-toggle"
              aria-label="Find in file"
              title="Find in file"
              onClick={() => setFindOpen((v) => !v)}
              className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <Search className="size-4" aria-hidden="true" />
            </button>
          ) : null}
          <button
            type="button"
            data-testid="file-viewer-copy-path"
            aria-label={copied ? "Path copied" : "Copy path"}
            title={copied ? "Path copied" : "Copy path"}
            onClick={() => void copyPath()}
            className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            {copied ? <Check className="size-4" aria-hidden="true" /> : <Copy className="size-4" aria-hidden="true" />}
          </button>
        </div>
        {view.kind === "loading" ? (
          <p role="status" className="px-4 py-3 text-sm text-chat-foreground-secondary">
            Opening file…{view.progress !== undefined ? ` ${view.progress}%` : null}
          </p>
        ) : null}
        {view.kind === "error" ? (
          <div
            role="alert"
            data-testid="file-viewer-error"
            data-code={view.code ?? undefined}
            className="mx-3 my-3 flex flex-col items-start gap-2.5 rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground"
          >
            <p>{view.message}</p>
            {view.retryable ? (
              <button
                type="button"
                data-testid="file-viewer-retry"
                onClick={() => setAttempt((count) => count + 1)}
                className="inline-flex min-h-11 items-center gap-1.5 rounded-md border border-chat-border bg-chat-surface px-3 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <RotateCw className="size-3.5" aria-hidden="true" />
                Try again
              </button>
            ) : null}
          </div>
        ) : null}
        {findOpen && file && !file.kind ? (
          <div data-testid="file-viewer-find-bar" className="border-b border-chat-border bg-chat-surface px-3 py-2">
            <div className="flex items-center gap-2">
              <input
                type="search"
                value={findQuery}
                onChange={(e) => setFindQuery(e.target.value)}
                placeholder="Find in file…"
                aria-label="Find in file"
                className="min-h-11 flex-1 rounded-md border border-chat-border bg-chat-background px-2.5 text-sm text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              />
              <button
                type="button"
                aria-label="Previous match"
                onClick={() => findStep(-1)}
                className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary hover:bg-chat-surface-hover"
              >
                <ChevronUp className="size-4" aria-hidden="true" />
              </button>
              <button
                type="button"
                aria-label="Next match"
                onClick={() => findStep(1)}
                className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary hover:bg-chat-surface-hover"
              >
                <ChevronDown className="size-4" aria-hidden="true" />
              </button>
              <button
                type="button"
                aria-label="Close find"
                onClick={() => {
                  setFindOpen(false);
                  setFindQuery("");
                }}
                className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary hover:bg-chat-surface-hover"
              >
                <X className="size-4" aria-hidden="true" />
              </button>
            </div>
            {findQuery.trim() ? (
              <p className="mt-1 text-xs text-chat-foreground-secondary">
                {matchCount} {matchCount === 1 ? "match" : "matches"}
              </p>
            ) : null}
          </div>
        ) : null}
        {tocOpen && isMarkdown && toc.length > 0 ? (
          <nav
            aria-label="Table of contents"
            data-testid="file-viewer-toc"
            className="max-h-52 overflow-y-auto border-b border-chat-border bg-chat-surface px-3 py-2 text-sm"
          >
            {toc.map((entry, idx) => (
              <button
                type="button"
                key={`${entry.slug}-${idx}`}
                style={{ paddingLeft: `${(entry.level - 1) * 12}px` }}
                className="block min-h-11 w-full text-left text-chat-foreground-secondary"
                onClick={() => {
                  setTocOpen(false);
                  if (!sourceMode) {
                    scrollToAnchor(documentRef.current, entry.slug);
                    return;
                  }
                  const line = Array.from(headings!.slugByLine).find(([, slug]) => slug === entry.slug)?.[0];
                  if (line) jumpTo(line);
                }}
              >
                {entry.text}
              </button>
            ))}
          </nav>
        ) : null}
        {file ? (
          // The desktop viewers' controls are pointer sized; here they are touch targets.
          <div className={cn("flex min-h-0 flex-1 flex-col [&_button]:min-h-11 [&_button]:min-w-11", isHtml && !sourceMode && "[&>*]:flex-1")}>
            {file.kind ? (
              <BinaryViewer file={file} generation={openCycle} onReload={() => setAttempt((count) => count + 1)} />
            ) : isHtml && !sourceMode ? (
              <FilePreviewHtml
                payload={viewerPayload(file, "html", file.text.length)}
                generation={openCycle}
                onReload={() => setAttempt((count) => count + 1)}
                onExternalOpen={() => {}}
                onFailure={() => {}}
                sourceMode={false}
                onSourceModeChange={setSourceMode}
                readAsset={readAsset ?? undefined}
              />
            ) : isCsv && !findOpen && focusLine === null ? (
              <FilePreviewCsv text={file.text} displayName={baseName(file.relPath)} />
            ) : isNotebook && !findOpen && focusLine === null ? (
              // Its links would call the desktop's browser command, which the phone lacks.
              <div
                onClickCapture={(event) => {
                  const link = (event.target as Element).closest('[data-testid="notebook-link"]');
                  if (!link) return;
                  event.stopPropagation();
                  openExternal(link.getAttribute("title")!.replace(/^Open (.*) in your browser$/, "$1"));
                }}
              >
                <FilePreviewNotebook text={file.text} />
              </div>
            ) : isMarkdown && !sourceMode ? (
              <div ref={documentRef} data-testid="file-viewer-markdown" className="px-4 py-3">
                <MarkdownDocument
                  text={file.text}
                  variant="document"
                  components={markdownComponents}
                  urlTransform={keepDocumentUrl}
                />
              </div>
            ) : (
              <FileLines file={file} focusLine={focusLine} />
            )}
          </div>
        ) : null}
      </div>
    </MobileSheet>
  );
}
