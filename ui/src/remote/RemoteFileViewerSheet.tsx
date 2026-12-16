// The phone's read-only file viewer: a chat file link opens one file of the session's worktree,
// read through POST /api/v1/workspace/worktree-file-read, scrolled to the linked line. It shows a
// single file only; there is no tree and no editing.
import { Check, Copy } from "lucide-react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";

import { copyTextToClipboard } from "../lib/clipboard";
import { cn } from "../lib/cn";
import { splitPreviewLines } from "../lib/previewMarkdown";
import { highlightLinesSync, isCodeBlockTooLarge, loadHighlight } from "./chat/messages/codeHighlight";
import { MobileSheet } from "./chat/MobileSheet";
import { useEdgeSwipeBack } from "./home/useEdgeSwipeBack";
import { useOverlayHistory } from "./home/usePhoneNavigation";
import { userFacingError } from "./userFacingError";

export const WORKTREE_FILE_READ_ROUTE = "/api/v1/workspace/worktree-file-read";

/** A chat file link to open: the path as the agent wrote it, read under that session's root. */
export type FileViewerTarget = {
  readonly sessionId: string;
  readonly path: string;
  readonly line?: number;
};

export type FileReadResponse = { readonly status: number; readonly body: string };

/** One POST to the file-read route of the computer the session runs on; null when unreachable. */
export type FileReadSend = (body: string) => Promise<FileReadResponse | null>;

type FileRead = {
  readonly relPath: string;
  readonly text: string;
  readonly language: string | null;
  readonly line: number | null;
};

type ViewState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly file: FileRead }
  | { readonly kind: "error"; readonly code: string | null; readonly message: string };

export const FILE_READ_ERROR_COPY: Readonly<Record<string, string>> = {
  FILE_OUTSIDE_WORKTREE: "This file is outside the worktree, so it can't be opened from the phone.",
  FILE_NOT_FOUND: "This file doesn't exist in the worktree anymore.",
  FILE_BINARY: "This is a binary file, so there is no text to show.",
  FILE_TOO_LARGE: "This file is too large to show on the phone.",
  UNSUPPORTED_REMOTE_FILE: "This session runs on another machine, so its files can't be opened from the phone.",
  SESSION_NOT_FOUND: "That session has closed, so its files can't be opened.",
  WORKTREE_NOT_FOUND: "That worktree no longer exists.",
  PERMISSION_DENIED: "Your computer doesn't allow reading this file.",
  INVALID_REQUEST: "That link doesn't name a file that can be opened.",
};

const UNREACHABLE_COPY = "Couldn't reach that computer. Check that Ferryx is running on it.";

function errorCode(body: string): string | null {
  try {
    const parsed = JSON.parse(body) as { error?: { code?: unknown } } | null;
    const code = parsed?.error?.code;
    return typeof code === "string" && code ? code : null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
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

/** Display lines: a trailing line break ends the last line, it does not open an empty one. */
function documentLines(text: string): string[] {
  const lines = splitPreviewLines(text);
  if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
  return lines;
}

function useHighlightedLines(file: FileRead | null, lineCount: number): readonly string[] | null {
  const [loaded, setLoaded] = useState(false);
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
  if (!file || tooLarge || !file.language) return null;
  const { lines } = highlightLinesSync(file.text, file.language);
  return lines ? lines.slice(0, lineCount) : null;
}

function FileLines({ file }: { file: FileRead }) {
  const lines = documentLines(file.text);
  const highlighted = useHighlightedLines(file, lines.length);
  const targetRef = useRef<HTMLDivElement | null>(null);
  const gutter = `${String(lines.length).length + 1}ch`;

  // Jump once per opened file, before the first paint; the grammar arriving later keeps every
  // row's height.
  useLayoutEffect(() => {
    targetRef.current?.scrollIntoView({ block: "center" });
  }, [file]);

  return (
    <div
      role="region"
      aria-label={`Contents of ${file.relPath}`}
      data-testid="file-viewer-code"
      data-highlighted={highlighted ? "true" : "false"}
      className="overflow-x-auto scrollbar-sleek"
    >
      <div className={cn("min-w-max py-1 font-mono text-[13px] leading-[19px] text-chat-foreground", highlighted && "hljs")}>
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
              className={cn("flex [contain-intrinsic-size:auto_19px] [content-visibility:auto]", current && "bg-chat-primary/15")}
            >
              <span
                aria-hidden="true"
                style={{ width: gutter }}
                className={cn(
                  "sticky left-0 shrink-0 select-none bg-chat-surface pr-3 text-right tabular-nums",
                  current ? "bg-chat-primary/15 text-chat-foreground" : "text-chat-foreground-tertiary",
                )}
              >
                {number}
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

export function RemoteFileViewerSheet({ target, send, onClose, edgeSwipe }: RemoteFileViewerSheetProps) {
  const [view, setView] = useState<ViewState>({ kind: "loading" });
  const [copied, setCopied] = useState(false);
  const sendRef = useRef(send);
  sendRef.current = send;
  const open = target !== null;

  // Back (Android, the browser) and the edge swipe close the sheet, never the session under it.
  useOverlayHistory(open, onClose);
  const edgeRef = useEdgeSwipeBack({ enabled: edgeSwipe && open, onBack: onClose });

  useEffect(() => {
    setCopied(false);
    if (!target) return;
    setView({ kind: "loading" });
    let alive = true;
    const body = JSON.stringify({ sessionId: target.sessionId, path: target.path, ...(target.line ? { line: target.line } : {}) });
    sendRef.current(body)
      .then((response) => {
        if (!alive) return;
        if (!response) {
          setView({ kind: "error", code: null, message: UNREACHABLE_COPY });
          return;
        }
        if (response.status === 200) {
          const file = parseFile(response.body);
          if (file) {
            setView({ kind: "ready", file });
            return;
          }
        }
        const code = errorCode(response.body);
        console.warn("Worktree file read refused", response.status, code);
        setView({
          kind: "error",
          code,
          message: (code && FILE_READ_ERROR_COPY[code]) ?? userFacingError({ status: response.status, ...(code ? { code } : {}) }, { action: "open the file" }),
        });
      })
      .catch((reason: unknown) => {
        console.warn("Worktree file read failed", reason);
        if (alive) setView({ kind: "error", code: null, message: userFacingError(reason, { action: "open the file" }) });
      });
    return () => {
      alive = false;
    };
  }, [target]);

  const file = view.kind === "ready" ? view.file : null;
  const shownPath = file?.relPath ?? target?.path ?? "";

  const copyPath = async () => {
    setCopied(await copyTextToClipboard(shownPath));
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
    >
      <div ref={edgeRef} className="flex min-h-full flex-col">
        <div className="sticky top-0 z-10 flex items-center gap-2 border-b border-chat-border bg-chat-surface py-1 pl-2">
          <p data-testid="file-viewer-path" className="min-w-0 flex-1 break-all font-mono text-[12px] leading-4 text-chat-foreground-secondary">
            {shownPath}
            {file?.line ? <span className="text-chat-foreground-tertiary">:{file.line}</span> : null}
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
          <p role="status" className="px-2 py-3 text-sm text-chat-foreground-secondary">Opening file…</p>
        ) : null}
        {view.kind === "error" ? (
          <p
            role="alert"
            data-testid="file-viewer-error"
            data-code={view.code ?? undefined}
            className="mx-2 my-3 rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground"
          >
            {view.message}
          </p>
        ) : null}
        {file ? <FileLines file={file} /> : null}
      </div>
    </MobileSheet>
  );
}
