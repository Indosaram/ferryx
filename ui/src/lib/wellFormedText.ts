/**
 * JavaScript text can hold half of a character that takes two units, such as an emoji. JSON readers
 * elsewhere, the daemon's too, refuse a whole message for one of them.
 */
const HALF_CHARACTER = /\p{Surrogate}/gu;

/** `value` with every such half replaced, in every text of it. */
export function wellFormed<Value>(value: Value): Value {
  if (typeof value === "string") return value.replace(HALF_CHARACTER, "\uFFFD") as Value;
  if (Array.isArray(value)) return value.map(wellFormed) as Value;
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(Object.entries(value).map(([key, part]) => [key, wellFormed(part)])) as Value;
}

const MAX_TAB_NAME = 200;

/** The name a person gave a tab as it is saved and shared: cut before the character that does not fit. */
export function tabName(text: string): string {
  const cut = text.slice(0, MAX_TAB_NAME);
  return wellFormed(cut.length < text.length && /[\uD800-\uDBFF]$/.test(cut) ? cut.slice(0, -1) : cut);
}
