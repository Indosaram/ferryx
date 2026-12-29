// The chat a notification click asked for, until the supervisor chat shows it.
import { useSyncExternalStore } from "react";

let link: string | null = null;
const listeners = new Set<() => void>();

export function setSupervisorChatLink(next: string | null): void {
  link = next;
  for (const listener of [...listeners]) listener();
}

export function useSupervisorChatLink(): string | null {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    () => link,
  );
}
