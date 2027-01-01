import type { PageDocument } from "../protocol";
import { applyLook, openLinksInApp, start, type View } from "./bridge";
import { openCsv } from "./csv";
import { closeLightbox } from "./lightbox";
import { openMarkdown } from "./markdown";
import { openMedia } from "./media";
import { openNotebook } from "./notebook";
import { createStage } from "./stage";
import { emptyPage, last, LOOK, pointer, sent } from "./testing";
import { codeBlock, openText } from "./text";

let root: HTMLElement;
beforeEach(() => {
  root = emptyPage(400);
  applyLook(LOOK);
});
const find = (view: View, query: string, step: -1 | 0 | 1) => view.find?.({ do: "find", query, step });

/** Starts the whole page, which is what answers a document's wish for a file. */
function startMarkdown(text: string) {
  const content: PageDocument = { kind: "markdown", text };
  const script = document.createElement("script");
  script.id = "document";
  script.type = "application/json";
  script.textContent = JSON.stringify({ content, look: LOOK });
  document.body.append(script);
  start((_content, main) => openMarkdown(text, main));
}

test("code is colored, and long files are laid out in parts", () => {
  const { code, lines } = codeBlock(Array.from({ length: 250 }, (_, index) => `const a${index} = "b";`).join("\n"), "typescript", true);
  expect(lines).toHaveLength(250);
  expect(code.querySelectorAll(".chunk")).toHaveLength(3);
  expect(lines[249]!.querySelector(".hljs-keyword")?.textContent).toBe("const");
  expect(lines[249]!.textContent).toBe('const a249 = "b";');
});

test("a file opened at a line shows that line in the middle and marks it", () => {
  const frames = jest.spyOn(window, "requestAnimationFrame").mockImplementation((run) => (run(0), 0));
  openText({ kind: "text", name: "a.rs", text: "one\ntwo\nthree", language: null, line: 2 } as Extract<PageDocument, { kind: "text" }>, root);
  frames.mockRestore();
  const focused = root.querySelector(".focused");
  expect(focused?.textContent).toBe("two");
  expect(jest.mocked(Element.prototype.scrollIntoView).mock.contexts).toEqual([focused]);
});

test("a link to a heading scrolls there and leaves the app alone", () => {
  root.innerHTML = '<a href="#there">go</a><h2 id="there">There</h2>';
  openLinksInApp(root);
  root.querySelector("a")?.click();
  expect(jest.mocked(Element.prototype.scrollIntoView).mock.contexts).toEqual([root.querySelector("h2")]);
  expect(last("link")).toBeUndefined();
});

test("pictures of a document are asked from the computer, and one that fails says why", async () => {
  startMarkdown("![Good](img/a.png)\n\n![Bad](img/b.png)");
  const asked = sent.filter((event) => event.on === "asset");
  expect(asked.map(({ chain }) => chain)).toEqual([["img/a.png"], ["img/b.png"]]);
  window.ferryxCommand?.({ do: "asset", id: asked[0]!.id, asset: { base64: "AQID", mediaType: "image/png" } });
  window.ferryxCommand?.({ do: "asset", id: asked[1]!.id, asset: { error: "not found" } });
  // The answers are handed on in microtasks, which all run before the next message.
  await new Promise<void>((resolve) => void (window.onmessage = () => resolve(), window.postMessage(null, "*")));
  expect(root.querySelector("img")?.src).toBe("data:image/png;base64,AQID");
  expect(root.querySelector(".note")?.textContent).toBe("No picture Bad (not found)");
});

test("a picture of a document opens alone on the screen and closes again", () => {
  openMarkdown("![A](data:image/png;base64,AQID)", root);
  const picture = root.querySelector<HTMLButtonElement>("button.picture")!;
  picture.click();
  expect(document.querySelector(".lightbox img")?.getAttribute("src")).toBe("data:image/png;base64,AQID");
  expect(last("overlay")).toEqual({ on: "overlay", open: true });
  document.querySelector<HTMLButtonElement>(".lightbox .close")!.click();
  expect(document.querySelector(".lightbox")).toBeNull();
  expect(last("overlay")).toEqual({ on: "overlay", open: false });
  picture.click();
  closeLightbox();
  expect(document.querySelector(".lightbox")).toBeNull();
});

