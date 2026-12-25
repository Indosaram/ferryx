import type { FilePreviewSource, RemotePreviewOrigin } from "./filePreviewTypes";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { toast } from "sonner";
import { isHttpUrl, loadBrowserSettings } from "./browserSettings";
import { openExternalUrl } from "./browserTauri";
import { resolveFilePreviewPath } from "./filePreviewCommands";
import { fileOpenTargetFor } from "./fileOpenTargets";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { revealPath } from "./tauri";

export const TERMINAL_LINK_ACTION_EVENT = "ferryx:terminal-link-actions";

export type LinkRoutingSource = "app" | "terminal" | "browser-popup" | "markdown" | "editor";
export type LinkDestination = "builtin" | "external" | "mini";

export type TerminalToken =
  | { readonly type: "url"; readonly target: string }
  | {
      readonly type: "file";
      readonly remote?: RemotePreviewOrigin;
      readonly freshRemoteSnapshot?: boolean;
      readonly path: string;
      readonly line?: number;
      readonly col?: number;
      readonly raw: string;
    };

export type LinkRoutingOptions = {
  shiftKey?: boolean;
  modifierKey?: boolean;
  source?: LinkRoutingSource;
  destination?: LinkDestination;
};

export type TerminalLinkActionRequest = {
  url: string;
};

type BuiltInBrowserOpener = (url: string) => void | Promise<void>;
let builtInBrowserOpener: BuiltInBrowserOpener | null = null;

export function registerBuiltInBrowserLinkOpener(opener: BuiltInBrowserOpener): () => void {
  builtInBrowserOpener = opener;
  return () => {
    if (builtInBrowserOpener === opener) builtInBrowserOpener = null;
  };
}

/**
 * The Transient Mini Pane's opener: it is the in-app right split slot, so an unregistered opener
 * means there is nowhere to put a mini and the link falls back to the built-in browser.
 */
type MiniBrowserLinkOpener = (url: string) => void | Promise<void>;
let miniBrowserLinkOpener: MiniBrowserLinkOpener | null = null;

export function registerMiniBrowserLinkOpener(opener: MiniBrowserLinkOpener): () => void {
  miniBrowserLinkOpener = opener;
  return () => {
    if (miniBrowserLinkOpener === opener) miniBrowserLinkOpener = null;
  };
}

/** True when a Transient Mini Pane can take a link right now. */
export function hasMiniBrowserLinkOpener(): boolean {
  return miniBrowserLinkOpener !== null;
}

export type WorktreePathOpener = (path: string) => boolean;
let worktreePathOpener: WorktreePathOpener | null = null;

export function registerWorktreePathOpener(opener: WorktreePathOpener): () => void {
  worktreePathOpener = opener;
  return () => {
    if (worktreePathOpener === opener) worktreePathOpener = null;
  };
}

export async function routeHttpLink(url: string, options: LinkRoutingOptions = {}): Promise<LinkDestination> {
  const normalized = url.trim();
  if (!isHttpUrl(normalized)) throw new Error("Only http(s) links can be opened by the browser router.");

  const settings = loadBrowserSettings();
  const preferred = options.modifierKey ? settings.modifierClickTarget : settings.linkClickTarget;
  // Shift on a terminal/app link is the "peek" gesture: the page opens beside the terminal in the
  // Transient Mini Pane, unless the user made Shift mean the system browser. An explicit
  // destination always wins over the gesture.
  const shiftPrefersMini =
    options.shiftKey === true &&
    !settings.shiftOpensSystemBrowser &&
    (options.source === "terminal" || options.source === "app") &&
    miniBrowserLinkOpener !== null;
  const destination = options.destination
    ?? (options.shiftKey && settings.shiftOpensSystemBrowser
      ? "external"
      : shiftPrefersMini
        ? "mini"
        : preferred === "builtin" && builtInBrowserOpener
          ? "builtin"
          : preferred === "external"
            ? "external"
            : settings.openLinksInBuiltInBrowser && builtInBrowserOpener
              ? "builtin"
              : "external");

  if (destination === "mini") {
    if (miniBrowserLinkOpener) {
      await miniBrowserLinkOpener(normalized);
      return "mini";
    }
    // No mini slot mounted (no host, or a surface that has none): a built-in browser is the
    // closest thing to the peek, and an unavailable one still leaves the user a working link.
    if (builtInBrowserOpener) {
      await builtInBrowserOpener(normalized);
      return "builtin";
    }
    await openExternalUrl(normalized);
    return "external";
  }

  if (destination === "builtin") {
    if (!builtInBrowserOpener) {
      await openExternalUrl(normalized);
      return "external";
    }
    await builtInBrowserOpener(normalized);
    return "builtin";
  }

  await openExternalUrl(normalized);
  return "external";
}

