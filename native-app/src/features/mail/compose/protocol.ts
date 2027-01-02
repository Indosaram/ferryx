// What the app and the editor page tell each other. The page has no network and runs only Ferryx's script.
import type { QuoteSource, SignatureBody } from "../../../../../packages/mail-editor/src/types";

export const MARKS = ["bold", "italic", "strike", "bulletList", "orderedList", "blockquote"] as const;
export type Mark = (typeof MARKS)[number];

export type EditorLook = { scheme: "light" | "dark"; fontSize: number; colors: Record<"screen" | "text" | "textSecondary" | "border" | "link", string>; placeholder: string; label: string };

/** A body that was written before is complete. Otherwise the page puts the signature and the quote below the text. */
export type EditorStart = { html: string } | { text: string; signature: SignatureBody | null; quote: QuoteSource | null };

export type EditorCommand =
  | { do: "mark"; mark: Mark }
  | { do: "undo" | "redo" | "focus" }
  /** Null takes the link away. */
  | { do: "link"; href: string | null }
  | { do: "image"; src: string; alt: string }
  | { do: "signature"; signature: SignatureBody | null }
  /** Replaces what the person wrote, above the signature and the quote. */
  | { do: "template"; body: SignatureBody }
  /** Only while the person's text is still `was`. */
  | { do: "rewrite"; was: string; text: string }
  /** Plain text keeps no formatting. */
  | { do: "plain"; on: boolean }
  | { do: "look"; look: EditorLook }
  /** Answered by `content` with the same id. */
  | { do: "tell"; id: number };

/** `own` is what the person wrote, without the signature and the quote. */
export type EditorContent = { html: string; text: string; own: string };

export type EditorEvent =
  | { on: "ready" }
  | ({ on: "content"; id?: number } & EditorContent)
  | { on: "state"; active: Mark[]; link: string | null; undo: boolean; redo: boolean }
  | { on: "focus"; focused: boolean }
  /** The text was changed before its new version came. */
  | { on: "rewriteRefused" }
  | { on: "failed" };

export function parseEditorEvent(raw: string): EditorEvent | null {
  try {
    const event = JSON.parse(raw) as EditorEvent | null;
    return event && typeof event === "object" && typeof event.on === "string" ? event : null;
  } catch {
    return null;
  }
}
