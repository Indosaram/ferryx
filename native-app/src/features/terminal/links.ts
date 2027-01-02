import { charIndexToGridCol, type LinkToken, tokenAtCell } from "./shared";

/** The address or file that a tap at `offset` of `text` means. A finger may be one cell off. */
export function linkAt(text: string, offset: number): LinkToken | null {
  if (offset < 0) return null;
  const column = charIndexToGridCol(text, offset);
  const runs = [{ text }];
  return tokenAtCell(runs, column) ?? tokenAtCell(runs, column - 1) ?? tokenAtCell(runs, column + 1);
}