test("a table is searched", () => {
  const view = openCsv({ kind: "csv", name: "a.csv", text: "name,size\none,1\ntwo,2\none more,3" }, root);
  find(view, "one", 0);
  expect(last("found")).toMatchObject({ count: 2, index: 1 });
  find(view, "one", 1);
  expect(last("found")).toMatchObject({ count: 2, index: 2 });
});

test("a column follows the finger that drags its edge, and does not vanish", () => {
  openCsv({ kind: "csv", name: "a.csv", text: "name,size\none,1" }, root);
  const grip = root.querySelector(".grip")!;
  const width = () => Number(/\+ 40px\)|calc\(var\(--font-size,17px\) \* (-?[\d.]+)/.exec(root.querySelector<HTMLElement>(".grid")!.style.getPropertyValue("--columns"))?.[1]) * 17 + 40;
  const before = width();
  pointer(grip, "pointerdown", 100);
  pointer(grip, "pointermove", 150);
  expect(width()).toBeCloseTo(before + 50);
  pointer(grip, "pointermove", -900);
  expect(width()).toBeCloseTo(48);
  pointer(grip, "pointerup", -900);
  pointer(grip, "pointermove", 300);
  expect(width()).toBeCloseTo(48);
});

test("a notebook is searched in its text, code and outputs", () => {
  const cells = [
    { cell_type: "markdown", metadata: {}, source: ["word"] },
    { cell_type: "code", metadata: {}, execution_count: 1, source: ["word = 1"], outputs: [{ output_type: "stream", name: "stdout", text: ["word"] }] },
  ];
  find(openNotebook(JSON.stringify({ nbformat: 4, metadata: {}, cells }), root), "word", 0);
  expect(last("found")).toMatchObject({ count: 3 });
});

test("a zoomed picture is dragged to its edge, and the wheel zooms at the pointer", () => {
  const picture = document.createElement("img");
  for (const side of ["naturalWidth", "naturalHeight"]) Object.defineProperty(picture, side, { value: 800 });
  const stage = createStage(picture);
  root.append(stage.element);
  stage.fit();
  const at = () => /translate\((-?[\d.]+)px, (-?[\d.]+)px\) rotate\(0deg\) scale\(([\d.]+)\)/.exec(picture.style.transform)!.slice(1).map(Number);
  expect(at()).toEqual([0, 0, 0.5]);
  stage.element.dispatchEvent(new WheelEvent("wheel", { deltaY: -300 * Math.log(2), clientX: 200, clientY: 200, cancelable: true }));
  expect(at()[2]).toBeCloseTo(1);
  pointer(stage.element, "pointerdown", 200, 200);
  pointer(stage.element, "pointermove", 150, 210);
  expect(at().slice(0, 2).map(Math.round)).toEqual([-50, 10]);
  pointer(stage.element, "pointermove", -900, 210);
  expect(Math.round(at()[0]!)).toBe(-200);
});

describe.each(["audio", "video"] as const)("%s", (kind) => {
  const open = () => ({ view: openMedia({ kind, name: "a", source: { url: "http://127.0.0.1:1/file" } }, root), player: root.querySelector<HTMLMediaElement>(kind)! });

  test("starts again by itself when that is switched on, and stops when it is off", () => {
    const { view, player } = open();
    view.loop?.({ do: "loop", on: true });
    expect(player.loop).toBe(true);
    view.loop?.({ do: "loop", on: false });
    expect(player.loop).toBe(false);
  });

  test("keeps the speed for what it plays next", () => {
    const { view, player } = open();
    view.speed?.({ do: "speed", rate: 1.5 });
    expect([player.playbackRate, player.defaultPlaybackRate]).toEqual([1.5, 1.5]);
  });
});
