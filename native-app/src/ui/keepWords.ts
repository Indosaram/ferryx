const HANGUL = "\\u1100-\\u1112\\u3131-\\u3163\\uac00-\\ud7a3";
const WORD = `A-Za-z0-9\\u00c0-\\u024f${HANGUL}`;
/** Before a particle too: "(PDF)을" stays together. */
const CLOSING = ")\\]}\"'\\u201d\\u2019%";
const HAS_HANGUL = new RegExp(`[${HANGUL}]`);
const INSIDE_WORD = new RegExp(`[${WORD}${CLOSING}](?=[${HANGUL}])|[${HANGUL}](?=[${WORD}])`, "g");
const WORD_JOINER = "\u2060";

/**
 * Stops Android from breaking a line inside a Korean word, which its text layout does after any
 * syllable. A word longer than the line still breaks. iOS has `lineBreakStrategyIOS` for this.
 */
export function keepWords(text: string): string {
  return HAS_HANGUL.test(text) ? text.normalize("NFC").replace(INSIDE_WORD, `$&${WORD_JOINER}`) : text;
}
