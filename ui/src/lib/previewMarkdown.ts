/**
 * Read-only preview document helpers (plan task 3).
 *
 * Pure functions only: URL trust decisions, Unicode-scalar caret math, literal
 * search and the mdast transform that turns raw HTML into inert literal text.
 * `FilePreviewText.tsx` is the only renderer; nothing here touches the DOM,
 * React or Tauri, so every rule below is directly testable.
 *
 * Trust model: the renderer never fabricates a filesystem URL. Relative targets
 * are handed to the parent capability (which re-validates containment in the
 * backend); everything else is refused here, before it can reach the DOM.
 */

export type PreviewRejectionReason =
  | "unsafe-scheme"
  | "remote"
  | "absolute-path"
  | "traversal"
  | "empty";

export type PreviewLink =
  | { kind: "external"; url: string }
  | { kind: "document"; relativePath: string }
  | { kind: "fragment"; id: string }
  | { kind: "rejected"; reason: PreviewRejectionReason; raw: string };

/**
 * Whitespace and C0/C1 controls are stripped before scheme sniffing because
 * WebViews ignore them too: `java\tscript:` navigates, so it must be refused.
 */
function schemeCandidate(value: string): string {
  // eslint-disable-next-line no-control-regex
  return value.replace(/[\u0000-\u0020\u007f-\u009f]/g, "");
}

const SCHEME_PATTERN = /^([a-z][a-z0-9+.-]*):/i;
const WINDOWS_DRIVE_PATTERN = /^[a-z]:[\\/]/i;

