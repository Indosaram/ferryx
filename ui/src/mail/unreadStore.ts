import { useSyncExternalStore } from "react";

// The unread inbox count the mail client last computed, for the app shell's Mail badge. The
// client lives in a lazily loaded pane, so the shell reads it here instead of importing the client.
let unread = 0;
const listeners = new Set<() => void>();

export function setMailUnreadCount(count: number): void {
  const next = Number.isFinite(count) && count > 0 ? Math.floor(count) : 0;
  if (next === unread) return;
  unread = next;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useMailUnreadCount(): number {
  return useSyncExternalStore(subscribe, () => unread, () => 0);
}
