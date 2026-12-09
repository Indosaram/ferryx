import { useCallback, useSyncExternalStore } from "react";

import { diffNotesStorageKey } from "./storageKeys";

/** A line note left on the Changes panel diff. `side` is "old" for removed rows, "new" otherwise. */
export type DiffNote = {
  id: string;
  filePath: string;
  side: "old" | "new";
  startLine: number;
  endLine: number;
  /** The selected rows' text joined with `\n` (at most `MAX_NOTE_EXCERPT_LINES` rows). */
  lineText: string;
  body: string;
};

export type DiffNoteDraft = Omit<DiffNote, "id">;

export const MAX_NOTE_EXCERPT_LINES = 20;

const EMPTY: readonly DiffNote[] = Object.freeze([]);
const cache = new Map<string, readonly DiffNote[]>();
const listeners = new Map<string, Set<() => void>>();

function storage(): Storage | null {
  try {
    return typeof window !== "undefined" ? window.sessionStorage : null;
  } catch {
    return null;
  }
}

function isNote(value: unknown): value is DiffNote {
  if (!value || typeof value !== "object") return false;
  const note = value as Record<string, unknown>;
  return typeof note.id === "string"
    && typeof note.filePath === "string"
    && (note.side === "old" || note.side === "new")
    && typeof note.startLine === "number"
    && typeof note.endLine === "number"
    && typeof note.lineText === "string"
    && typeof note.body === "string";
}

function load(worktreePath: string): readonly DiffNote[] {
  const raw = storage()?.getItem(diffNotesStorageKey(worktreePath));
  if (!raw) return EMPTY;
  try {
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter(isNote) : EMPTY;
  } catch {
    return EMPTY;
  }
}

/** The notes left in this session on the worktree at `worktreePath`, oldest first. */
export function getNotes(worktreePath: string): readonly DiffNote[] {
  let notes = cache.get(worktreePath);
  if (!notes) {
    notes = load(worktreePath);
    cache.set(worktreePath, notes);
  }
  return notes;
}

function setNotes(worktreePath: string, notes: readonly DiffNote[]): void {
  cache.set(worktreePath, notes);
  const store = storage();
  try {
    if (notes.length === 0) store?.removeItem(diffNotesStorageKey(worktreePath));
    else store?.setItem(diffNotesStorageKey(worktreePath), JSON.stringify(notes));
  } catch {
    // Quota or disabled storage: the in-memory copy still lasts for this page.
  }
  listeners.get(worktreePath)?.forEach((listener) => listener());
}

function newId(): string {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

export function addNote(worktreePath: string, draft: DiffNoteDraft): DiffNote {
  const note = { ...draft, id: newId() };
  setNotes(worktreePath, [...getNotes(worktreePath), note]);
  return note;
}

export function updateNoteBody(worktreePath: string, id: string, body: string): void {
  setNotes(worktreePath, getNotes(worktreePath).map((note) => (note.id === id ? { ...note, body } : note)));
}

export function deleteNote(worktreePath: string, id: string): void {
  setNotes(worktreePath, getNotes(worktreePath).filter((note) => note.id !== id));
}

/** Drops every note on the worktree, e.g. after they were sent to an agent. */
export function clearNotes(worktreePath: string): void {
  setNotes(worktreePath, EMPTY);
}

export function subscribeNotes(worktreePath: string, listener: () => void): () => void {
  let set = listeners.get(worktreePath);
  if (!set) {
    set = new Set();
    listeners.set(worktreePath, set);
  }
  set.add(listener);
  return () => {
    set.delete(listener);
    if (set.size === 0) listeners.delete(worktreePath);
  };
}

/** Live notes for one worktree; re-renders only when that worktree's notes change. */
export function useDiffNotes(worktreePath: string): readonly DiffNote[] {
  const subscribe = useCallback((listener: () => void) => subscribeNotes(worktreePath, listener), [worktreePath]);
  const snapshot = useCallback(() => getNotes(worktreePath), [worktreePath]);
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}

function escapeBody(body: string): string {
  return body.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\r/g, "\\r").replace(/\n/g, "\\n");
}

/** One note in the agent-facing review format (after Orca's `formatDiffComment`). */
export function formatDiffNote(note: DiffNote): string {
  const location = note.startLine === note.endLine ? `Line: ${note.startLine}` : `Lines: ${note.startLine}-${note.endLine}`;
  const excerpt = note.lineText.split(/\r\n|\r|\n/).map((line) => `> ${line}`);
  return [
    `File: ${note.filePath}`,
    location,
    `Side: ${note.side}`,
    "Excerpt:",
    ...excerpt,
    `User comment: "${escapeBody(note.body)}"`,
  ].join("\n");
}

export function formatDiffNotes(notes: readonly DiffNote[]): string {
  return notes.map(formatDiffNote).join("\n\n");
}
