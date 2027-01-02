/**
 * Shared, Tauri-free terminal link parser for both desktop and phone.
 * Parses http(s) URLs, file:// URLs, quoted/parenthesized/unquoted file paths
 * with optional :line:col, (line,col), or #LlineCcol suffixes, and maps
 * visual grid columns across East Asian wide characters and GridRuns.
 */

export interface GridRunLike {
  readonly text: string;
  readonly cells?: number;
}

export type TerminalParsedToken =
  | { readonly type: "url"; readonly target: string }
  | {
      readonly type: "file";
      readonly path: string;
      readonly line?: number;
      readonly col?: number;
      readonly raw: string;
    };

export type TerminalFileLink = {
  readonly path: string;
  readonly line?: number;
  readonly col?: number;
};

// Union of desktop KNOWN_EXTENSIONS and phone BARE_FILE_EXTENSIONS.
// Note: bare `.js` prose names like `node.js`, `next.js`, `three.js` are excluded
// via PROSE_JS_NAMES so ordinary prose does not become a file link, while
// `src/index.js` or `./a.js` (with directory) and other bare `.js` files still work.
const KNOWN_EXTENSIONS = new Set([
  "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "rs", "py", "pyi", "go",
  "rb", "java", "kt", "kts", "swift", "c", "h", "cc", "cpp", "cxx", "hpp", "hh",
  "cs", "m", "mm", "php", "sh", "bash", "zsh", "fish", "ps1", "toml", "yaml",
  "yml", "json", "jsonc", "json5", "lock", "xml", "html", "htm", "css", "scss",
  "sass", "less", "vue", "svelte", "sql", "proto", "gradle", "cmake", "mk",
  "ini", "cfg", "conf", "config", "env", "log", "csv", "tsv", "diff", "patch",
  "md", "mdx", "markdown", "txt", "rst", "adoc", "lua", "zig", "dart", "ex",
  "exs", "erl", "hs", "ml", "scala", "clj", "nix", "tf", "graphql", "gql",
  "ipynb", "svg", "png", "jpg", "jpeg", "gif", "webp", "mp4", "m4v", "mov",
  "webm", "ogv",
]);

const BARE_FILENAMES = new Set([
  "dockerfile", "makefile", "gnumakefile", "justfile", "gemfile", "rakefile",
  "procfile", "brewfile", "vagrantfile", "cargo.lock",
]);

const PROSE_JS_NAMES = new Set([
  "node.js", "next.js", "three.js", "react.js", "vue.js", "nuxt.js",
  "express.js", "electron.js", "angular.js", "ember.js", "backbone.js",
]);

const HOST_SEGMENT =
  /^(?:www\.)?[a-z0-9-]+(?:\.[a-z0-9-]+)*\.(?:com|org|net|io|dev|app|ai|co|me|sh|gg|xyz|edu|gov|info|biz|us|uk|de|jp|kr|cn|ru|fr|eu)$/iu;

