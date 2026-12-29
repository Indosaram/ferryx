import type { ReferenceTurn } from "../remote/chat/referenceTypes";

const OPENING = /^<ferryx-hub-context v="2" key="([0-9a-f]{32})">\r?\n/;

/**
 * The message without the block the hub typed in front of it. Only a block at the very start is the
 * hub's, and it ends at the closing line with the same key; anything else is the sender's own text.
 */
export function withoutHubContext(text: string): string {
  const opening = OPENING.exec(text);
  if (!opening) return text;
  const closing = `</ferryx-hub-context key="${opening[1]}">`;
  const end = text.indexOf(`\n${closing}`, opening[0].length - 1);
  if (end < 0) return text;
  return text.slice(end + 1 + closing.length).replace(/^(?:\r?\n){1,2}/, "");
}

/** The messages the hub typed this user turn for, from the request line of its block. */
export function hubRequestIds(turn: ReferenceTurn): readonly string[] | undefined {
  if (turn.role !== "user") return undefined;
  const first = turn.parts.find((part) => part.kind === "text");
  if (!first || first.kind !== "text" || !OPENING.test(first.text)) return undefined;
  return /^.*\r?\nrequest: ([^\r\n]+)\r?\n/.exec(first.text)?.[1]?.split(" ");
}

export function turnWithoutHubContext(turn: ReferenceTurn): ReferenceTurn {
  if (turn.role !== "user") return turn;
  const index = turn.parts.findIndex((part) => part.kind === "text");
  const first = turn.parts[index];
  if (!first || first.kind !== "text") return turn;
  const text = withoutHubContext(first.text);
  if (text === first.text) return turn;
  return { ...turn, parts: turn.parts.map((part, at) => (at === index ? { ...first, text } : part)) };
}
