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
const URL_SCHEME = /^[a-z][a-z0-9+.-]*:\/\//iu;
const FILE_EXTENSION = /\.[A-Za-z0-9_-]{1,12}$/u;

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

/** One whitespace-free token read as a file reference (`src/a.ts:12:4` -> path + line), or null. */
export function parseFileLinkToken(token: string): TerminalFileLink | null {
  if (URL_SCHEME.test(token)) return null;
  let text = token.replace(TRAILING_PUNCTUATION, "");
  let line: number | undefined;
  const suffix = LINE_SUFFIX.exec(text);
  if (suffix) {
    text = suffix[1];
    const parsed = Number.parseInt(suffix[2], 10);
    if (parsed > 0) line = parsed;
  }
  text = text.replace(TRAILING_PUNCTUATION, "");
  if (text === "" || text.startsWith("~") || (text.includes(":") && !/^[A-Za-z]:[\\/]/u.test(text))) return null;
  const name = text.split(/[\\/]/u).pop() ?? "";
  if (name === "" || /^[\d.]+$/u.test(name)) return null;
  if (!/[\\/]/u.test(text) && !FILE_EXTENSION.test(name)) return null;
  return line === undefined ? { path: text } : { path: text, line };
}
