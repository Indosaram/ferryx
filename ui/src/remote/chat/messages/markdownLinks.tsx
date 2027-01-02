import React, { createContext, useContext } from "react";
import { FileText } from "lucide-react";
import { cn } from "../../../lib/cn";
import { handleExternalLinkClick } from "../../../lib/externalLinks";

/**
 * Markdown links (t3code MarkdownFileLink / MarkdownExternalLink). A file link
 * refers to the environment's machine, so it renders as a button and the pane's
 * onOpenFile callback decides how to open it; a local path never becomes an
 * <a href>. External links go through onOpenExternal.
 */

export interface MarkdownLinkClickMeta {
  readonly shiftKey?: boolean;
  readonly modifierKey?: boolean;
}

export interface MarkdownLinkActions {
  /** Open a workspace file, optionally scrolled to `line` (1-based). */
  onOpenFile?: (path: string, line?: number) => void;
  /** Open an external URL (or contact URI). Optional modifier metadata is supplied on modified clicks. */
  onOpenExternal?: (url: string, meta?: MarkdownLinkClickMeta) => void;
}

const MarkdownLinkActionsContext = createContext<MarkdownLinkActions | null>(null);

export function MarkdownLinkActionsProvider({
  actions,
  children,
}: {
  actions: MarkdownLinkActions | null;
  children: React.ReactNode;
}) {
  return (
    <MarkdownLinkActionsContext.Provider value={actions}>
      {children}
    </MarkdownLinkActionsContext.Provider>
  );
}

export function useMarkdownLinkActions(): MarkdownLinkActions | null {
  return useContext(MarkdownLinkActionsContext);
}

