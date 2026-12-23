// The phone's read-only file viewer: a chat or terminal file link opens one file of the session's
// worktree, read through POST /api/v1/workspace/worktree-file-read, scrolled to the linked line.
// It shows a single file only; there is no tree and no editing.
import { Check, Copy, RotateCw } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import { copyTextToClipboard } from "../lib/clipboard";
import { cn } from "../lib/cn";
import { splitPreviewLines } from "../lib/previewMarkdown";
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
    }
  | {
      readonly sessionId?: undefined;
      readonly worktreeId: string;
      readonly path: string;
      readonly line?: number;
      readonly machineId?: string | null;
    };

export type FileReadResponse = { readonly status: number; readonly body: string };

export type FileReadSendOptions = {
  readonly signal?: AbortSignal;
  readonly machineId?: string | null;
};

/** One POST to the file-read route of the computer the session runs on; null when unreachable. */
export type FileReadSend = (body: string, options?: FileReadSendOptions) => Promise<FileReadResponse | null>;

type FileRead = {
  readonly relPath: string;
  readonly text: string;
  readonly language: string | null;
  readonly line: number | null;
};

type ViewState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly file: FileRead }
  | { readonly kind: "error"; readonly code: string | null; readonly message: string; readonly retryable: boolean };

export const FILE_READ_ERROR_COPY: Readonly<Record<string, string>> = {
  FILE_OUTSIDE_WORKTREE: "This file is outside the worktree, so it can't be opened from the phone.",
  FILE_NOT_FOUND: "This file doesn't exist in the worktree anymore.",
  FILE_BINARY: "This is a binary file, so there is no text to show.",
  FILE_TOO_LARGE: "This file is too large to show on the phone.",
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

function errorCode(body: string): string | null {
  try {
    const parsed = JSON.parse(body) as { error?: { code?: unknown }; code?: unknown } | null;
    const code = parsed?.error?.code ?? parsed?.code;
    return typeof code === "string" && code ? code : null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function isRetryableFailure(status: number, code: string | null): boolean {
  if (code !== null && RETRYABLE_ERROR_CODES.has(code)) return true;
  if (code !== null && code in FILE_READ_ERROR_COPY) return false;
  return status === 408 || status === 429 || status >= 500;
}

function parseFile(body: string): FileRead | null {
  try {
    const value = JSON.parse(body) as Record<string, unknown> | null;
    if (!value || typeof value.relPath !== "string" || typeof value.text !== "string") return null;
    return {
      relPath: value.relPath,
      text: value.text,
      language: typeof value.language === "string" ? value.language : null,
      line: typeof value.line === "number" && value.line > 0 ? value.line : null,
    };
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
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

function useHighlightedLines(file: FileRead | null, lineCount: number): readonly string[] | null {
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

  return useMemo(() => {
    if (!file || tooLarge || !loaded || lineCount === 0) return null;
    const lang = (file.language && highlighterLanguageOf(file.language)) || languageForPathSync(file.relPath);
    if (!lang) return null;
    const { lines } = highlightLinesSync(file.text, lang);
    return lines ? lines.slice(0, lineCount) : null;
  }, [file, tooLarge, loaded, lineCount]);
}

function FileLines({ file }: { file: FileRead }) {
  const lines = useMemo(() => documentLines(file.text), [file.text]);
  const highlighted = useHighlightedLines(file, lines.length);
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const emptyRef = useRef<HTMLParagraphElement | null>(null);
  const targetRef = useRef<HTMLDivElement | null>(null);
  const gutter = `calc(${String(Math.max(lines.length, 1)).length}ch + 1.25rem)`;

  // Jump once per opened file, before the first paint; reset horizontal/vertical scroll so a
  // newly opened file never inherits the previous file's position.
  useLayoutEffect(() => {
    const scroller = scrollerRef.current;
    if (scroller) scroller.scrollLeft = 0;
    if (targetRef.current) {
      targetRef.current.scrollIntoView({ block: "center", inline: "nearest" });
    } else {
      const sheetBody = (scroller ?? emptyRef.current)?.closest('[data-testid="file-viewer-sheet-body"]');
      if (sheetBody instanceof HTMLElement) sheetBody.scrollTop = 0;
    }
  }, [file]);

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
      ref={scrollerRef}
      role="region"
      aria-label={`Contents of ${file.relPath}`}
      data-testid="file-viewer-code"
      data-highlighted={highlighted ? "true" : "false"}
      className="overflow-x-auto scrollbar-sleek"
    >
      <div className={cn("min-w-full w-max py-1 font-mono text-[13px] leading-[19px] text-chat-foreground", highlighted && "hljs")}>
        {lines.map((text, index) => {
          const number = index + 1;
          const current = number === file.line;
          return (
            <div
              key={index}
              ref={current ? targetRef : undefined}
              data-line={number}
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
              {highlighted ? (
                <span className="whitespace-pre pr-4" dangerouslySetInnerHTML={{ __html: highlighted[index] ?? "" }} />
              ) : (
                <span className="whitespace-pre pr-4">{text.length > 0 ? text : " "}</span>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}

export type RemoteFileViewerSheetProps = {
  readonly target: FileViewerTarget | null;
  readonly send: FileReadSend;
  readonly onClose: () => void;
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

export function RemoteFileViewerSheet({ target, send, onClose, edgeSwipe }: RemoteFileViewerSheetProps) {
  const [prevTarget, setPrevTarget] = useState<FileViewerTarget | null>(target);
  const [openCycle, setOpenCycle] = useState(() => (target ? 1 : 0));
  const [attempt, setAttempt] = useState(0);
  const [settled, setSettled] = useState<SettledView>({ target: null, openCycle: 0, attempt: 0, view: { kind: "loading" } });
  const [copied, setCopied] = useState(false);
  if (target !== prevTarget) {
    setPrevTarget(target);
    setCopied(false);
    if (target !== null) {
      setOpenCycle((cycle) => cycle + 1);
      setAttempt(0);
    }
  }
  const sendRef = useRef(send);
  sendRef.current = send;
  const targetRef = useRef(target);
  targetRef.current = target;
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
    const body = JSON.stringify(
      target.sessionId !== undefined
        ? { sessionId: target.sessionId, path: target.path, ...(line ? { line } : {}) }
        : { worktreeId: target.worktreeId, path: target.path, ...(line ? { line } : {}) },
    );
    const currentCycle = openCycle;
    const currentAttempt = attempt;
    sendRef.current(body, { signal: controller.signal, machineId: target.machineId })
      .then((response) => {
        if (!alive) return;
        if (!response) {
          setSettled({
            target,
            openCycle: currentCycle,
            attempt: currentAttempt,
            view: { kind: "error", code: null, message: UNREACHABLE_COPY, retryable: true },
          });
          return;
        }
        if (response.status === 200) {
          const file = parseFile(response.body);
          if (file) {
            setSettled({ target, openCycle: currentCycle, attempt: currentAttempt, view: { kind: "ready", file } });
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
          <p role="status" className="px-4 py-3 text-sm text-chat-foreground-secondary">Opening file…</p>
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
                className="inline-flex min-h-10 items-center gap-1.5 rounded-md border border-chat-border bg-chat-surface px-3 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <RotateCw className="size-3.5" aria-hidden="true" />
                Try again
              </button>
            ) : null}
          </div>
        ) : null}
        {file ? <FileLines file={file} /> : null}
      </div>
    </MobileSheet>
  );
}