export async function requestTerminalLinkOpen(url: string, shiftKey = false): Promise<"chooser" | LinkDestination> {
  const settings = loadBrowserSettings();
  if (shiftKey && settings.shiftOpensSystemBrowser) {
    return routeHttpLink(url, { shiftKey: true, source: "terminal" });
  }
  if (!settings.showTerminalLinkActions) {
    return routeHttpLink(url, { source: "terminal" });
  }
  if (typeof window === "undefined") {
    return routeHttpLink(url, { source: "terminal" });
  }
  window.dispatchEvent(new CustomEvent<TerminalLinkActionRequest>(TERMINAL_LINK_ACTION_EVENT, {
    detail: { url },
  }));
  return "chooser";
}

const KNOWN_EXTENSIONS = new Set([
  "ts", "tsx", "js", "jsx", "mjs", "cjs", "rs", "py", "go", "json", "json5",
  "toml", "yaml", "yml", "md", "markdown", "mdx", "css", "scss", "html", "sh", "bash",
  "zsh", "lock", "txt", "c", "cpp", "cc", "h", "hpp", "svg", "png", "jpg",
  "jpeg", "gif", "webp", "mp4", "m4v", "mov", "webm", "ogv", "env", "conf", "config", "log", "sql", "diff", "patch",
]);

function isEastAsianWide(code: number): boolean {
  return (
    (code >= 0x1100 && code <= 0x115f) || // Hangul Jamo
    (code >= 0x2e80 && code <= 0xa4cf && code !== 0x303f) || // CJK Radicals, Symbols, Ideographs
    (code >= 0xac00 && code <= 0xd7a3) || // Hangul Syllables
    (code >= 0xf900 && code <= 0xfaff) || // CJK Compatibility Ideographs
    (code >= 0xfe10 && code <= 0xfe19) || // Vertical forms
    (code >= 0xfe30 && code <= 0xfe6f) || // CJK Compatibility Forms
    (code >= 0xff00 && code <= 0xff60) || // Fullwidth Forms
    (code >= 0xffe0 && code <= 0xffe6)
  );
}

/**
 * Maps a visual terminal grid column to a UTF-16 character index in the line,
 * accounting for 2-column East Asian wide characters.
 */
export function gridColToCharIndex(line: string, gridCol: number): number {
  let currentCol = 0;
  for (let i = 0; i < line.length; i++) {
    if (currentCol >= gridCol) {
      return i;
    }
    const code = line.charCodeAt(i);
    currentCol += isEastAsianWide(code) ? 2 : 1;
  }
  return line.length;
}

/** Grid columns covered by the first `charIndex` UTF-16 characters of `line`. */
export function charIndexToGridCol(line: string, charIndex: number): number {
  let col = 0;
  const limit = Math.min(charIndex, line.length);
  for (let i = 0; i < limit; i++) {
    col += isEastAsianWide(line.charCodeAt(i)) ? 2 : 1;
  }
  return col;
}

function isIpAddress(str: string): boolean {
  return /^\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}(?::\d+)?$/.test(str);
}

function isNumericOrVersion(str: string): boolean {
  return /^[vV]?\d+(?:\.\d+)+(?::\d+)?$/.test(str);
}

