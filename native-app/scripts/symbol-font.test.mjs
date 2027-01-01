import { expect, test } from "bun:test";

import { icons } from "../src/ui/icons";
import { makeSymbolFont, outlineBytes, sourceFont, subset } from "./symbol-font.cjs";

const code = (glyph) => glyph.codePointAt(0) ?? 0;

test("every icon of the app is in the font Android gets, with its whole outline", () => {
  const font = makeSymbolFont();
  const whole = sourceFont();
  const different = Object.entries(icons).filter(([, { android }]) => outlineBytes(font, code(android)) < outlineBytes(whole, code(android)) || outlineBytes(font, code(android)) === 0);
  expect(different).toEqual([]);
  expect(font.length).toBeLessThan(60_000);
});

test("a symbol nobody uses is left out, and one the font lacks stops the build", () => {
  const check = code(icons.check.android);
  const font = subset(sourceFont(), [check]);
  expect(outlineBytes(font, check)).toBeGreaterThan(0);
  expect(outlineBytes(font, code(icons.add.android))).toBe(0);
  expect(() => subset(sourceFont(), [0x4e00])).toThrow("no icon for 4e00");
});
