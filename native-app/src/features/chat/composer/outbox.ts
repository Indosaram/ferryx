// Messages that left the message box and are not known to have arrived. A message is stored here
// before it is sent, so that an app that is closed in between neither loses nor repeats it.
import type { ReferenceTargetRef } from "../transcript/contract";
import { referenceDraftKey, type TextStorage } from "./shared";

const OUTBOX_PREFIX = "ferryx.native.chatOutbox:";

export type Outgoing = {
  /** Also the id of its request: the computer never types the same id twice while it remembers it. */
  readonly id: string;
  readonly text: string;
  readonly at: number;
  /** "queue" waits on the computer for the end of the turn. */
  readonly kind: "message" | "queue";
  /** The same words were already said in the chat before, so finding them proves nothing. */
  readonly repeated: boolean;
};

const isOutgoing = (row: unknown): row is Outgoing => {
  const { id, text, at, kind, repeated } = (row ?? {}) as Partial<Record<keyof Outgoing, unknown>>;
  return typeof id === "string" && typeof text === "string" && typeof at === "number" && (kind === "message" || kind === "queue") && typeof repeated === "boolean";
};

/** What is written for a chat that does not exist yet, by the worktree it will start in. */
export const newChatPlace = (machine: string, worktree: string): ReferenceTargetRef => ({ target: { hostId: `new-${machine.replace(/\|/g, "-")}`, ownerId: "", epoch: "", backendSessionId: worktree.replace(/\|/g, "-") } });

export function createOutbox(storage: TextStorage) {
  const keyOf = (target: ReferenceTargetRef) => OUTBOX_PREFIX + referenceDraftKey(target);
  const read = (target: ReferenceTargetRef): readonly Outgoing[] => {
    try {
      const rows: unknown = JSON.parse(storage.getItem(keyOf(target)) ?? "[]");
      return Array.isArray(rows) ? rows.filter(isOutgoing) : [];
    } catch {
      return [];
    }
  };
  const write = (target: ReferenceTargetRef, rows: readonly Outgoing[]) => (rows.length > 0 ? storage.setItem(keyOf(target), JSON.stringify(rows)) : storage.removeItem(keyOf(target)));
  const firstKey = (machine: string, sessionId: string) => `${OUTBOX_PREFIX}first:${machine}|${sessionId}`;
  return {
    read,
    add: (target: ReferenceTargetRef, row: Outgoing) => write(target, [...read(target), row]),
    remove: (target: ReferenceTargetRef, id: string) => write(target, read(target).filter((row) => row.id !== id)),
    move(from: ReferenceTargetRef, to: ReferenceTargetRef) {
      const rows = read(from);
      if (rows.length === 0) return;
      write(to, [...read(to), ...rows]);
      write(from, []);
    },
    /** The first message of a chat that is being started, until its message box takes it. */
    first: (machine: string, sessionId: string) => storage.getItem(firstKey(machine, sessionId)),
    setFirst: (machine: string, sessionId: string, text: string | null) => (text === null ? storage.removeItem(firstKey(machine, sessionId)) : storage.setItem(firstKey(machine, sessionId), text)),
  };
}
