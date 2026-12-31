/**
 * The far end of the spikes: a line editor that records what the terminal view sends and answers with
 * the grid frames a host would send for it, so that everything runs on the phone alone.
 */
const CURSOR = { visible: true, blinking: false, wideTail: false, visualStyle: "bar" };

const wide = (code: number) => (code >= 0x1100 && code <= 0x115f) || (code >= 0x2e80 && code <= 0xa4cf) || (code >= 0xac00 && code <= 0xd7a3);
const cellsOf = (text: string) => [...text].reduce((sum, char) => sum + (wide(char.codePointAt(0)!) ? 2 : 1), 0);

export const utf8Hex = (text: string) => [...new TextEncoder().encode(text)].map(byte => byte.toString(16).padStart(2, "0")).join(" ");

export class Loopback {
  /** Everything received, in order. */
  received = "";
  private lines = [""];

  constructor(
    readonly cols: number,
    readonly rows: number,
  ) {}

  /** Takes input and returns the frame that shows it. */
  input(data: string): string {
    this.received += data;
    const first = this.lines.length - 1;
    for (const char of data) {
      const line = this.lines[this.lines.length - 1]!;
      if (char === "\r") this.lines.push("");
      else if (char === "\u007f") this.lines[this.lines.length - 1] = [...line].slice(0, -1).join("");
      else if (cellsOf(line + char) < this.cols) this.lines[this.lines.length - 1] = line + char;
      else this.lines.push(char);
    }
    const scrolled = this.lines.length > this.rows;
    if (scrolled) this.lines = this.lines.slice(-this.rows);
    return this.frame(scrolled ? 0 : first);
  }

  clear(): string {
    this.received = "";
    this.lines = [""];
    return this.frame(0, "grid");
  }

  private frame(from: number, type = "gridDiff"): string {
    const row = this.lines.length - 1;
    return JSON.stringify({
      type,
      cols: this.cols,
      rows: this.rows,
      cursor: { ...CURSOR, x: cellsOf(this.lines[row]!), y: row },
      lines: this.lines.slice(from).map((text, offset) => ({
        index: from + offset,
        runs: text === "" ? [] : [{ text, fg: null, bg: null, attrs: 0 }],
      })),
    });
  }
}

/** A diff that rewrites half of the screen, as a busy program does; the half alternates with `tick`. */
export function busyFrame(cols: number, rows: number, tick: number): string {
  const lines = [];
  for (let index = tick % 2; index < rows; index += 2) {
    const head = `${String(tick).padStart(6, "0")} row ${String(index).padStart(2, "0")} `;
    const tail = "abcdefghij ".repeat(Math.ceil(cols / 11)).slice(tick % 11).slice(0, cols - head.length - 7);
    lines.push({
      index,
      runs: [
        { text: head, fg: [(tick * 7) % 256, 200, 120], bg: null, attrs: 1, cells: head.length },
        { text: tail, fg: null, bg: null, attrs: 0, cells: tail.length },
        { text: " 한글", fg: [240, 240, 240], bg: [40, 60, 90], attrs: 0, cells: 5 },
      ],
    });
  }
  return JSON.stringify({ type: "gridDiff", cols, rows, cursor: { ...CURSOR, x: 0, y: rows - 1 }, lines });
}

export function percentile(values: readonly number[], p: number): number {
  if (values.length === 0) return NaN;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1)]!;
}
