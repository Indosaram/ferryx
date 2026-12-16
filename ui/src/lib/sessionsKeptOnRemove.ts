import { SESSIONS_KEPT_ON_REMOVE_STORAGE_KEY } from "./storageKeys";

/** A project removed through an account whose sessions this desktop's daemon could not end. */
export interface SessionsKeptEntry {
  readonly accountId: string;
  /** The account document key that left the document. */
  readonly key: string;
  readonly workspaceId: string;
}

// Shared by every window of this desktop through `localStorage`; a write here also tells this
// window's own subscribers, which `storage` events never do.
const listeners = new Set<() => void>();

export function subscribeSessionsKeptOnRemove(listener: () => void): () => void {
  listeners.add(listener);
  window.addEventListener("storage", listener);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", listener);
  };
}

export function sessionsKeptOnRemoveSnapshot(): string | null {
  return localStorage.getItem(SESSIONS_KEPT_ON_REMOVE_STORAGE_KEY);
}

function isEntry(value: unknown): value is SessionsKeptEntry {
  if (!value || typeof value !== "object") return false;
  const entry = value as Record<string, unknown>;
  return typeof entry.accountId === "string" && typeof entry.key === "string" && typeof entry.workspaceId === "string";
}

export function parseSessionsKeptOnRemove(raw: string | null): SessionsKeptEntry[] {
  try {
    const parsed: unknown = JSON.parse(raw ?? "[]");
    return Array.isArray(parsed) ? parsed.filter(isEntry) : [];
  } catch {
    return [];
  }
}

const sameEntry = (a: SessionsKeptEntry, b: SessionsKeptEntry) => a.accountId === b.accountId && a.key === b.key;

function save(next: readonly SessionsKeptEntry[]): void {
  try {
    if (next.length > 0) localStorage.setItem(SESSIONS_KEPT_ON_REMOVE_STORAGE_KEY, JSON.stringify(next));
    else localStorage.removeItem(SESSIONS_KEPT_ON_REMOVE_STORAGE_KEY);
  } catch (error) {
    // The record stays as it was; it only decides whether the restart notice is shown.
    console.warn("Failed to save the projects whose sessions were kept on remove", error);
    return;
  }
  for (const listener of [...listeners]) listener();
}

/** Records whether `entry`'s sessions are still running after its removal. */
export function markSessionsKeptOnRemove(entry: SessionsKeptEntry, kept: boolean): void {
  const current = parseSessionsKeptOnRemove(sessionsKeptOnRemoveSnapshot());
  const present = current.some((candidate) => sameEntry(candidate, entry));
  if (present === kept) return;
  save(kept ? [...current, entry] : current.filter((candidate) => !sameEntry(candidate, entry)));
}

/** Keeps only the entries `keep` accepts; a no-op when it accepts them all. */
export function pruneSessionsKeptOnRemove(keep: (entry: SessionsKeptEntry) => boolean): void {
  const current = parseSessionsKeptOnRemove(sessionsKeptOnRemoveSnapshot());
  const next = current.filter(keep);
  if (next.length !== current.length) save(next);
}
