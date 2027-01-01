import type { PageEvent, PageWords } from "../protocol";
import { applyLook } from "./bridge";
import { openCsv } from "./csv";
import { openImage } from "./image";
import { openMedia } from "./media";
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

const SCREEN = 400;
const EDGE = 800;
const given = { name: "a", source: { url: "http://127.0.0.1:1/file" } };

beforeEach(() => {
  sent.length = 0;
  window.ReactNativeWebView = { postMessage: (message) => sent.push(JSON.parse(message)) };
  // jsdom lays nothing out and decodes nothing: a screen of 400 by 400 and a picture of 800 by 800.
  for (const side of ["clientWidth", "clientHeight"]) Object.defineProperty(Element.prototype, side, { configurable: true, get: () => SCREEN });
  for (const side of ["naturalWidth", "naturalHeight"]) Object.defineProperty(HTMLImageElement.prototype, side, { configurable: true, get: () => EDGE });
  window.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  applyLook({ scheme: "light", colors: {}, fontSize: 16, bottomInset: 0, words: WORDS });
  root = document.createElement("main");
  document.body.replaceChildren(root);
});

function image() {
  const view = openImage({ kind: "image", ...given }, root);
  const picture = root.querySelector("img")!;
  picture.dispatchEvent(new Event("load"));
  const scale = () => Number(/scale\(([\d.]+)\)/.exec(picture.style.transform)?.[1]);
  return { view, picture, scale };
}

test("an image opens whole and zooms to its own size and back", () => {
  const { view, scale } = image();
  expect(scale()).toBe(0.5);
  view.zoom?.({ do: "zoom", to: "actual" });
  expect(scale()).toBe(1);
  view.zoom?.({ do: "zoom", to: "in" });
  expect(scale()).toBe(1.5);
  view.zoom?.({ do: "zoom", to: "fit" });
  expect(scale()).toBe(0.5);
  view.zoom?.({ do: "zoom", to: "out" });
  expect(scale()).toBe(0.5);
});

test("an image turns a quarter each time", () => {
  const { view, picture } = image();
  view.rotate?.({ do: "rotate" });
  expect(picture.style.transform).toContain("rotate(90deg)");
  view.rotate?.({ do: "rotate" });
  expect(picture.style.transform).toContain("rotate(180deg)");
});

test("the checkerboard behind an image goes on and off", () => {
  const { view } = image();
  view.checkerboard?.({ do: "checkerboard", on: true });
  expect(root.querySelector(".checkerboard")).not.toBeNull();
  view.checkerboard?.({ do: "checkerboard", on: false });
  expect(root.querySelector(".checkerboard")).toBeNull();
});

test("an image that cannot be copied is said, not lost", () => {
  jest.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
  image().view.copyImage?.({ do: "copyImage" });
  expect(sent).toMatchObject([{ on: "failed", what: "image" }]);
});

test.each(["audio", "video"] as const)("%s plays from its address at the speed asked for, again and again", (kind) => {
  const view = openMedia({ kind, ...given }, root);
  const player = root.querySelector<HTMLMediaElement>(kind)!;
  expect(player.src).toBe(given.source.url);
  // Nothing but the first bytes before somebody presses play.
  expect(player.getAttribute("preload")).toBe("metadata");
  view.speed?.({ do: "speed", rate: 1.5 });
  view.loop?.({ do: "loop", on: true });
  expect([player.playbackRate, player.loop]).toEqual([1.5, true]);
});

test("a video without a picture yet has no frame to copy and no full screen", () => {
  const view = openMedia({ kind: "video", ...given }, root);
  view.snapshot?.({ do: "snapshot" });
  view.fullscreen?.({ do: "fullscreen" });
  expect(sent).toMatchObject([{ on: "failed", what: "frame" }, { on: "failed", what: "fullscreen" }]);
});

test("a table can be read as the text it is", () => {
  const view = openCsv({ kind: "csv", name: "a.csv", text: "a,b\n1,2\n" }, root);
  const grid = root.querySelector<HTMLElement>(".grid")!;
  view.raw?.({ do: "raw", on: true });
  expect(grid.hidden).toBe(true);
  expect(root.querySelector<HTMLElement>(":scope > :not(.grid)")?.hidden).toBe(false);
  view.raw?.({ do: "raw", on: false });
  expect(grid.hidden).toBe(false);
});

test("outputs of a notebook hide and show, and its code is copied whole", () => {
  const cell = { cell_type: "code", metadata: {}, execution_count: 1, source: ["a = 1\n", "a"], outputs: [{ output_type: "stream", name: "stdout", text: ["one"] }] };
  openNotebook(JSON.stringify({ nbformat: 4, metadata: {}, cells: [cell] }), root);
  const outputs = root.querySelector<HTMLElement>(".outputs")!;
  const toggle = root.querySelector<HTMLElement>(".toggle")!;
  toggle.click();
  expect(outputs.hidden).toBe(true);
  expect(toggle.getAttribute("aria-expanded")).toBe("false");
  toggle.click();
  expect(outputs.hidden).toBe(false);
  root.querySelector<HTMLElement>(".copy")?.click();
  expect(sent.at(-1)).toEqual({ on: "copy", what: "code", text: "a = 1\na" });
});
