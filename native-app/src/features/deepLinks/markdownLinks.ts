export const MAX_LINE_U32 = 0xffff_ffff;

export interface FileLinkTarget {
  readonly path: string;
  readonly line?: number;
}

export interface MarkdownLinkActions {
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string) => void;
}

export type MarkdownLinkClassification =
  | {
      readonly kind: "file";
      readonly target: FileLinkTarget;
    }
  | {
      readonly kind: "external";
      readonly href: string;
    }
  | {
      readonly kind: "unsafe";
      readonly href: string;
      readonly reason: string;
    }
  | {
      readonly kind: "invalid";
      readonly href: string;
      readonly reason: string;
    };

export interface ResolvedMarkdownLinkAction {
  readonly classification: MarkdownLinkClassification;
  readonly interactive: boolean;
  readonly trigger: (() => void) | null;
}

const EXTERNAL_PROTOCOL = /^(?:https?:|mailto:|tel:)/i;
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/;
const NON_FILE_SCHEMES =
  /^(?:javascript|vbscript|data|blob|about|ftp|ftps|ssh|git|ws|wss|chrome|edge|safari|vscode|cursor|sms|irc|ircs|xmpp):/i;
const GENERIC_SCHEME = /^[A-Za-z][A-Za-z0-9+.-]*:/;
const WINDOWS_DRIVE_PATH = /^[A-Za-z]:[\\/]/;
const LEADING_SLASH_WINDOWS_DRIVE = /^\/[A-Za-z]:[\\/]/;
const HASH_LINE_PATTERN = /#L?(\d+)(?:C\d+)?(?:-L?\d+(?:C\d+)?)?$/;
const COLON_LINE_PATTERN = /:(\d+)(?::(\d+))?$/;
const IPV4_OR_NUMERIC_STEM = /^(?:\d{1,3}(?:\.\d{1,3}){3}|\d+)$/;

// Unicode-aware dotfile stem (allows Hangul and other non-ASCII bare dotfiles).
const DOTFILE_STEM = /^\.[\p{L}\p{N}][\p{L}\p{N}._-]*$/u;

const KNOWN_EXTENSIONLESS_FILENAMES = new Set([
  "Makefile",
  "Dockerfile",
  "Containerfile",
  "Vagrantfile",
  "Procfile",
  "Gemfile",
  "Rakefile",
  "Brewfile",
  "Justfile",
  "Taskfile",
  "LICENSE",
  "README",
  "CHANGELOG",
  "CONTRIBUTING",
  "AUTHORS",
  "NOTICE",
  "CODEOWNERS",
]);

// CHECK: Contract notes HOST_LIKE_TLDS wrongly blocked valid file extensions like
// .io, .ai, .co, .me, .de, .kr, .dev, .app. Retaining only unambiguous host-only
// TLDs here to still reject `example.com:8080` while allowing `foo.io:12` or `app.dev:4`.
// Confirm the exact TLD policy desired for bare `name.ext:port` disambiguation.
const STRICT_HOST_ONLY_TLDS = new Set([
  "com",
  "net",
  "org",
  "edu",
  "gov",
  "mil",
  "int",
  "local",
  "localhost",
  "internal",
]);

