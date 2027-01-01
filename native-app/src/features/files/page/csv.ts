import { detectDelimiter, parseDelimited } from "../../../../../ui/src/lib/csvParse";

import type { PageDocument } from "../protocol";
import { send, type View, words } from "./bridge";
import { button, h } from "./dom";
import { finder } from "./find";
import { codeBlock } from "./text";

const SHOWN = 5000;
const CHUNK = 100;
const NARROWEST = 48;
/** Column widths are for text of this size and grow with the reader's own. */
const TEXT_PX = 17;
/** The part of a width that stays: cell padding and the grip. */
const MARGIN = 40;
const textScale = () => (Number.parseFloat(document.documentElement.style.getPropertyValue("--font-size")) || TEXT_PX) / TEXT_PX;

type Row = { cells: readonly string[]; number: number };
type Sort = { column: number; down: boolean } | null;

/** Empty cells go last, numbers sort as numbers and everything else as people read it. */
export function compareCells(first: string, second: string): number {
  const a = first.trim();
  const b = second.trim();
  if (a === b) return 0;
  if (a === "") return 1;
  if (b === "") return -1;
  const x = Number(a.replace(/,/g, ""));
  const y = Number(b.replace(/,/g, ""));
  if (Number.isFinite(x) && Number.isFinite(y)) return x - y;
  return a.localeCompare(b, undefined, { numeric: true, sensitivity: "base" });
}

const nextSort = (sort: Sort, column: number): Sort => (sort?.column !== column ? { column, down: false } : sort.down ? null : { column, down: true });

export function openCsv(content: Extract<PageDocument, { kind: "csv" }>, root: HTMLElement): View {
  const [head = [], ...body] = parseDelimited(content.text, detectDelimiter(content.name, content.text));
  const all: Row[] = body.map((cells, index) => ({ cells, number: index + 1 }));
  const columns = Math.max(head.length, ...all.slice(0, SHOWN).map((row) => row.cells.length));
  const widths = Array.from({ length: columns }, (_, column) => {
    const longest = [head, ...all.slice(0, 200).map((row) => row.cells)].reduce((most, cells) => Math.max(most, cells[column]?.split(/\r?\n/, 1)[0]?.length ?? 0), 0);
    return Math.min(320, Math.max(72, longest * 9 + MARGIN));
  });
  const grid = h("div", { class: "grid", role: "table" });
  const raw = codeBlock(content.text, null, true).code;
  raw.hidden = true;
  root.append(grid, raw);
  let sort: Sort = null;
  let everything = false;

  const layout = () => grid.style.setProperty("--columns", `${Math.max(3, String(all.length).length + 2)}ch ${widths.map((width) => `calc(var(--font-size,${TEXT_PX}px) * ${(width - MARGIN) / TEXT_PX} + ${MARGIN}px)`).join(" ")}`);

  function title(column: number): HTMLElement {
    const name = head[column] ?? "";
    const order = sort?.column === column ? (sort.down ? "descending" : "ascending") : "none";
    const grip = h("span", { class: "grip", role: "separator", "aria-orientation": "vertical", "aria-label": `${words().resizeColumn} ${name}` });
    grip.addEventListener("pointerdown", (start) => {
      start.preventDefault();
      grip.setPointerCapture(start.pointerId);
      const width = widths[column] ?? NARROWEST;
      const drag = (event: PointerEvent) => {
        widths[column] = Math.max(NARROWEST, width + (event.clientX - start.clientX) / textScale());
        layout();
      };
      const end = () => grip.removeEventListener("pointermove", drag);
      grip.addEventListener("pointermove", drag);
      grip.addEventListener("pointerup", end, { once: true });
      grip.addEventListener("pointercancel", end, { once: true });
    });
    const sorter = button(`${words().sortColumn} ${name}`, "sort", () => {
      sort = nextSort(sort, column);
      draw();
    }, h("span", { class: "name" }, name), h("span", { class: "order", "aria-hidden": "true" }, order === "none" ? "" : order === "ascending" ? "\u2191" : "\u2193"));
    return h("div", { class: "cell head", role: "columnheader", "aria-sort": order }, sorter, grip);
  }

  function line(row: Row): HTMLElement {
    const copy = button(`${words().copyRow} ${row.number}`, "cell number", () => send({ on: "copy", what: "row", text: row.cells.join("\t") }), String(row.number));
    const cells = Array.from({ length: columns }, (_, column) => {
      const value = row.cells[column] ?? "";
      const cell = h("div", { class: "cell", role: "cell" }, value);
      cell.addEventListener("click", () => send({ on: "cell", value, row: row.number, column: column + 1 }));
      return cell;
    });
    return h("div", { class: "row line", role: "row" }, copy, ...cells);
  }

  function draw(): void {
    const order = sort;
    const sorted = order === null ? all : [...all].sort((a, b) => (order.down ? -1 : 1) * compareCells(a.cells[order.column] ?? "", b.cells[order.column] ?? ""));
    const shown = everything ? sorted : sorted.slice(0, SHOWN);
    const top = h("div", { class: "row top", role: "row" }, h("div", { class: "cell number", role: "columnheader", "aria-label": words().rowNumber }, "#"), ...Array.from({ length: columns }, (_, column) => title(column)));
    const chunks: HTMLElement[] = [];
    for (let at = 0; at < shown.length; at += CHUNK) chunks.push(h("div", { class: "chunk", role: "rowgroup" }, ...shown.slice(at, at + CHUNK).map(line)));
    grid.replaceChildren(top, ...chunks);
    search.refresh();
    send({ on: "rows", shown: shown.length, total: all.length });
  }

  const search = finder(root);
  layout();
  draw();
  return {
    find: search.find,
    raw({ on }) {
      grid.hidden = on;
      raw.hidden = !on;
      search.refresh();
    },
    allRows() {
      everything = true;
      draw();
    },
  };
}
