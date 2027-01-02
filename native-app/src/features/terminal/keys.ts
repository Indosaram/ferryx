// The keys of the dock and the modifiers that wait for the next key.
import { parseKeySequenceInput } from "./shared";

export const MODIFIERS = ["ctrl", "alt", "shift"] as const;
export type Modifier = (typeof MODIFIERS)[number];
export type Modifiers = Readonly<Record<Modifier, "off" | "once" | "locked">>;
export const NO_MODIFIERS: Modifiers = { ctrl: "off", alt: "off", shift: "off" };

/** A second tap within this time locks a modifier; so does holding it. */
export const LOCK_TAP_MS = 350;
export const LOCK_HOLD_MS = 400;

export function tapModifier(modifiers: Modifiers, name: Modifier, sinceLastTapMs: number): Modifiers {
  const now = modifiers[name];
  return { ...modifiers, [name]: now === "off" ? "once" : now === "once" && sinceLastTapMs <= LOCK_TAP_MS ? "locked" : "off" };
}

/** After a key used them. */
export function releaseOnce({ ctrl, alt, shift }: Modifiers): Modifiers {
  const release = (state: Modifiers[Modifier]) => (state === "once" ? "off" : state);
  return { ctrl: release(ctrl), alt: release(alt), shift: release(shift) };
}

export const isArmed = (modifiers: Modifiers) => MODIFIERS.some((name) => modifiers[name] !== "off");

/** A key by the name the dock's own editor knows it by, such as "Esc", "PgUp" or "|". */
export function encodeKey(key: string, modifiers: Modifiers): string {
  const [ctrl, alt] = [modifiers.ctrl !== "off", modifiers.alt !== "off"];
  const shift = modifiers.shift !== "off" || /^[A-Z]$/.test(key);
  if (key === " ") return `${alt ? "\u001b" : ""}${ctrl ? "\u0000" : " "}`;
  const chord = (...names: (string | false)[]) => {
    const parsed = parseKeySequenceInput([...names.filter(Boolean), key].join("+"));
    return parsed.ok ? parsed.sequence : null;
  };
  // A chord no terminal has a code for leaves out what it cannot say.
  return chord(ctrl && "Ctrl", alt && "Alt", shift && "Shift") ?? chord(alt && "Alt") ?? key;
}

/** What the keyboard typed, changed by the waiting modifiers; null if they do not apply to it, as to Korean. */
export const encodeTyped = (text: string, modifiers: Modifiers): string | null =>
  isArmed(modifiers) && /^[ -~]$/.test(text) ? encodeKey(text, modifiers) : null;

export type Arrow = "Left" | "Up" | "Down" | "Right";
/** What an arrow key sends when it is swiped upwards. */
export const SWIPED: Readonly<Record<Arrow, string>> = { Left: "Home", Up: "PgUp", Down: "PgDn", Right: "End" };
export const SWIPE_UP = 28;

const DEADZONE = 14;
const STEP = 18;

/** The arrows for a drag of (x, y) on the pad, and the part of it they used up. */
export function padSteps(x: number, y: number): { readonly arrow: Arrow; readonly count: number; readonly x: number; readonly y: number } | null {
  if (Math.max(Math.abs(x), Math.abs(y)) < DEADZONE) return null;
  const sideways = Math.abs(x) >= Math.abs(y);
  const distance = sideways ? x : y;
  const count = Math.floor(Math.abs(distance) / STEP);
  if (count === 0) return null;
  const used = Math.sign(distance) * count * STEP;
  return { arrow: sideways ? (x > 0 ? "Right" : "Left") : y > 0 ? "Down" : "Up", count, x: sideways ? used : 0, y: sideways ? 0 : used };
}

export const SYMBOL_KEYS = ["~", "`", "|", "/", "\\", "-", "_", "="] as const;
export const PAGE_KEYS = ["PgUp", "PgDn", "Home", "End"] as const;
/** Chords with keys of their own, which the waiting modifiers leave alone. */
export const CHORD_KEYS = ["Ctrl+Z", "Ctrl+D", "Ctrl+A", "Ctrl+E", "Ctrl+R", "Ctrl+L", "Ctrl+K", "Ctrl+W", "Shift+Tab"] as const;
