// What the app and its own viewer pages say to each other. Used on both sides, so it knows neither
// React Native nor the DOM.

/** Where a page gets the bytes of a file: read by ranges from the loopback proxy, or carried along. */
export type PageSource = Readonly<{ url: string } | { base64: string; mediaType: string }>;

export type PageDocument = Readonly<
  | { kind: "text"; text: string; name: string; language: string | null; line: number | null }
  | { kind: "markdown"; text: string }
  | { kind: "html"; text: string }
  | { kind: "csv"; text: string; name: string }
  | { kind: "notebook"; text: string }
  | { kind: "image"; source: PageSource; name: string }
  | { kind: "audio" | "video"; source: PageSource; name: string }
  | { kind: "pdf"; source: PageSource }
>;

/** What the page draws with. The app's theme decides, so a page never picks a color of its own. */
export type PageLook = Readonly<{
  scheme: "light" | "dark";
  colors: Readonly<Record<string, string>>;
  /** The size of body text in CSS pixels, which follows the phone's text size. */
  fontSize: number;
  bottomInset: number;
  words: PageWords;
}>;

/** The few sentences a page itself has to show. */
export type PageWords = Readonly<{
  imageFailed: string;
  input: string;
  output: string;
  showOutput: string;
  hideOutput: string;
  copyCode: string;
  expandImage: string;
  closeImage: string;
  copyRow: string;
  sortColumn: string;
  resizeColumn: string;
  rowNumber: string;
}>;

export type PageCommand = Readonly<
  | { do: "look"; look: PageLook }
  | { do: "find"; query: string; step: 0 | 1 | -1 }
  | { do: "jump"; id: string }
  | { do: "line"; line: number }
  | { do: "wrap"; on: boolean }
  | { do: "raw"; on: boolean }
  | { do: "allRows" }
  | { do: "zoom"; to: "in" | "out" | "fit" | "actual" }
  | { do: "rotate" }
  | { do: "checkerboard"; on: boolean }
  | { do: "copyImage" }
  | { do: "speed"; rate: number }
  | { do: "loop"; on: boolean }
  | { do: "snapshot" }
  | { do: "fullscreen" }
  | { do: "page"; number: number }
  | { do: "closeOverlay" }
  | { do: "asset"; id: number; asset: { base64: string; mediaType: string } | { error: string } }
>;

export type Heading = Readonly<{ id: string; text: string; level: number }>;

export type PageEvent = Readonly<
  | { on: "ready" }
  | { on: "outline"; headings: readonly Heading[] }
  | { on: "found"; query: string; count: number; index: number; more: boolean }
  | { on: "rows"; shown: number; total: number }
  | { on: "cell"; value: string; row: number; column: number }
  | { on: "pages"; number: number; count: number }
  | { on: "overlay"; open: boolean }
  | { on: "link"; href: string }
  | { on: "asset"; id: number; chain: readonly string[] }
  | { on: "copy"; text: string; what: "code" | "row" }
  | { on: "picture"; base64: string; what: "image" | "frame" }
  | { on: "html"; html: string; skipped: readonly string[] }
  | { on: "failed"; what: "file" | "image" | "frame" | "fullscreen" | "password"; detail: string }
>;

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);
const isText = (value: unknown): value is string => typeof value === "string";
const isCount = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const isTexts = (value: unknown): value is string[] => Array.isArray(value) && value.every(isText);
const isHeading = (value: unknown): value is Heading => isRecord(value) && isText(value.id) && isText(value.text) && isCount(value.level);

/** Reads a message of a page. Anything the page has no reason to send is dropped. */
export function parsePageEvent(raw: string): PageEvent | null {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
  if (!isRecord(value)) return null;
  const v = value;
  switch (v.on) {
    case "ready":
      return { on: "ready" };
    case "outline":
      return Array.isArray(v.headings) && v.headings.every(isHeading) ? { on: "outline", headings: v.headings } : null;
    case "found":
      return isText(v.query) && isCount(v.count) && isCount(v.index) ? { on: "found", query: v.query, count: v.count, index: v.index, more: v.more === true } : null;
    case "rows":
      return isCount(v.shown) && isCount(v.total) ? { on: "rows", shown: v.shown, total: v.total } : null;
    case "cell":
      return isText(v.value) && isCount(v.row) && isCount(v.column) ? { on: "cell", value: v.value, row: v.row, column: v.column } : null;
    case "pages":
      return isCount(v.number) && isCount(v.count) ? { on: "pages", number: v.number, count: v.count } : null;
    case "overlay":
      return { on: "overlay", open: v.open === true };
    case "link":
      return isText(v.href) ? { on: "link", href: v.href } : null;
    case "asset":
      return isCount(v.id) && isTexts(v.chain) && v.chain.length > 0 ? { on: "asset", id: v.id, chain: v.chain } : null;
    case "copy":
      return isText(v.text) && (v.what === "code" || v.what === "row") ? { on: "copy", text: v.text, what: v.what } : null;
    case "picture":
      return isText(v.base64) && (v.what === "image" || v.what === "frame") ? { on: "picture", base64: v.base64, what: v.what } : null;
    case "html":
      return isText(v.html) && isTexts(v.skipped) ? { on: "html", html: v.html, skipped: v.skipped } : null;
    case "failed":
      switch (v.what) {
        case "file":
        case "image":
        case "frame":
        case "fullscreen":
        case "password":
          return { on: "failed", what: v.what, detail: isText(v.detail) ? v.detail : "" };
        default:
          return null;
      }
    default:
      return null;
  }
}
