import { estimateCellWidth, type GridRun } from "./terminalGridProtocol";

/** A file reference found in terminal text: the path as printed, plus an optional 1-based line. */
export type TerminalFileLink = {
  readonly path: string;
  readonly line?: number;
};

// Characters that end a path token. Quotes and brackets wrap paths in compiler, grep and git
// output (`'src/a.ts'`, `(README.md)`), so they are never part of the path itself.
const TOKEN_BREAK = /[\s"'`()[\]{}<>|,;]/u;
const TRAILING_PUNCTUATION = /[.:!?]+$/u;
const LINE_SUFFIX = /^(.*?):(\d+)(?::\d+)?$/u;
const HASH_LINE_SUFFIX = /^(.*?)#L(\d+)(?:C\d+)?(?:-L?\d+(?:C\d+)?)?$/iu;
const FILE_URL = /^file:\/\/([^/?#]*)(.*)$/iu;
const URL_SCHEME = /^[a-z][a-z0-9+.-]*:\/\//iu;
// eslint-disable-next-line no-control-regex
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/;
const MAX_LINE_U32 = 0xffff_ffff;
// A first segment shaped like a host name (`github.com/org/repo`, `www.example.org/x`) is a URL
// without its scheme, never a file under the session root.
const HOST_SEGMENT = /^(?:www\.)?[a-z0-9-]+(?:\.[a-z0-9-]+)*\.(?:com|org|net|io|dev|app|ai|co|me|sh|gg|xyz|edu|gov|info|biz|us|uk|de|jp|kr|cn|ru|fr|eu)$/iu;
// A bare name (no directory) is only a file when its extension is a source or document type.
// `.js` is left out on purpose: bare `node.js`, `next.js`, `three.js` are prose names of
// frameworks, while a real script is printed with its directory (`src/index.js`, `./a.js`).
const BARE_FILE_EXTENSIONS = new Set([
  "md", "mdx", "markdown", "txt", "rst", "adoc", "rs", "ts", "tsx", "mts", "cts", "jsx", "mjs", "cjs",
  "py", "pyi", "go", "rb", "java", "kt", "kts", "swift", "c", "h", "cc", "cpp", "cxx", "hpp", "hh",
  "cs", "m", "mm", "php", "sh", "bash", "zsh", "fish", "ps1", "toml", "yaml", "yml", "json", "jsonc",
  "json5", "lock", "xml", "html", "htm", "css", "scss", "sass", "less", "vue", "svelte", "sql",
  "proto", "gradle", "cmake", "mk", "ini", "cfg", "conf", "env", "log", "csv", "tsv", "diff", "patch",
  "lua", "zig", "dart", "ex", "exs", "erl", "hs", "ml", "scala", "clj", "nix", "tf", "graphql", "gql",
  "ipynb",
]);
// Unambiguous extensionless project filenames commonly printed in compiler, git and shell output.
const BARE_FILENAMES = new Set([
  "dockerfile", "makefile", "gnumakefile", "justfile", "gemfile", "rakefile", "procfile",
  "brewfile", "vagrantfile",
]);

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

/**
 * The file reference that covers grid column `col` of a row, or null. A path needs a directory
 * separator or a file extension; URLs, `~` paths (the computer cannot expand them for a read) and
 * bare numbers like `1.2` are not files.
 */
export function fileLinkAtCell(runs: readonly GridRun[], col: number): TerminalFileLink | null {
  if (col < 0) return null;
  const chars: string[] = [];
  let hit = -1;
  let cell = 0;
  for (const run of runs) {
    const runChars = Array.from(run.text);
    const estimated = estimateCellWidth(run.text);
    const scale = run.cells !== undefined && estimated > 0 ? run.cells / estimated : 1;
    for (const char of runChars) {
      const width = estimateCellWidth(char) * scale;
      if (hit < 0 && col >= cell && col < cell + width) hit = chars.length;
      chars.push(char);
      cell += width;
    }
  }
  if (hit < 0 || TOKEN_BREAK.test(chars[hit])) return null;
  let start = hit;
  while (start > 0 && !TOKEN_BREAK.test(chars[start - 1])) start -= 1;
  let end = hit + 1;
  while (end < chars.length && !TOKEN_BREAK.test(chars[end])) end += 1;
  return parseFileLinkToken(chars.slice(start, end).join(""));
}

function isUncOrRemotePath(value: string): boolean {
  return value.startsWith("//") || value.startsWith("\\\\") || /^\/\\/.test(value);
}

/** One whitespace-free token read as a file reference (`src/a.ts:12:4` -> path + line), or null. */
export function parseFileLinkToken(token: string): TerminalFileLink | null {
  let raw = token;
  if (isUncOrRemotePath(raw)) return null;
  let line: number | undefined;
  const fileUrl = FILE_URL.exec(raw);
  const isFileUrl = fileUrl !== null;
  if (fileUrl) {
    const host = fileUrl[1] ?? "";
    if (host !== "" && host.toLowerCase() !== "localhost") return null;
    raw = (fileUrl[2] ?? "").replace(TRAILING_PUNCTUATION, "");
    if (isUncOrRemotePath(raw)) return null;
    const hashIdx = raw.indexOf("#");
    if (hashIdx >= 0) {
      const fragment = raw.slice(hashIdx);
      raw = raw.slice(0, hashIdx);
      const hashMatch = HASH_LINE_SUFFIX.exec(fragment);
      if (hashMatch) line = parsePositiveU32(hashMatch[2]);
    }
  } else if (URL_SCHEME.test(raw) || /^[^\\/]*@[^\\/]*[.:]/u.test(raw)) {
    // `user@host:path`, e-mail addresses and non-file URLs name another machine or resource.
    return null;
  }
  if (raw.includes("?")) return null;
  let text = raw.replace(TRAILING_PUNCTUATION, "");
  if (!isFileUrl) {
    const hashSuffix = HASH_LINE_SUFFIX.exec(text);
    if (hashSuffix) {
      text = hashSuffix[1];
      line = parsePositiveU32(hashSuffix[2]);
    } else if (text.includes("#")) {
      // Unmatched `#` in terminal text (e.g. `org/repo#123`, `Makefile#2`) is an issue/anchor ref.
      return null;
    }
  }
  const suffix = LINE_SUFFIX.exec(text);
  if (suffix) {
    text = suffix[1];
    line = parsePositiveU32(suffix[2]) ?? line;
  }
  if (isFileUrl) {
    text = decodePercentTolerant(text);
    if (/^\/[A-Za-z]:[\\/]/u.test(text)) text = text.slice(1);
  }
  text = text.replace(TRAILING_PUNCTUATION, "");
  if (text === "" || CONTROL_CHARS.test(text) || text.startsWith("~") || isUncOrRemotePath(text)) return null;
  const colonCheck = /^[A-Za-z]:[\\/]/u.test(text) ? text.slice(2) : text;
  if (colonCheck.includes(":")) return null;
  const name = text.split(/[\\/]/u).pop() ?? "";
  if (name === "" || /^[\d.]+$/u.test(name)) return null;
  if (/[\\/]/u.test(text)) {
    if (HOST_SEGMENT.test(text.split(/[\\/]/u)[0])) return null;
  } else {
    const lower = name.toLowerCase();
    const dot = name.lastIndexOf(".");
    const hasKnownExt = dot > 0 && BARE_FILE_EXTENSIONS.has(name.slice(dot + 1).toLowerCase());
    if (!hasKnownExt && !BARE_FILENAMES.has(lower)) return null;
  }
  return line === undefined ? { path: text } : { path: text, line };
}
