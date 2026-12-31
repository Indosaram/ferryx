export type Row = { id: string; text: string };

const WORDS = "agent ran the tests and found 안녕하세요 one failure in the parser so it fixed the cause 값 닭 before pushing".split(" ");

/** Text whose length, and so whose height, depends on the number alone. */
export function rowText(n: number): string {
  const seed = Math.abs(n); // prepended history has negative numbers
  const length = 4 + ((seed * 37) % 41);
  return `#${n} ${Array.from({ length }, (_, i) => WORDS[(seed + i * 3) % WORDS.length]).join(" ")}`;
}

/** Rows `from` to `from + count - 1`; older history has lower, also negative, numbers. */
export const rowsFrom = (from: number, count: number): Row[] =>
  Array.from({ length: count }, (_, i) => ({ id: String(from + i), text: rowText(from + i) }));
