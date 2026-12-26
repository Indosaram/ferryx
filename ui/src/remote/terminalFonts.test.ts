// @vitest-environment node
import { describe, expect, it } from "vitest";

import { TERMINAL_SYMBOL_FONT_FAMILY, withSymbolFontFallback } from "./terminalFonts";

describe("terminal symbol font fallback", () => {
  it("appends the bundled Nerd Font symbols once, after the user's stack", () => {
    const stack = 'MesloLGS NF, "Noto Sans KR", monospace';
    expect(withSymbolFontFallback(stack)).toBe(`${stack}, ${TERMINAL_SYMBOL_FONT_FAMILY}`);
    expect(withSymbolFontFallback(withSymbolFontFallback(stack))).toBe(`${stack}, ${TERMINAL_SYMBOL_FONT_FAMILY}`);
    expect(withSymbolFontFallback("  ")).toBe(TERMINAL_SYMBOL_FONT_FAMILY);
  });
});