/** Percent-decoding is tolerant: an invalid sequence keeps its literal form. */
function decodeLoosely(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function hasTraversalSegment(value: string): boolean {
  const decoded = decodeLoosely(value);
  return decoded
    .split(/[\\/]/)
    .some((segment) => segment === ".." || segment === "..." || segment.trim() === "..");
}

type RelativeVerdict =
  | { ok: true; relativePath: string }
  | { ok: false; reason: PreviewRejectionReason };

/** Shared refusal ladder for anchors; order is significant. */
function classifyRelativeTarget(raw: string): RelativeVerdict | "external" {
  const cleaned = schemeCandidate(raw);
  if (cleaned.length === 0) return { ok: false, reason: "empty" };
  if (WINDOWS_DRIVE_PATTERN.test(cleaned)) return { ok: false, reason: "absolute-path" };

  const scheme = SCHEME_PATTERN.exec(cleaned);
  if (scheme) {
    const protocol = scheme[1].toLowerCase();
    if (protocol === "http" || protocol === "https") {
      return "external";
    }
    return { ok: false, reason: "unsafe-scheme" };
  }

  if (cleaned.startsWith("//")) return { ok: false, reason: "remote" };
  if (cleaned.startsWith("/") || cleaned.startsWith("\\")) return { ok: false, reason: "absolute-path" };
  if (hasTraversalSegment(cleaned)) return { ok: false, reason: "traversal" };
  return { ok: true, relativePath: raw.trim() };
}

/**
 * Decides what a Markdown anchor may do. http(s) opens externally on explicit
 * click, `#fragment` scrolls inside the rendered document, a relative path
 * becomes a new preview request, and everything else is refused.
 */
export function classifyPreviewLink(href: string): PreviewLink {
  const trimmed = href.trim();
  if (trimmed.startsWith("#")) {
    // Keep spaces here: only the slug rules may collapse them.
    return { kind: "fragment", id: previewAnchorId(decodeLoosely(trimmed.slice(1))) };
  }

  const verdict = classifyRelativeTarget(href);
  if (verdict === "external") return { kind: "external", url: href.trim() };
  if (!verdict.ok) return { kind: "rejected", reason: verdict.reason, raw: href };
  return { kind: "document", relativePath: verdict.relativePath };
}

/** Splits on LF, CRLF and lone CR; a trailing break yields a final empty line. */
export function splitPreviewLines(text: string): string[] {
  return text.split(/\r\n|\r|\n/);
}

export type PreviewCaret = {
  readonly line: number;
  readonly column: number;
  /** UTF-16 offset of the column inside its line, for DOM range math. */
  readonly offset: number;
  readonly clamped: boolean;
};

/**
 * Clamps a 1-based line/column target onto the document. Columns count Unicode
 * scalars (so an astral emoji is one column), and any clamp is reported so the
 * renderer can show it instead of silently lying about the location.
 */
export function clampPreviewTarget(
  target: { readonly line: number; readonly col: number | null },
  lines: readonly string[],
): PreviewCaret {
  const lineCount = Math.max(lines.length, 1);
  let clamped = false;

  let line = Number.isFinite(target.line) ? Math.trunc(target.line) : 1;
  if (line < 1) {
    line = 1;
    clamped = true;
  }
  if (line > lineCount) {
    line = lineCount;
    clamped = true;
  }

  const scalars = Array.from(lines[line - 1] ?? "");
  const maxColumn = scalars.length + 1;
  let column = 1;
  if (target.col != null) {
    column = Number.isFinite(target.col) ? Math.trunc(target.col) : 1;
    if (column < 1) {
      column = 1;
      clamped = true;
    }
    if (column > maxColumn) {
      column = maxColumn;
      clamped = true;
    }
  }

  const offset = scalars.slice(0, column - 1).join("").length;
  return { line, column, offset, clamped };
}

export type PreviewMatch = { readonly line: number; readonly start: number; readonly end: number };

export type PreviewSearchOptions = {
  readonly caseSensitive?: boolean;
  readonly regex?: boolean;
};

/** Returns true when `regex` is enabled and `query` fails to compile as a RegExp. */
export function isInvalidSearchRegex(query: string, regex: boolean): boolean {
  if (!regex || query.trim().length === 0) return false;
  try {
    new RegExp(query);
    return false;
  } catch {
    return true;
  }
}

export const MAX_SEARCH_MATCHES = 5_000;

/**
 * Non-overlapping document search. Defaults to literal case-insensitive search
 * (never compiles a regex unless `options.regex === true`). Case folding is
 * skipped for any line whose lowercase form changes length so offsets stay exact.
 * Capped at `MAX_SEARCH_MATCHES` so broad queries cannot freeze the webview.
 */
export function findPreviewMatches(
  lines: readonly string[],
  query: string,
  options: PreviewSearchOptions = {},
): PreviewMatch[] {
  if (query.trim().length === 0) return [];
  const matches: PreviewMatch[] = [];
  const caseSensitive = options.caseSensitive === true;

  if (options.regex) {
    let pattern: RegExp;
    try {
      pattern = new RegExp(query, caseSensitive ? "g" : "gi");
    } catch {
      return [];
    }
    for (let index = 0; index < lines.length && matches.length < MAX_SEARCH_MATCHES; index += 1) {
      const line = lines[index]!;
      pattern.lastIndex = 0;
      let hit: RegExpExecArray | null;
      while ((hit = pattern.exec(line)) !== null && matches.length < MAX_SEARCH_MATCHES) {
        const len = hit[0].length;
        if (len === 0) {
          pattern.lastIndex += 1;
          if (pattern.lastIndex > line.length) break;
          continue;
        }
        matches.push({ line: index, start: hit.index, end: hit.index + len });
      }
    }
    return matches;
  }

  const loweredQuery = query.toLowerCase();

  for (let index = 0; index < lines.length && matches.length < MAX_SEARCH_MATCHES; index += 1) {
    const line = lines[index]!;
    const useFold = !caseSensitive && line.toLowerCase().length === line.length;
    const haystack = useFold ? line.toLowerCase() : line;
    const needle = useFold ? loweredQuery : query;
    if (needle.length === 0) continue;
    let from = 0;
    while (matches.length < MAX_SEARCH_MATCHES) {
      const start = haystack.indexOf(needle, from);
      if (start < 0) break;
      matches.push({ line: index, start, end: start + needle.length });
      from = start + needle.length;
    }
  }

  return matches;
}

export type MdastNode = { type: string; value?: string; children?: MdastNode[] };

const BLOCK_PARENTS = new Set(["root", "blockquote", "listItem", "footnoteDefinition"]);

const LINE_BREAK_TAG = /^<br\s*\/?>$/i;
const IMAGE_TAG = /<img\b(?:[^>"']|"[^"]*"|'[^']*')*>/gi;
/** The layout wrappers a README puts around a logo; they carry no content of their own. */
const IMAGE_WRAPPER_TAG = /<\/?(?:p|div|center)\b(?:[^>"']|"[^"]*"|'[^']*')*>/gi;

function imageAttribute(tag: string, name: string): string | null {
  const match = new RegExp(`\\s${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s"'>]+))`, "i").exec(tag);
  const value = match?.[1] ?? match?.[2] ?? match?.[3];
  return value === undefined
    ? null
    : value.replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&amp;/g, "&").trim();
}

/** Markdown images for HTML that holds nothing but `<img>` tags; null for any other HTML. */
function htmlImages(value: string): MdastNode[] | null {
  const tags = value.match(IMAGE_TAG);
  // A tag that carries a handler is shown as text, like any other active HTML.
  if (!tags || tags.some((tag) => /[\s"'/]on\w+\s*=/i.test(tag))) return null;
  if (value.replace(IMAGE_TAG, "").replace(IMAGE_WRAPPER_TAG, "").trim()) return null;
  const images = tags.map((tag) => {
    const width = imageAttribute(tag, "width");
    return {
      type: "image",
      url: imageAttribute(tag, "src") ?? "",
      alt: imageAttribute(tag, "alt") ?? "",
      ...(width && /^\d+(?:px)?$/.test(width) ? { data: { hProperties: { width: Number.parseInt(width, 10) } } } : {}),
    } as MdastNode;
  });
  return images.every((image) => (image as { url?: string }).url) ? images : null;
}

/**
 * remark plugin body: rewrites every `html` node into literal text so raw HTML
 * is shown, never mounted. A bare `<br>` (the only way to break a table cell)
 * becomes a Markdown line break, and an `<img>` becomes a Markdown image, which
 * takes the same path as `![]()`. Combined with react-markdown's default (no
 * `rehype-raw`), no author-supplied element or script can ever reach the DOM.
 */
export function literalizeHtmlNodes(tree: unknown): void {
  const node = tree as MdastNode | null;
  if (!node || typeof node !== "object" || !Array.isArray(node.children)) return;

  const inBlockContext = BLOCK_PARENTS.has(node.type);
  node.children = node.children.flatMap((child) => {
    if (child && child.type === "html") {
      const value = child.value ?? "";
      const images = htmlImages(value);
      if (images) return inBlockContext ? [{ type: "paragraph", children: images }] : images;
      const text: MdastNode = LINE_BREAK_TAG.test(value.trim()) ? { type: "break" } : { type: "text", value };
      return inBlockContext ? { type: "paragraph", children: [text] } : text;
    }
    literalizeHtmlNodes(child);
    return child;
  });
}

/** remark plugin: `remarkPlugins={[remarkGfm, remarkLiteralHtml]}`. */
export function remarkLiteralHtml() {
  return (tree: unknown) => {
    literalizeHtmlNodes(tree);
  };
}

/**
 * Heading slug used for in-document fragment links. Letters and numbers of any
 * script survive, so Hangul or CJK headings stay linkable.
 */
export function previewAnchorId(text: string): string {
  return text
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s+/g, "-");
}
