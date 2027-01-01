// What the controls around a viewer show. The page draws; this remembers what was asked of it.
import type { Heading, PageDocument, PageEvent } from "./protocol";
import type { Found } from "./FindBar";

export type ViewerState = Readonly<{
  /** The source of a document that is usually shown drawn. */
  source: boolean;
  raw: boolean;
  wrapped: boolean;
  checkerboard: boolean;
  loop: boolean;
  speed: number;
  finding: boolean;
  found: Found | null;
  headings: readonly Heading[];
  rows: { shown: number; total: number } | null;
  cell: { value: string; row: number; column: number } | null;
  pages: { number: number; count: number } | null;
  /** HTML with its files put in, ready to be shown apart from the app. */
  html: { html: string; skipped: readonly string[] } | null;
  overlay: boolean;
}>;

export const initialViewer: ViewerState = {
  source: false,
  raw: false,
  wrapped: false,
  checkerboard: false,
  loop: false,
  speed: 1,
  finding: false,
  found: null,
  headings: [],
  rows: null,
  cell: null,
  pages: null,
  html: null,
  overlay: false,
};

export type ViewerAction =
  | { type: "page"; event: PageEvent }
  | { type: "source"; on: boolean }
  | { type: "toggle"; name: "raw" | "wrapped" | "checkerboard" | "loop" }
  | { type: "speed"; rate: number }
  | { type: "finding"; on: boolean }
  | { type: "closeCell" }
  | { type: "reset" };

export function viewerReducer(state: ViewerState, action: ViewerAction): ViewerState {
  switch (action.type) {
    case "page":
      return afterEvent(state, action.event);
    case "source":
      // Another page starts, which knows nothing of the last one.
      return { ...initialViewer, source: action.on };
    case "toggle":
      return { ...state, [action.name]: !state[action.name] };
    case "speed":
      return { ...state, speed: action.rate };
    case "finding":
      return { ...state, finding: action.on, found: null };
    case "closeCell":
      return { ...state, cell: null };
    case "reset":
      return initialViewer;
  }
}

function afterEvent(state: ViewerState, event: PageEvent): ViewerState {
  switch (event.on) {
    case "outline":
      return { ...state, headings: event.headings };
    case "found":
      return { ...state, found: { count: event.count, index: event.index, more: event.more } };
    case "rows":
      return { ...state, rows: { shown: event.shown, total: event.total } };
    case "cell":
      return { ...state, cell: { value: event.value, row: event.row, column: event.column } };
    case "pages":
      return { ...state, pages: { number: event.number, count: event.count } };
    case "html":
      return { ...state, html: { html: event.html, skipped: event.skipped } };
    case "overlay":
      return { ...state, overlay: event.open };
    case "ready":
    case "link":
    case "asset":
    case "copy":
    case "picture":
    case "failed":
      return state;
  }
}

export const SPEEDS = [0.5, 0.75, 1, 1.25, 1.5, 2] as const;

/** The document the page is given: the file itself or, when asked for, its source. */
export function shownDocument(document: PageDocument, name: string, source: boolean): PageDocument {
  if (!source || (document.kind !== "markdown" && document.kind !== "html")) return document;
  return { kind: "text", text: document.text, name, language: document.kind, line: null };
}

export const canFind = ({ kind }: PageDocument): boolean => kind === "text" || kind === "markdown" || kind === "csv" || kind === "notebook" || kind === "pdf";
export const hasSource = ({ kind }: PageDocument): boolean => kind === "markdown" || kind === "html";
