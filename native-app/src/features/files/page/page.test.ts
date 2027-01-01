import type { PageEvent, PageWords } from "../protocol";
import { applyLook, openLinksInApp, type View } from "./bridge";
import { compareCells, openCsv } from "./csv";
import { rangesOf } from "./find";
import { openMarkdown } from "./markdown";
import { openNotebook } from "./notebook";

const sent: PageEvent[] = [];
let root: HTMLElement;
const WORDS: PageWords = {
  imageFailed: "No picture",
  input: "In",
  output: "Out",
  showOutput: "Show output",
  hideOutput: "Hide output",
  copyCode: "Copy code",
  expandImage: "Expand",
  closeImage: "Close",
  copyRow: "Copy row",
  sortColumn: "Sort by",
  resizeColumn: "Resize",
  rowNumber: "Row",
};

beforeEach(() => {
  sent.length = 0;
  window.ReactNativeWebView = { postMessage: (message) => sent.push(JSON.parse(message)) };
  // jsdom lays nothing out.
  Element.prototype.scrollIntoView = jest.fn();
  Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 1, 1);
  applyLook({ scheme: "light", colors: {}, fontSize: 16, bottomInset: 0, words: WORDS });
  root = document.createElement("main");
  document.body.replaceChildren(root);
});

const last = <On extends PageEvent["on"]>(on: On) => sent.filter((event): event is Extract<PageEvent, { on: On }> => event.on === on).at(-1);
const column = (number: number) => [...root.querySelectorAll(".line")].map((line) => line.querySelectorAll("[role=cell]")[number]?.textContent);
const find = (view: View, query: string, step: -1 | 0 | 1) => view.find?.({ do: "find", query, step });

test("numbers sort as numbers and empty cells go last", () => {
  expect(["10", "", "9", "1,200", "b", "A"].sort(compareCells)).toEqual(["9", "10", "1,200", "A", "b", ""]);
});

test("a table sorts up, down and back by its column title", () => {
  openCsv({ kind: "csv", name: "a.csv", text: "name,size\nx,10\ny,9\nz,100\n" }, root);
  const press = () => root.querySelectorAll<HTMLElement>(".sort")[1]?.click();
  press();
  expect(column(1)).toEqual(["9", "10", "100"]);
  press();
  expect(column(1)).toEqual(["100", "10", "9"]);
  press();
  expect(column(1)).toEqual(["10", "9", "100"]);
});

test("a long table shows its first rows and all of them when asked", () => {
  const view = openCsv({ kind: "csv", name: "a.csv", text: "n\n" + Array.from({ length: 5001 }, (_, row) => String(row)).join("\n") }, root);
  expect(last("rows")).toEqual({ on: "rows", shown: 5000, total: 5001 });
  view.allRows?.({ do: "allRows" });
  expect(last("rows")).toEqual({ on: "rows", shown: 5001, total: 5001 });
});

test("a cell and a row hand their whole value to the app", () => {
  openCsv({ kind: "csv", name: "a.csv", text: 'a,b\n"one, two",3\n' }, root);
  root.querySelector<HTMLElement>("[role=cell]")?.click();
  root.querySelector<HTMLElement>(".line .number")?.click();
  expect(last("cell")).toEqual({ on: "cell", value: "one, two", row: 1, column: 1 });
  expect(last("copy")).toEqual({ on: "copy", what: "row", text: "one, two\t3" });
});

test("a match may be split over the colors of a line, but not over two lines", () => {
  root.innerHTML = '<div class="line"><b>con</b><i>st a</i></div><div class="line">b</div>';
  expect(rangesOf(root, "CONST").ranges.map(String)).toEqual(["const"]);
  expect(rangesOf(root, "ab").ranges).toHaveLength(0);
  expect(rangesOf(root, ".").ranges).toHaveLength(0);
  expect(rangesOf(root, "t", 0)).toEqual({ ranges: [], more: true });
});

test("finding goes around in both directions", () => {
  const view = openMarkdown("one two one\n\none", root);
  find(view, "one", 0);
  expect(last("found")).toMatchObject({ count: 3, index: 1 });
  find(view, "one", -1);
  expect(last("found")).toMatchObject({ count: 3, index: 3 });
  find(view, "one", 1);
  expect(last("found")).toMatchObject({ count: 3, index: 1 });
  find(view, "none", 0);
  expect(last("found")).toMatchObject({ count: 0, index: 0 });
});

test("a document runs nothing and links to nothing unsafe", () => {
  openMarkdown('<script>alert(1)</script>\n\n<img src=x onerror="alert(1)">\n\n[bad](javascript:alert(1)) [good](docs/a.md)', root);
  expect(root.querySelector("script,[onerror]")).toBeNull();
  expect([...root.querySelectorAll("a")].map((link) => link.getAttribute("href"))).toEqual([null, "docs/a.md"]);
});

test("headings with one text get ids of their own", () => {
  openMarkdown("# Setup\n\n## Setup", root);
  const headings = last("outline")?.headings ?? [];
  expect(headings.map(({ text, level }) => [text, level])).toEqual([["Setup", 1], ["Setup", 2]]);
  expect(new Set(headings.map(({ id }) => id)).size).toBe(2);
  for (const { id } of headings) expect(document.getElementById(id)?.textContent).toBe("Setup");
});

test("a link is opened by the app, never by the page", () => {
  root.innerHTML = '<a href="docs/a.md"><b>a</b></a>';
  openLinksInApp(root);
  const click = new MouseEvent("click", { bubbles: true, cancelable: true });
  root.querySelector("b")?.dispatchEvent(click);
  expect(click.defaultPrevented).toBe(true);
  expect(last("link")).toEqual({ on: "link", href: "docs/a.md" });
});

test("a notebook shows its cells and never runs an output", () => {
  const notebook = {
    nbformat: 4,
    metadata: {},
    cells: [
      { cell_type: "markdown", metadata: {}, source: ["# Title"] },
      { cell_type: "code", metadata: {}, execution_count: 1, source: ["print(1)"], outputs: [
        { output_type: "stream", name: "stdout", text: ["hello output"] },
        { output_type: "display_data", metadata: {}, data: { "text/html": ["<script>alert(1)</script><img src=x onerror=alert(1)>"], "text/plain": ["plain"] } },
      ] },
    ],
  };
  openNotebook(JSON.stringify(notebook), root);
  expect(root.textContent).toContain("print(1)");
  expect(root.textContent).toContain("hello output");
  expect(root.querySelector("h1")?.textContent).toBe("Title");
  expect(root.querySelector("script,[onerror]")).toBeNull();
  const frame = root.querySelector("iframe");
  expect(frame?.getAttribute("sandbox")).toBe("");
  expect(frame?.srcdoc).toContain("default-src 'none'");
});
