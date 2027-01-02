// The message boxes that are on the screen, for the sheets that open above them: a sheet is a screen
// of its own and gets only the name of the chat.
import { useSyncExternalStore } from "react";

import type { ChatLane, TranscriptFacts } from "../transcript/contract";
import type { Control, Controls } from "../controls/chatControls";

export type Desk = {
  readonly lane: ChatLane;
  readonly facts: TranscriptFacts;
  readonly controls: Controls;
  change(control: Control, valueId: string): void;
  /** Puts a saved draft where the person writes. */
  insert(text: string): void;
  /** What is written there now, and taking it away. */
  readonly draft: string;
  clear(): void;
};

const desks = new Map<string, Desk>();
const listeners = new Set<() => void>();
const changed = () => {
  for (const listener of [...listeners]) listener();
};

export const deskKey = ({ machine, session }: ChatLane): string => `${machine}|${session.sessionId}`;

export function setDesk(key: string, desk: Desk): void {
  desks.set(key, desk);
  changed();
}
/** Not when another message box of the same chat took its place. */
export function removeDesk(key: string, desk: Desk | null): void {
  if (desks.get(key) !== desk) return;
  desks.delete(key);
  changed();
}

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => void listeners.delete(listener);
};
export const useDesk = (key: string): Desk | null => useSyncExternalStore(subscribe, () => desks.get(key) ?? null);
