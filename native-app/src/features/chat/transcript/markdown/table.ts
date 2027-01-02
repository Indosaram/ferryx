// A table as text for other apps.
import type { Table } from "mdast";

import { plainText } from "./parse";

export type TableFormat = "markdown" | "csv" | "html";

const html = (text: string) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const csv = (cell: string) => (/[",\r\n]/.test(cell) ? `"${cell.replace(/"/g, '""')}"` : cell);

export function gridOf(table: Table): readonly (readonly string[])[] {
  const rows = table.children.map((row) => row.children.map((cell) => plainText(cell).trim()));
  const width = Math.max(...rows.map((row) => row.length));
  return rows.map((row) => Array.from({ length: width }, (_, index) => row[index] ?? ""));
}

export function writeTable(table: Table, format: TableFormat): string {
  const [head = [], ...rows] = gridOf(table);
  if (format === "csv") return [head, ...rows].map((row) => row.map(csv).join(",")).join("\n");
  if (format === "html") {
    const line = (row: readonly string[], tag: "th" | "td") => `<tr>${row.map((cell) => `<${tag}>${html(cell)}</${tag}>`).join("")}</tr>`;
    return `<table><thead>${line(head, "th")}</thead><tbody>${rows.map((row) => line(row, "td")).join("")}</tbody></table>`;
  }
  const line = (row: readonly string[]) => `| ${row.map((cell) => cell.replace(/\|/g, "\\|").replace(/\r?\n/g, " ")).join(" | ")} |`;
  return [line(head), line(head.map(() => "---")), ...rows.map(line)].join("\n");
}