const TOKEN_BREAK = /[\s"'`()[\]{}<>|,;]/u;
// Keeps the dots of a `.` or `..` segment (`../..`).
const TRAILING_PUNCTUATION = /(?<![\\/.]|^)[.:!?]+$/u;
const FILE_URL = /^file:\/\/([^/?#]*)(.*)$/iu;
const URL_SCHEME = /^[a-z][a-z0-9+.-]*:\/\//iu;
// eslint-disable-next-line no-control-regex
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/;
const MAX_LINE_U32 = 0xffff_ffff;

export function isEastAsianWide(code: number): boolean {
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

function estimateCharCellWidth(char: string): number {
  const code = char.codePointAt(0);
  if (code === undefined) return 1;
  if (code === 0 || (code >= 0x0300 && code <= 0x036f)) return 0;
  return isEastAsianWide(code) ? 2 : 1;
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

function isUncOrRemotePath(value: string): boolean {
  return value.startsWith("//") || value.startsWith("\\\\") || /^\/\\/.test(value);
}

function parsePositiveU32(raw: string): number | undefined {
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

/** `allowUnc` accepts `\\server\share` paths; only the desktop, which opens files itself, passes it. */
export function parseFilePathCandidate(
  raw: string,
  allowUnc = false,
): Extract<TerminalParsedToken, { type: "file" }> | null {
  const trimmed = raw.trim();
  const isRefusedRemote = (value: string) => isUncOrRemotePath(value) && !(allowUnc && value.startsWith("\\\\"));
  if (!trimmed || isIpAddress(trimmed) || isNumericOrVersion(trimmed) || isRefusedRemote(trimmed)) {
    return null;
  }

  let working = trimmed;
  let line: number | undefined;
  let col: number | undefined;

  const fileUrl = FILE_URL.exec(working);
  const isFileUrl = fileUrl !== null;
  if (fileUrl) {
    const host = fileUrl[1] ?? "";
    if (host !== "" && host.toLowerCase() !== "localhost") {
      return null;
    }
    working = (fileUrl[2] ?? "").replace(TRAILING_PUNCTUATION, "");
    if (isUncOrRemotePath(working)) return null;
    const hashIdx = working.indexOf("#");
    if (hashIdx >= 0) {
      const fragment = working.slice(hashIdx);
      working = working.slice(0, hashIdx);
      const hashMatch = /^#[Ll](\d+)(?:-[Ll]?\d+|[Cc](\d+))?$/.exec(fragment);
      if (hashMatch) {
        line = parsePositiveU32(hashMatch[1]);
        col = hashMatch[2] ? parsePositiveU32(hashMatch[2]) : undefined;
      }
    }
  } else if (URL_SCHEME.test(working) || /^[^\\/]*@[^\\/:]*(?::(?!\d)|\.[^\\/:]*[\\/])/u.test(working)) {
    return null;
  }

  if (working.includes("?")) return null;
  working = working.replace(TRAILING_PUNCTUATION, "");

  if (!isFileUrl) {
    const hashMatch = /^(.*?)#[Ll](\d+)(?:-[Ll]?\d+|[Cc](\d+))?$/.exec(working);
    if (hashMatch) {
      working = hashMatch[1];
      line = parsePositiveU32(hashMatch[2]);
      col = hashMatch[3] ? parsePositiveU32(hashMatch[3]) : undefined;
    } else if (working.includes("#")) {
      return null;
    }
  }

  const colonMatch = /^(.*?):(\d+)(?::(\d+))?$/.exec(working);
  const parenMatch = !colonMatch
    ? /^(.*?)\((\d+)(?:,\s*(\d+))?\)$/.exec(working)
    : null;

  if (colonMatch) {
    working = colonMatch[1];
    line = parsePositiveU32(colonMatch[2]) ?? line;
    col = colonMatch[3] ? parsePositiveU32(colonMatch[3]) : col;
  } else if (parenMatch) {
    working = parenMatch[1];
    line = parsePositiveU32(parenMatch[2]) ?? line;
    col = parenMatch[3] ? parsePositiveU32(parenMatch[3]) : col;
  }

  if (isFileUrl) {
    working = decodePercentTolerant(working);
    if (/^\/[A-Za-z]:[\\/]/u.test(working)) {
      working = working.slice(1);
    }
  }

  working = working.replace(TRAILING_PUNCTUATION, "");
  if (
    !working ||
    CONTROL_CHARS.test(working) ||
    isRefusedRemote(working) ||
    isIpAddress(working) ||
    isNumericOrVersion(working)
  ) {
    return null;
  }

  const colonCheck = /^[A-Za-z]:[\\/]/u.test(working) ? working.slice(2) : working;
  if (colonCheck.includes(":")) return null;

  const name = working.split(/[\\/]/u).pop() ?? "";
  if (name === "" || (/^[\d.]+$/u.test(name) && !/^\.{1,2}$/u.test(name))) return null;

  if (/[\\/]/u.test(working)) {
    const firstSeg = working.split(/[\\/]/u)[0];
    if (HOST_SEGMENT.test(firstSeg)) return null;
  } else {
    const lower = name.toLowerCase();
    if (PROSE_JS_NAMES.has(lower)) return null;
    const dot = name.lastIndexOf(".");
    const hasKnownExt = dot > 0 && KNOWN_EXTENSIONS.has(name.slice(dot + 1).toLowerCase());
    if (!hasKnownExt && !BARE_FILENAMES.has(lower)) {
      return null;
    }
  }

  return {
    type: "file",
    path: working,
    line,
    col,
    raw: trimmed,
  };
}

/**
 * One whitespace-free token read as a file reference (`src/a.ts:12:4` -> path + line + col), or null.
 */
export function parseFileLinkToken(token: string): TerminalFileLink | null {
  const parsed = parseFilePathCandidate(token);
  if (!parsed) return null;
  return {
    path: parsed.path,
    ...(parsed.line !== undefined ? { line: parsed.line } : {}),
    ...(parsed.col !== undefined ? { col: parsed.col } : {}),
  };
}

/**
 * Resolves a URL or file path token from a terminal line given the visual grid column index.
 */
export function resolveTokenAtCol(line: string, col: number, allowUnc = false): TerminalParsedToken | null {
  if (!line || col < 0) return null;

  const targetCharIndex = gridColToCharIndex(line, col);

  // 1. Check URLs first (with balanced delimiter handling)
  const URL_PATTERN = /\bhttps?:\/\/[^\s<>'"`]+/gi;
  let urlMatch: RegExpExecArray | null;
  while ((urlMatch = URL_PATTERN.exec(line)) !== null) {
    let url = urlMatch[0];
    while (
      /[.,;:!?]$/.test(url) ||
      (url.endsWith(")") &&
        (url.match(/\(/g) || []).length < (url.match(/\)/g) || []).length) ||
      (url.endsWith("]") &&
        (url.match(/\[/g) || []).length < (url.match(/\]/g) || []).length) ||
      (url.endsWith("}") &&
        (url.match(/\{/g) || []).length < (url.match(/\}/g) || []).length)
    ) {
      url = url.slice(0, -1);
    }
    const start = urlMatch.index;
    const end = start + url.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      return { type: "url", target: url };
    }
  }

  // 2. Check quoted paths: '...', "...", `...` (supporting spaces and suffixes inside or outside)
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
      const candidate = parseFilePathCandidate(content + suffix, allowUnc);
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
      const candidate = parseFilePathCandidate(content, allowUnc);
      if (candidate) return candidate;
    }
  }

  // 4. Check unquoted paths with slashes (supports apostrophes, ~/, and escaped spaces)
  const PATH_PATTERN =
    /(?:(?<![\p{L}\p{N}_@.-])[a-zA-Z]:[\\/]|\\\\|~[\\/]|\.\.?[\\/]|\/|(?<=^|[\s([{<=:,;'"`])\.{1,2}[\p{L}\p{N}_-][\p{L}\p{N}_@-]*[\\/]|[\p{L}\p{N}_-][\p{L}\p{N}_@-]*[\\/])(?:[\p{L}\p{N}\p{M}_.'@-]|\\ |[\\/])*[\p{L}\p{N}\p{M}_.@-]+(?::\d+(?::\d+)?|\(\d+(?:,\s*\d+)?\)|#[Ll]\d+(?:-[Ll]?\d+|[Cc]\d+)?)?/gu;
  const SCP_PREFIX = /(?:^|\s)[\p{L}\p{N}_.-]+@[\p{L}\p{N}_.-]+:$/u;
  let pathMatch: RegExpExecArray | null;
  while ((pathMatch = PATH_PATTERN.exec(line)) !== null) {
    const full = pathMatch[0].replace(/(?<=[\p{L}\p{N}\p{M}_@-])[.,;:!?]+$/u, "");
    const start = pathMatch.index;
    const end = start + full.length;
    if (SCP_PREFIX.test(line.slice(0, start))) {
      if (targetCharIndex >= start && targetCharIndex < end) return null;
      continue;
    }
    if (targetCharIndex >= start && targetCharIndex < end) {
      const unescaped = full.replace(/\\ /g, " ");
      const candidate = parseFilePathCandidate(unescaped, allowUnc);
      if (candidate) return candidate;
    }
  }

  // 5. Fallback: single file names with known extensions (e.g. package.json:12)
  const SINGLE_FILE_PATTERN =
    /[\p{L}\p{N}\p{M}_.'-][\p{L}\p{N}\p{M}_.'@-]*\.[a-zA-Z0-9_-]+(?::\d+(?::\d+)?|\(\d+(?:,\s*\d+)?\)|#[Ll]\d+(?:-[Ll]?\d+|[Cc]\d+)?)?/gu;
  let fileMatch: RegExpExecArray | null;
  while ((fileMatch = SINGLE_FILE_PATTERN.exec(line)) !== null) {
    const full = fileMatch[0];
    const start = fileMatch.index;
    const end = start + full.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      const candidate = parseFilePathCandidate(full, allowUnc);
      if (candidate) return candidate;
    }
  }

  // 6. Bare extensionless filenames (e.g. Dockerfile, Makefile:12)
  const BARE_NAME_PATTERN = /\b[a-zA-Z][a-zA-Z0-9._-]*(?::\d+(?::\d+)?)?\b/g;
  let bareMatch: RegExpExecArray | null;
  while ((bareMatch = BARE_NAME_PATTERN.exec(line)) !== null) {
    const full = bareMatch[0];
    const start = bareMatch.index;
    const end = start + full.length;
    if (targetCharIndex >= start && targetCharIndex < end) {
      const candidate = parseFilePathCandidate(full, allowUnc);
      if (candidate) return candidate;
    }
  }

  return null;
}

/** Every character of a row with the grid cells it occupies, honouring per-run `cells`. */
function cellSpans(runs: readonly GridRunLike[]): { char: string; cell: number; width: number }[] {
  const spans: { char: string; cell: number; width: number }[] = [];
  let cell = 0;
  for (const run of runs) {
    const runChars = Array.from(run.text);
    let estimated = 0;
    for (const ch of runChars) estimated += estimateCharCellWidth(ch);
    const scale = run.cells !== undefined && estimated > 0 ? run.cells / estimated : 1;
    for (const char of runChars) {
      const width = estimateCharCellWidth(char) * scale;
      spans.push({ char, cell, width });
      cell += width;
    }
  }
  return spans;
}

/** The UTF-16 range of a row's text covered by the inclusive cell columns `startCol..endCol`. */
export function charRangeAtCells(
  runs: readonly GridRunLike[],
  startCol: number,
  endCol: number,
): { startChar: number; endChar: number } | null {
  let offset = 0;
  let startChar: number | null = null;
  let endChar = 0;
  for (const span of cellSpans(runs)) {
    const next = offset + span.char.length;
    if (span.cell + span.width > startCol && span.cell <= endCol) {
      startChar ??= offset;
      endChar = next;
    }
    offset = next;
  }
  return startChar === null ? null : { startChar, endChar };
}

/**
 * The soft-wrapped logical line through `lines[row]`, with `col` moved into it. Wrapped rows are
 * padded to `cols`, because frames drop trailing blanks that still separate words.
 */
export function joinWrappedRow(
  lines: readonly { readonly runs: readonly GridRunLike[]; readonly wrapped?: boolean }[],
  row: number,
  cols: number,
  col: number,
): { runs: readonly GridRunLike[]; col: number } {
  let first = row;
  while (first > 0 && lines[first - 1]?.wrapped) first -= 1;
  const runs: GridRunLike[] = [];
  let joinedCol = col;
  for (let index = first; index < lines.length; index++) {
    const line = lines[index];
    runs.push(...line.runs);
    if (!line.wrapped) break;
    const used = cellSpans(line.runs).reduce((end, span) => end + span.width, 0);
    const pad = Math.max(0, cols - used);
    if (pad > 0) runs.push({ text: " ".repeat(pad), cells: pad });
    if (index < row) joinedCol += used + pad;
  }
  return { runs, col: joinedCol };
}

/**
 * Resolves a token (URL or file reference) at visual grid column `col` across a row's GridRuns.
 * Accounts for per-run `cells` overrides and wide characters.
 */
export function tokenAtCell(runs: readonly GridRunLike[], col: number): TerminalParsedToken | null {
  if (col < 0) return null;
  const spans = cellSpans(runs);
  const chars = spans.map((span) => span.char);
  const hit = spans.findIndex((span) => col >= span.cell && col < span.cell + span.width);
  if (hit < 0) return null;
  const line = chars.join("");
  // Map hit char index back to gridColToCharIndex's coordinate system
  const approxGridCol = charIndexToGridCol(line, hit);
  const resolved = resolveTokenAtCol(line, approxGridCol);
  if (resolved) return resolved;

  // Fallback for single-token-break-bounded tokens (e.g. file:// URLs)
  if (TOKEN_BREAK.test(chars[hit])) return null;
  let start = hit;
  while (start > 0 && !TOKEN_BREAK.test(chars[start - 1])) start -= 1;
  let end = hit + 1;
  while (end < chars.length && !TOKEN_BREAK.test(chars[end])) end += 1;
  return parseFilePathCandidate(chars.slice(start, end).join(""));
}

/**
 * File-only convenience wrapper around `tokenAtCell`.
 */
export function fileLinkAtCell(runs: readonly GridRunLike[], col: number): TerminalFileLink | null {
  const token = tokenAtCell(runs, col);
  if (!token || token.type !== "file") return null;
  return {
    path: token.path,
    ...(token.line !== undefined ? { line: token.line } : {}),
    ...(token.col !== undefined ? { col: token.col } : {}),
  };
}
