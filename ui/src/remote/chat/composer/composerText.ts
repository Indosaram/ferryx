/** Pure helpers and timings shared by the composer and its parts. */

/** How long the send button must be held before the scheduled-send menu opens. */
export const SEND_LONG_PRESS_MS = 500;

/** How long a first tap on Stop stays armed on a touch screen before it needs arming again. */
export const STOP_ARM_MS = 3000;

export interface SlashSpan {
  readonly start: number;
  readonly token: string;
}

export function slashTokenAt(value: string, caret: number): SlashSpan | null {
  const at = Number.isFinite(caret) ? Math.min(Math.max(0, Math.trunc(caret)), value.length) : value.length;
  const match = /(?:^|\s)(\/[^\s]*)$/.exec(value.slice(0, at));
  if (!match?.[1]) return null;
  return { start: at - match[1].length, token: match[1] };
}

export function slashCommandText(name: string): string {
  const bare = name.replace(/^\/+/, "").trim();
  return bare.length === 0 ? "/" : `/${bare} `;
}

export function slashNameMatches(name: string, token: string): boolean {
  const bare = name.replace(/^\/+/, "").toLowerCase();
  const typed = token.replace(/^\/+/, "").toLowerCase();
  return bare.startsWith(typed);
}

/** A held message named in a button's label: enough to tell rows apart, never a whole paragraph. */
export function heldName(text: string): string {
  const flat = text.replace(/\s+/g, " ").trim();
  return flat.length > 40 ? `${flat.slice(0, 39)}…` : flat;
}

export function coarsePointer(): boolean {
  return typeof window !== "undefined" && window.matchMedia?.("(pointer: coarse)").matches === true;
}

/** The keyboard shape the textarea produces; React events satisfy it structurally. */
export type SurfaceKeyEvent = {
  readonly key: string;
  readonly shiftKey: boolean;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly altKey: boolean;
  readonly keyCode?: number;
  readonly isComposing?: boolean;
  readonly preventDefault: () => void;
};

export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/**
 * Cmd/Ctrl+Shift+V keeps a large paste editable instead of attaching it. A browser's paste
 * event carries no modifier keys and React's synthetic event drops them too, so the chord is
 * read from the keydown that always precedes the paste (and from the event itself when a test
 * or a future browser does report it).
 */
export function keepsPasteEditable(event: unknown, chordFromKeydown: boolean): boolean {
  if (chordFromKeydown) return true;
  const parts = [event, (event as { nativeEvent?: unknown } | null)?.nativeEvent];
  for (const part of parts) {
    const chord = part as { metaKey?: boolean; ctrlKey?: boolean; shiftKey?: boolean } | null | undefined;
    if (chord && (chord.metaKey === true || chord.ctrlKey === true) && chord.shiftKey === true) return true;
  }
  return false;
}
