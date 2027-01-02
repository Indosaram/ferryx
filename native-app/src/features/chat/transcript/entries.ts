// Turns as the transcript keeps them: with an id that stays, and the same object while nothing changed.
import { collapseAgentFailures, type LegacyMessage, parseTimestamp, type Part, type Turn, turnWithoutHubContext } from "./shared";

export interface Entry extends Omit<Turn, "role" | "id" | "parts"> {
  readonly id: string;
  /** "system": a line of the older kind of history that nobody said. */
  readonly role: "user" | "assistant" | "system";
  readonly parts: readonly Part[];
  /** Typed here and not yet seen in the agent's own record. */
  readonly pending?: boolean;
  /** How long the agent worked, where the older kind of history says so. */
  readonly worked?: string;
}

export const textOf = (parts: readonly Part[]): string =>
  parts.flatMap((part) => (part.kind === "text" ? [part.text] : [])).join("\n\n");

/** What the agent says at the end of a turn, or everything it said where no part is marked as the answer. */
export function answerOf({ parts }: Pick<Entry, "parts">): string {
  const marked = parts.filter((part) => part.kind === "text" && part.phase === "finalAnswer");
  return textOf(marked.length > 0 ? marked : parts.filter((part) => part.kind !== "text" || part.phase !== "commentary")) || textOf(parts);
}

/** For a turn that its computer gave no id: the same turn gets the same one in every page. */
function madeId({ role, startedAt, parts }: Turn): string {
  const seed = `${role}|${startedAt ?? ""}|${parts.find((part) => part.kind === "text")?.text.slice(0, 64) ?? ""}`;
  let hash = 0;
  for (let index = 0; index < seed.length; index += 1) hash = (hash * 31 + seed.charCodeAt(index)) >>> 0;
  return `turn-${hash.toString(36)}`;
}

const entries = new WeakMap<Turn, Entry>();
function entryOf(turn: Turn): Entry {
  const known = entries.get(turn);
  if (known) return known;
  const own = turnWithoutHubContext(turn);
  const entry: Entry = { ...own, id: turn.id || madeId(turn), parts: turn.role === "assistant" ? collapseAgentFailures(own.parts) : own.parts };
  entries.set(turn, entry);
  return entry;
}

const signatures = new WeakMap<Entry, string>();
function signatureOf(entry: Entry): string {
  let signature = signatures.get(entry);
  if (signature === undefined) signatures.set(entry, (signature = JSON.stringify(entry)));
  return signature;
}

/** Gives an entry that says the same as before the object from before, so that it is not drawn again. */
export function keepSame(next: readonly Entry[], before: readonly Entry[]): readonly Entry[] {
  const byId = new Map(before.map((entry) => [entry.id, entry]));
  const kept = next.map((entry) => {
    const held = byId.get(entry.id);
    return held && (held === entry || signatureOf(held) === signatureOf(entry)) ? held : entry;
  });
  return kept.length === before.length && kept.every((entry, index) => entry === before[index]) ? before : kept;
}

/** A list needs every id once. */
function withUniqueIds(list: readonly Entry[]): Entry[] {
  const seen = new Map<string, number>();
  return list.map((entry) => {
    const count = (seen.get(entry.id) ?? 0) + 1;
    seen.set(entry.id, count);
    return count === 1 ? entry : { ...entry, id: `${entry.id}~${count}` };
  });
}

export const entriesOf = (turns: readonly Turn[], before: readonly Entry[]): readonly Entry[] => keepSame(withUniqueIds(turns.map(entryOf)), before);

const stamp = (value: string | number | undefined): string | null => {
  const at = parseTimestamp(value);
  return at === null ? null : new Date(at).toISOString();
};

const STATUS = { running: "running", success: "completed", error: "failed" } as const;

function legacyEntry({ id, role, content, timestamp, lastActivityAt, durationLabel, toolCalls = [] }: LegacyMessage): Entry {
  const work = toolCalls.map((item): Part => {
    if (item.kind === "thinking") return item.source === "prose" ? { kind: "text", text: item.text, phase: "commentary" } : { kind: "thinking", text: item.text };
    return {
      kind: "tool",
      name: item.toolName,
      summary: item.summary ?? "",
      input: item.command ?? "",
      output: item.output ?? "",
      status: item.status ? STATUS[item.status] : null,
      error: item.status === "error",
    };
  });
  return {
    id,
    role,
    startedAt: stamp(timestamp),
    endedAt: stamp(lastActivityAt),
    ...(durationLabel ? { worked: durationLabel } : {}),
    parts: content.trim() ? [...work, { kind: "text", text: content }] : work,
  };
}

export const legacyEntries = (messages: readonly LegacyMessage[], before: readonly Entry[]): readonly Entry[] => keepSame(withUniqueIds(messages.map(legacyEntry)), before);

/**
 * Where a window of turns that moved on joins the one before it: the first index from which `before`
 * is the start of `next`. One id alone is not enough when turns repeat. -1: they do not touch.
 */
export function joinOf(before: readonly Entry[], next: readonly Entry[]): number {
  return before.findIndex((_, start) => before.slice(start, start + next.length).every((entry, index) => entry.id === next[index]?.id));
}
