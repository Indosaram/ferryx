import "./terminalFonts.css";

export const TERMINAL_SYMBOL_FONT_FAMILY = '"Ferryx Symbols Nerd Font Mono"';

/** The user's terminal font stack with the bundled Nerd Font symbols as its last fallback. */
export function withSymbolFontFallback(fontFamily: string): string {
  const stack = fontFamily.trim();
  if (stack.includes(TERMINAL_SYMBOL_FONT_FAMILY)) return stack;
  return stack === "" ? TERMINAL_SYMBOL_FONT_FAMILY : `${stack}, ${TERMINAL_SYMBOL_FONT_FAMILY}`;
}