const EXTERNAL_PROTOCOL = /^(?:https?:|mailto:|tel:)/i;
const NON_FILE_SCHEME = /^(?:javascript|vbscript|data|blob|about|ftp|ftps|ssh|git|ws|wss|chrome|edge|safari|vscode|cursor|sms|irc|ircs|xmpp):/i;
const WINDOWS_DRIVE_PATH = /^[A-Za-z]:[\\/]/;
const GENERIC_URI_SCHEME = /^[A-Za-z][A-Za-z0-9+.-]*:/;
const FILE_URL_PREFIX = /^file:\/\/([^/?#]*)(.*)$/i;
const HASH_LINE_PATTERN = /^L?(\d+)(?:C\d+)?(?:-L?\d+(?:C\d+)?)?$/i;
const COLON_LINE_PATTERN = /^(.*?):(\d+)(?::(\d+))?$/;
const IPV4_OR_NUMERIC = /^\d+(?:\.\d+)*$/;
const DOTFILE_STEM = /^\.[A-Za-z0-9][A-Za-z0-9._-]*$/;
const HOST_PORT_PREFIX = /^(?:\d{1,3}(?:\.\d{1,3}){3}|localhost|[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+):\d+(?:[\\/]|$)/i;
const HOST_LIKE_TLDS = new Set([
  "com", "org", "net", "io", "dev", "app", "ai", "co", "me", "gg", "xyz", "edu", "gov",
  "info", "biz", "us", "uk", "de", "jp", "kr", "cn", "ru", "fr", "eu",
  "local", "internal", "lan", "home", "corp", "arpa", "localhost",
]);
const BARE_EXTENSIONLESS_FILENAMES = new Set([
  "dockerfile", "makefile", "gnumakefile", "justfile", "gemfile", "rakefile", "procfile",
  "brewfile", "vagrantfile", "readme", "license", "changelog",
  ".bashrc", ".bash_profile", ".zshrc", ".zprofile", ".profile",
]);
// eslint-disable-next-line no-control-regex
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/;
const MAX_LINE_U32 = 0xffff_ffff;

function isBareFileStem(stem: string): boolean {
  const lower = stem.toLowerCase();
  if (BARE_EXTENSIONLESS_FILENAMES.has(lower)) return true;
  if (DOTFILE_STEM.test(stem)) return true;
  if (IPV4_OR_NUMERIC.test(stem)) return false;
  const dot = stem.lastIndexOf(".");
  if (dot <= 0 || dot >= stem.length - 1) return false;
  const suffix = lower.slice(dot + 1);
  if (HOST_LIKE_TLDS.has(suffix)) return false;
  return true;
}

function isUncOrRemotePath(value: string): boolean {
  return value.startsWith("//") || value.startsWith("\\\\") || /^\/\\/.test(value);
}

function parsePositiveU32(raw: string | undefined): number | undefined {
  if (!raw) return undefined;
  const parsed = Number.parseInt(raw, 10);
  return Number.isSafeInteger(parsed) && parsed > 0 && parsed <= MAX_LINE_U32 ? parsed : undefined;
}

function decodePercentTolerant(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

export function isExternalLinkHref(href: string): boolean {
  return EXTERNAL_PROTOCOL.test(href.trim());
}

export interface FileLinkTarget {
  readonly path: string;
  readonly line?: number;
}

export function parseFileLinkHref(href: string): FileLinkTarget | null {
  const trimmed = href.trim();
  if (trimmed.length === 0 || CONTROL_CHARS.test(trimmed) || isExternalLinkHref(trimmed)) return null;
  // An in-page anchor, a query-only reference, a protocol-relative URL, or a UNC network share
  // names no file on the environment's machine.
  if (trimmed.startsWith("#") || trimmed.startsWith("?") || isUncOrRemotePath(trimmed)) return null;
  if (NON_FILE_SCHEME.test(trimmed) || /^file:(?!\/\/)/i.test(trimmed)) return null;

  let raw = trimmed;
  const fileUrl = FILE_URL_PREFIX.exec(raw);
  const isFileUrl = fileUrl !== null;
  if (fileUrl) {
    const host = fileUrl[1] ?? "";
    if (host !== "" && host.toLowerCase() !== "localhost") return null;
    raw = fileUrl[2] ?? "";
    if (isUncOrRemotePath(raw)) return null;
  }

  let hashLine: number | undefined;
  const hashIdx = raw.indexOf("#");
  if (hashIdx >= 0) {
    const fragment = raw.slice(hashIdx + 1);
    raw = raw.slice(0, hashIdx);
    const hashMatch = HASH_LINE_PATTERN.exec(fragment);
    if (hashMatch) hashLine = parsePositiveU32(hashMatch[1]);
  }

  if (raw.includes("?")) return null;

  let colonLine: number | undefined;
  const colonMatch = COLON_LINE_PATTERN.exec(raw);
  if (colonMatch && colonMatch[1]!.length > 0) {
    const stem = colonMatch[1]!;
    if (/[\\/]/.test(stem) || isBareFileStem(stem)) {
      raw = stem;
      colonLine = parsePositiveU32(colonMatch[2]);
    } else if (IPV4_OR_NUMERIC.test(stem)) {
      return null;
    }
  }

  let decoded = decodePercentTolerant(raw).trim();
  // `file:///C:/repo/a.ts` and `file:///C%3A/repo/a.ts` carry a leading slash before the drive.
  if (isFileUrl && /^\/[A-Za-z]:[\\/]/.test(decoded)) decoded = decoded.slice(1);
  if (decoded.length === 0 || CONTROL_CHARS.test(decoded) || isUncOrRemotePath(decoded)) return null;
  // Reject host:port / IP:port/path targets and any remaining non-file URI scheme (except Windows drive letters).
  if (!WINDOWS_DRIVE_PATH.test(decoded) && (GENERIC_URI_SCHEME.test(decoded) || HOST_PORT_PREFIX.test(decoded))) {
    return null;
  }

  const line = colonLine ?? hashLine;
  return {
    path: decoded,
    line,
  };
}

export const MarkdownFileLink: React.FC<{ path: string; line?: number; children?: React.ReactNode }> = ({
  path,
  line,
  children,
}) => {
  const actions = useMarkdownLinkActions();
  return (
    <button
      type="button"
      data-testid="markdown-file-link"
      data-path={path}
      data-line={line ?? undefined}
      onClick={() => actions?.onOpenFile?.(path, line)}
      className={cn(
        "inline-flex items-center gap-1 rounded border border-chat-border bg-chat-surface px-1.5 py-0.5 font-mono text-[0.875em] text-chat-link underline decoration-chat-link/60 underline-offset-2 transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        !actions?.onOpenFile && "cursor-default",
      )}
    >
      <FileText aria-hidden="true" className="size-3 shrink-0" />
      <span className="break-all">{children ?? path}</span>
    </button>
  );
};

/** The `a` override the chat markdown uses: buttons for files, handled external links. */
export const MarkdownLink: React.FC<{ href?: string; children?: React.ReactNode }> = ({
  href,
  children,
}) => {
  const actions = useMarkdownLinkActions();
  if (typeof href === "string" && !isExternalLinkHref(href)) {
    const target = parseFileLinkHref(href);
    if (target) return <MarkdownFileLink path={target.path} line={target.line}>{children}</MarkdownFileLink>;
  }
  return (
    <a
      href={href}
      target="_blank"
      rel="noopener noreferrer"
      data-testid="markdown-external-link"
      onClick={(event) => {
        if (typeof href === "string" && actions?.onOpenExternal) {
          event.preventDefault();
          if (event.shiftKey || event.metaKey || event.ctrlKey) {
            actions.onOpenExternal(href, {
              shiftKey: event.shiftKey,
              modifierKey: event.metaKey || event.ctrlKey,
            });
          } else {
            actions.onOpenExternal(href);
          }
          return;
        }
        handleExternalLinkClick(event);
      }}
      className="text-chat-link decoration-chat-link/60 hover:decoration-chat-link underline underline-offset-2 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring rounded"
    >
      {children}
    </a>
  );
};