function decodePercentTolerant(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

function parseValidLineNumber(raw: string | undefined): number | undefined {
  if (raw === undefined) {
    return undefined;
  }
  const parsed = Number(raw);
  if (!Number.isSafeInteger(parsed) || parsed <= 0 || parsed > MAX_LINE_U32) {
    return undefined;
  }
  return parsed;
}

function isBareFileStem(stem: string): boolean {
  if (stem.length === 0) {
    return false;
  }
  if (IPV4_OR_NUMERIC_STEM.test(stem)) {
    return false;
  }
  if (KNOWN_EXTENSIONLESS_FILENAMES.has(stem)) {
    return true;
  }
  if (DOTFILE_STEM.test(stem)) {
    return true;
  }
  const lastDot = stem.lastIndexOf(".");
  if (lastDot <= 0 || lastDot === stem.length - 1) {
    return false;
  }
  const suffix = stem.slice(lastDot + 1).toLowerCase();
  if (STRICT_HOST_ONLY_TLDS.has(suffix)) {
    return false;
  }
  return true;
}

function hasPathSeparator(value: string): boolean {
  return value.includes("/") || value.includes("\\");
}

/**
 * Parses a markdown link href as a local file link target (with optional 1-based line number).
 * Returns null for external links, unsafe schemes, anchors, queries, or invalid paths.
 */
export function parseFileLinkHref(href: string): FileLinkTarget | null {
  const trimmed = href.trim();
  if (trimmed.length === 0) {
    return null;
  }
  if (CONTROL_CHARS.test(trimmed)) {
    return null;
  }
  if (trimmed.startsWith("#") || trimmed.startsWith("?")) {
    return null;
  }
  if (EXTERNAL_PROTOCOL.test(trimmed)) {
    return null;
  }
  if (NON_FILE_SCHEMES.test(trimmed)) {
    return null;
  }
  if (trimmed.startsWith("//") || trimmed.startsWith("\\\\") || trimmed.startsWith("/\\")) {
    return null;
  }

  let candidate = trimmed;
  let isFileUrl = false;

  if (/^file:/i.test(candidate)) {
    if (!/^file:\/\//i.test(candidate)) {
      return null;
    }
    isFileUrl = true;
    const afterScheme = candidate.slice("file://".length);
    const slashIdx = afterScheme.indexOf("/");
    if (slashIdx === -1) {
      return null;
    }
    const host = afterScheme.slice(0, slashIdx).toLowerCase();
    if (host !== "" && host !== "localhost") {
      return null;
    }
    candidate = afterScheme.slice(slashIdx);
  }

  // Extract optional #L123 suffix before checking for queries or remaining hashes.
  let hashLine: number | undefined;
  const hashMatch = HASH_LINE_PATTERN.exec(candidate);
  if (hashMatch !== null) {
    hashLine = parseValidLineNumber(hashMatch[1]);
    if (hashLine === undefined) {
      return null;
    }
    candidate = candidate.slice(0, hashMatch.index);
  }

  if (candidate.includes("?") || candidate.includes("#")) {
    return null;
  }

  let decoded = decodePercentTolerant(candidate);
  if (CONTROL_CHARS.test(decoded) || decoded.includes("?")) {
    return null;
  }
  if (isFileUrl && LEADING_SLASH_WINDOWS_DRIVE.test(decoded)) {
    decoded = decoded.slice(1);
  }

  // Extract optional :line(:col) suffix.
  let colonLine: number | undefined;
  const colonMatch = COLON_LINE_PATTERN.exec(decoded);
  if (colonMatch !== null) {
    const stem = decoded.slice(0, colonMatch.index);
    const isWinDriveRoot = WINDOWS_DRIVE_PATH.test(decoded) && colonMatch.index === 1;
    if (!isWinDriveRoot && stem.length > 0) {
      if (IPV4_OR_NUMERIC_STEM.test(stem)) {
        return null;
      }
      if (!hasPathSeparator(stem) && !isBareFileStem(stem)) {
        return null;
      }
      const parsedColonLine = parseValidLineNumber(colonMatch[1]);
      if (parsedColonLine === undefined) {
        return null;
      }
      colonLine = parsedColonLine;
      decoded = stem;
    }
  }

  if (decoded.length === 0) {
    return null;
  }

  // Reject remaining generic URI schemes or host:port (except Windows drive paths).
  if (!WINDOWS_DRIVE_PATH.test(decoded)) {
    if (GENERIC_SCHEME.test(decoded)) {
      return null;
    }
    if (!hasPathSeparator(decoded) && decoded.includes(":")) {
      return null;
    }
  }

  if (decoded.startsWith("//") || decoded.startsWith("\\\\") || decoded.startsWith("/\\")) {
    return null;
  }

  if (!hasPathSeparator(decoded) && !isBareFileStem(decoded)) {
    return null;
  }

  // Colon line takes precedence over hash line.
  const line = colonLine ?? hashLine;
  return line === undefined ? { path: decoded } : { path: decoded, line };
}

/**
 * Classifies any markdown href so unsafe schemes (`javascript:`, `data:`, etc.)
 * never fall through to external link opening.
 */
export function classifyMarkdownHref(href: string): MarkdownLinkClassification {
  const trimmed = href.trim();
  if (trimmed.length === 0 || CONTROL_CHARS.test(trimmed)) {
    return { kind: "invalid", href, reason: "empty_or_control_chars" };
  }
  if (NON_FILE_SCHEMES.test(trimmed)) {
    return { kind: "unsafe", href: trimmed, reason: "disallowed_scheme" };
  }
  if (EXTERNAL_PROTOCOL.test(trimmed)) {
    return { kind: "external", href: trimmed };
  }
  const fileTarget = parseFileLinkHref(trimmed);
  if (fileTarget !== null) {
    return { kind: "file", target: fileTarget };
  }
  if (GENERIC_SCHEME.test(trimmed) && !WINDOWS_DRIVE_PATH.test(trimmed)) {
    return { kind: "unsafe", href: trimmed, reason: "unknown_scheme" };
  }
  return { kind: "invalid", href: trimmed, reason: "unrecognized_target" };
}

/**
 * Resolves interactivity and tap handler for a markdown link.
 * Marks file links non-interactive when `onOpenFile` is absent (fixes active-button defect).
 */
export function resolveMarkdownLinkAction(
  href: string,
  actions?: MarkdownLinkActions,
): ResolvedMarkdownLinkAction {
  const classification = classifyMarkdownHref(href);

  switch (classification.kind) {
    case "file": {
      const onOpenFile = actions?.onOpenFile;
      if (!onOpenFile) {
        return { classification, interactive: false, trigger: null };
      }
      const { path, line } = classification.target;
      return {
        classification,
        interactive: true,
        trigger: () => onOpenFile(path, line),
      };
    }

    case "external": {
      const onOpenExternal = actions?.onOpenExternal;
      if (!onOpenExternal) {
        return { classification, interactive: false, trigger: null };
      }
      return {
        classification,
        interactive: true,
        trigger: () => onOpenExternal(classification.href),
      };
    }

    case "unsafe":
    case "invalid":
      return { classification, interactive: false, trigger: null };
  }
}