function parseFilePathCandidate(raw: string): TerminalToken | null {
  const trimmed = raw.trim();
  if (isIpAddress(trimmed) || isNumericOrVersion(trimmed)) {
    return null;
  }

  // Parse location suffixes:
  // 1. :line:col or :line
  // 2. (line) or (line,col) or (line, col)
  // 3. #Lline, #Lline-Lend, or #LlineCcol
  let pathPart = trimmed;
  let line: number | undefined;
  let col: number | undefined;

  const colonMatch = trimmed.match(/^(.*?):(\d+)(?::(\d+))?$/);
  const parenMatch = !colonMatch
    ? trimmed.match(/^(.*?)\((\d+)(?:,\s*(\d+))?\)$/)
    : null;
  const hashMatch =
    !colonMatch && !parenMatch
      ? trimmed.match(/^(.*?)#[Ll](\d+)(?:-[Ll]?\d+|[Cc](\d+))?$/)
      : null;

  if (colonMatch) {
    pathPart = colonMatch[1];
    line = parseInt(colonMatch[2], 10);
    col = colonMatch[3] ? parseInt(colonMatch[3], 10) : undefined;
  } else if (parenMatch) {
    pathPart = parenMatch[1];
    line = parseInt(parenMatch[2], 10);
    col = parenMatch[3] ? parseInt(parenMatch[3], 10) : undefined;
  } else if (hashMatch) {
    pathPart = hashMatch[1];
    line = parseInt(hashMatch[2], 10);
    col = hashMatch[3] ? parseInt(hashMatch[3], 10) : undefined;
  }

  if (!pathPart || isIpAddress(pathPart) || isNumericOrVersion(pathPart)) {
    return null;
  }

  // Single file name without slash must have a known file extension or filename
  if (!pathPart.includes("/") && !pathPart.includes("\\")) {
    const extMatch = pathPart.match(/\.([a-zA-Z0-9_-]+)$/);
    if (!extMatch || !KNOWN_EXTENSIONS.has(extMatch[1].toLowerCase())) {
      if (
        pathPart !== "Dockerfile" &&
        pathPart !== "Makefile" &&
        pathPart !== "Cargo.lock"
      ) {
        return null;
      }
    }
  }

  return {
    type: "file",
    path: pathPart,
    line: Number.isFinite(line) ? line : undefined,
    col: col !== undefined && Number.isFinite(col) ? col : undefined,
    raw: trimmed,
  };
}

// Where a URL ends next to Hangul, Han and kana mirrors crates/ferryx-native-vt/src/url.rs, so
// Cmd+click opens what a double click selects.
const WIDE_SCRIPT =
  String.raw`[\p{Script=Hangul}\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\u3000-\u303F\uFF00-\uFFEF]`;
// Characters after which wide-script text is still part of the URL ("/wiki/한국").
const WIDE_SCRIPT_LEAD = String.raw`[\P{ASCII}\/=?&#%_+~@:.\-]`;
// Wide-script text attached to an ASCII word or closing mark: "에서" in "https://host/docs에서",
// "(참고" in "https://host/docs(참고)", but not "도시" in "/수도_(도시)".
const ATTACHED_TEXT = new RegExp(
  String.raw`(?<!${WIDE_SCRIPT_LEAD}|${WIDE_SCRIPT_LEAD}[(\[])[(\[]?${WIDE_SCRIPT}`,
  "u",
);

/**
 * Resolves a URL or file path token from a terminal line given the visual grid column index.
 * Matches:
 * - Web URLs: https://example.com/foo (supports balanced parentheses)
 * - Quoted paths: 'my folder/file.ts:10', "path with spaces/file.rs"
 * - Parenthesized paths: (/Users/user/index.js:15:3)
 * - Absolute paths: /Users/name/repo/file.ts:42:10
 * - Relative paths: src/components/App.tsx:15, ./ui/main.tsx, path/o'brien/file.txt
 * - Single files with known extension: Cargo.toml:5, package.json
 */
export function resolveTokenAtCol(line: string, col: number): TerminalToken | null {
  if (!line || col < 0) return null;

  const targetCharIndex = gridColToCharIndex(line, col);

  // 1. Check URLs first (with balanced paren handling)
  // CJK and fullwidth punctuation always ends a URL.
  const URL_PATTERN =
    /\bhttps?:\/\/[^\s<>'"\u3001-\u3003\u3008-\u3011\u3014-\u301F\uFF01-\uFF0F\uFF1A-\uFF20\uFF3B-\uFF40\uFF5B-\uFF65]+/gi;
  let urlMatch: RegExpExecArray | null;
  while ((urlMatch = URL_PATTERN.exec(line)) !== null) {
    const attachedIndex = urlMatch[0].search(ATTACHED_TEXT);
    let url = attachedIndex < 0 ? urlMatch[0] : urlMatch[0].slice(0, attachedIndex);
    while (
      /[.,;:!?]$/.test(url) ||
      (url.endsWith(")") &&
        (url.match(/\(/g) || []).length < (url.match(/\)/g) || []).length)
    ) {
      url = url.slice(0, -1);
    }
    const start = urlMatch.index;
    const end = start + url.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      return { type: "url", target: url };
    }
    // Text attached to the URL is prose, not a "//host/docs..." file path.
    if (attachedIndex >= 0 && targetCharIndex >= end && targetCharIndex < start + urlMatch[0].length) {
      return null;
    }
  }

  // 2. Check quoted paths: '...', "...", `...` (supporting spaces and quotes inside or outside :line)
  const QUOTED_PATTERN =
    /['"`]([^\r\n'"`]+)['"`](?::\d+(?::\d+)?|\(\d+(?:,\s*\d+)?\)|#[Ll]\d+(?:-[Ll]?\d+|[Cc]\d+)?)?/g;
  let quotedMatch: RegExpExecArray | null;
  while ((quotedMatch = QUOTED_PATTERN.exec(line)) !== null) {
    const full = quotedMatch[0];
    const content = quotedMatch[1];
    const start = quotedMatch.index;
    const end = start + full.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      const quoteChar = full[0];
      const lastQuote = full.lastIndexOf(quoteChar);
      const suffix = full.slice(lastQuote + 1);
      const candidate = parseFilePathCandidate(content + suffix);
      if (candidate) return candidate;
    }
  }

  // 3. Check parenthesized paths: (path:line:col)
  const PAREN_PATTERN = /\(([^()\r\n]+)\)/g;
  let parenMatch: RegExpExecArray | null;
  while ((parenMatch = PAREN_PATTERN.exec(line)) !== null) {
    const content = parenMatch[1].trim();
    const start = parenMatch.index + 1;
    const end = start + content.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      const candidate = parseFilePathCandidate(content);
      if (candidate) return candidate;
    }
  }

  // 4. Check unquoted paths with slashes (supports apostrophes and escaped spaces)
  // The dot-leading first segment (".omo/", ".github/", "..cache/") only starts at a token
  // boundary so ellipsis text like "wait...src/a.ts" still resolves to "src/a.ts".
  // '@' is allowed inside segments ("x@2x.png") but never as the first character.
  const PATH_PATTERN =
    /(?:(?<![\p{L}\p{N}_@.-])[a-zA-Z]:[\\/]|\\\\|~[\\/]|\.\.?[\\/]|\/|(?<=^|[\s([{<=:,;'"`])\.{1,2}[\p{L}\p{N}_-][\p{L}\p{N}_@-]*[\\/]|[\p{L}\p{N}_-][\p{L}\p{N}_@-]*[\\/])(?:[\p{L}\p{N}\p{M}_.'@-]|\\ |[\\/])*[\p{L}\p{N}\p{M}_.@-]+(?::\d+(?::\d+)?|\(\d+(?:,\s*\d+)?\)|#[Ll]\d+(?:-[Ll]?\d+|[Cc]\d+)?)?/gu;
  // scp-style remote specs ("user@host:/srv/repo.git", "git@github.com:org/repo.git") are not local files.
  const SCP_PREFIX = /(?:^|\s)[\p{L}\p{N}_.-]+@[\p{L}\p{N}_.-]+:$/u;
  let pathMatch: RegExpExecArray | null;
  while ((pathMatch = PATH_PATTERN.exec(line)) !== null) {
    // Drop sentence punctuation after a named final segment ("see out/foo.png." -> "out/foo.png"),
    // but keep pure dot segments such as "../..".
    const full = pathMatch[0].replace(/(?<=[\p{L}\p{N}\p{M}_@-])[.,;:!?]+$/u, "");
    const start = pathMatch.index;
    const end = start + full.length;
    if (SCP_PREFIX.test(line.slice(0, start))) {
      if (targetCharIndex >= start && targetCharIndex < end) return null;
      continue;
    }
    if (targetCharIndex >= start && targetCharIndex < end) {
      const unescaped = full.replace(/\\ /g, " ");
      const candidate = parseFilePathCandidate(unescaped);
      if (candidate) return candidate;
    }
  }

  // 5. Fallback: single file names with known extensions (e.g. package.json:12)
  // The extension class excludes punctuation, so a trailing sentence "." is never captured here.
  const SINGLE_FILE_PATTERN =
    /[\p{L}\p{N}\p{M}_.'-][\p{L}\p{N}\p{M}_.'@-]*\.[a-zA-Z0-9_-]+(?::\d+(?::\d+)?|\(\d+(?:,\s*\d+)?\)|#[Ll]\d+(?:-[Ll]?\d+|[Cc]\d+)?)?/gu;
  let fileMatch: RegExpExecArray | null;
  while ((fileMatch = SINGLE_FILE_PATTERN.exec(line)) !== null) {
    const full = fileMatch[0];
    const start = fileMatch.index;
    const end = start + full.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      const candidate = parseFilePathCandidate(full);
      if (candidate) return candidate;
    }
  }

  return null;
}

export function filePathToFileUrl(path: string): string {
  // Normalize Windows backslashes to forward slashes
  const normalized = path.replace(/\\/g, "/");

  // Check if it's a Windows drive path (e.g. C:/... or c:/...)
  const windowsMatch = /^([a-zA-Z]:)(.*)$/.exec(normalized);
  if (windowsMatch) {
    const drive = windowsMatch[1];
    const rest = windowsMatch[2];
    const encodedSegments = rest
      .split("/")
      .map((segment) => encodeURIComponent(segment))
      .join("/");
    return `file:///${drive}${encodedSegments}`;
  }

  // POSIX path
  // If it starts with "/", split("/") gives ["", "a b", "x.html"]
  const encodedSegments = normalized
    .split("/")
    .map((segment) => encodeURIComponent(segment))
    .join("/");

  return `file://${encodedSegments.startsWith("/") ? "" : "/"}${encodedSegments}`;
}

export type OpenTerminalTokenOptions = {
  shiftKey?: boolean;
  cwd?: string;
  sessionId?: string;
  editor?: "system" | "vscode" | "cursor" | "zed";
  preview?: boolean;
  source?: FilePreviewSource;
};

/**
 * Opens a terminal token:
 * - URLs route through requestTerminalLinkOpen (or external on Shift)
 * - File paths open via Tauri cmd_open_file_path with line/column
 */
export async function openTerminalToken(
  token: TerminalToken,
  options: OpenTerminalTokenOptions = {},
): Promise<boolean> {
  if (token.type === "url") {
    await requestTerminalLinkOpen(token.target, options.shiftKey);
    return true;
  }

  if (token.type === "file") {
    if (!isTauri()) {
      return false;
    }
    const shouldOpenPreview = options.preview ?? (Boolean(options.source) && !options.shiftKey);
    if (!options.shiftKey && shouldOpenPreview) {
      const source: FilePreviewSource = options.source ?? {
        leafId: options.sessionId ?? "default-leaf",
        sessionId: options.sessionId ?? "default-session",
        backendSessionId: options.sessionId ?? "default-session",
        workspaceId: null,
      };

      let resolved;
      try {
        resolved = await resolveFilePreviewPath(token.path, source.backendSessionId, source.workspaceId);
      } catch {
        // If it throws, fall back to the current dispatch unchanged.
      }

      if (resolved && typeof resolved === "object" && typeof resolved.exists === "boolean") {
        if (!resolved.exists) {
          toast.error(`File not found: ${token.path}`);
          return true;
        }

        // A file fetched from an SSH or paired host is host-controlled content: it
        // opens only in the read-only preview, never as a trusted local file:// page
        // in the built-in browser or through the local folder openers.
        const remoteSource =
          isRemoteWorkspaceId(source.workspaceId) || isPairedWorkspaceId(source.workspaceId);

        if (resolved.isDirectory && !remoteSource) {
          if (worktreePathOpener?.(resolved.resolvedPath)) return true;
          await revealPath(resolved.resolvedPath);
          return true;
        }

        const ext = resolved.resolvedPath.slice(resolved.resolvedPath.lastIndexOf(".")).toLowerCase();
        if (!remoteSource && (ext === ".html" || ext === ".htm") && builtInBrowserOpener) {
          await builtInBrowserOpener(filePathToFileUrl(resolved.resolvedPath));
          return true;
        }
      }

      if (fileOpenTargetFor(resolved?.resolvedPath ?? token.path) !== "external") {
        window.dispatchEvent(new CustomEvent("ferryx:open-file-preview", {
          detail: {
            source,
            request: {
              // Tab identity keys on request.path: use the absolute resolved path so the same
              // relative token from different cwds (or "./x" vs "x") maps to the right single tab.
              path: resolved?.resolvedPath ?? token.path,
              ...(token.remote ? { remote: token.remote } : {}),
              ...(token.freshRemoteSnapshot ? { freshRemoteSnapshot: true } : {}),
              backendSessionId: source.backendSessionId,
              line: token.line ?? null,
              col: token.col ?? null,
            },
          },
        }));
        return true;
      }
    }

    return invoke<boolean>("cmd_open_file_path", {
      path: token.path,
      cwd: options.cwd,
      sessionId: options.source?.backendSessionId ?? options.sessionId,
      workspaceId: options.source?.workspaceId ?? null,
      editor: options.editor,
      line: token.line,
      col: token.col,
    });
  }

  return false;
}
