import { CHORD_KEYS, encodeKey, encodeTyped, type Modifiers, NO_MODIFIERS, padSteps, PAGE_KEYS, releaseOnce, SYMBOL_KEYS, tapModifier } from "./keys";
import { parseKeySequenceInput } from "./shared";

const held = (...names: (keyof Modifiers)[]): Modifiers => ({ ...NO_MODIFIERS, ...Object.fromEntries(names.map((name) => [name, "once"])) });

test.each([
  ["Esc", [], "\u001b"], ["Tab", [], "\t"], ["Tab", ["shift"], "\u001b[Z"], ["Enter", [], "\r"], ["Backspace", [], "\u007f"],
  ["Up", [], "\u001b[A"], ["Down", [], "\u001b[B"], ["Right", [], "\u001b[C"], ["Left", [], "\u001b[D"],
  ["Home", [], "\u001b[H"], ["End", [], "\u001b[F"], ["PgUp", [], "\u001b[5~"], ["PgDn", [], "\u001b[6~"],
  ["Left", ["ctrl"], "\u001b[1;5D"], ["Right", ["alt"], "\u001b[1;3C"], ["Up", ["ctrl", "shift"], "\u001b[1;6A"],
  ["c", ["ctrl"], "\u0003"], ["[", ["ctrl"], "\u001b"], ["b", ["alt"], "\u001bb"], [" ", ["ctrl"], "\u0000"], [" ", ["alt"], "\u001b "], ["|", ["ctrl"], "|"],
] as const)("%s with %j", (key, modifiers, bytes) => {
  expect(encodeKey(key, held(...modifiers))).toBe(bytes);
});

test("every key of the dock has a code", () => {
  for (const key of [...SYMBOL_KEYS, ...PAGE_KEYS]) expect(encodeKey(key, NO_MODIFIERS)).not.toBe("");
  for (const symbol of SYMBOL_KEYS) expect(encodeKey(symbol, NO_MODIFIERS)).toBe(symbol);
  for (const chord of CHORD_KEYS) expect(parseKeySequenceInput(chord).ok).toBe(true);
});

test("a waiting modifier changes one typed Latin character and never Korean", () => {
  expect(encodeTyped("c", held("ctrl"))).toBe("\u0003");
  expect(encodeTyped("c", NO_MODIFIERS)).toBeNull();
  for (const text of ["한", "ㅎ", "ls", "\r"]) expect(encodeTyped(text, held("ctrl"))).toBeNull();
});

test("a tap waits for one key, a second one soon after locks, another one releases", () => {
  const once = tapModifier(NO_MODIFIERS, "ctrl", Infinity);
  expect(once.ctrl).toBe("once");
  expect(releaseOnce(once)).toEqual(NO_MODIFIERS);
  const locked = tapModifier(once, "ctrl", 350);
  expect(locked.ctrl).toBe("locked");
  expect(releaseOnce(locked)).toEqual(locked);
  expect(tapModifier(locked, "ctrl", 100).ctrl).toBe("off");
  expect(tapModifier(once, "ctrl", 351).ctrl).toBe("off");
});

test("a drag on the arrow pad is an arrow for every 18 points after the first 14", () => {
  expect(padSteps(13, 0)).toBeNull();
  expect(padSteps(17, 4)).toBeNull();
  expect(padSteps(40, 10)).toEqual({ arrow: "Right", count: 2, x: 36, y: 0 });
  expect(padSteps(-18, 0)).toEqual({ arrow: "Left", count: 1, x: -18, y: 0 });
  expect(padSteps(3, -55)).toEqual({ arrow: "Up", count: 3, x: 0, y: -54 });
  expect(padSteps(0, 20)).toMatchObject({ arrow: "Down", count: 1 });
});
