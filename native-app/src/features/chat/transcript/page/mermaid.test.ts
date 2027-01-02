import { gunzipSync } from "node:zlib";

import { packed } from "../generated/mermaidPage";

// What the bundler made is run here, since a part it left out would show on a phone only.
const script = gunzipSync(Buffer.from(packed, "base64")).toString();
const look = { scheme: "light", fontSize: 17, colors: { screen: "#ffffff", raised: "#eeeeee", text: "#111111", inputBorder: "#888888", surface: "#f5f5f5", textSecondary: "#666666" } };

/** Draws `text` and gives the drawing, or why there is none. */
async function draw(text: string): Promise<string> {
  document.body.innerHTML = '<div id="root"></div><script type="application/json" id="document"></script>';
  document.getElementById("document")!.textContent = JSON.stringify({ content: { text }, look });
  const root = document.getElementById("root")!;
  return new Promise((resolve, reject) => {
    new MutationObserver(() => resolve(root.innerHTML)).observe(root, { childList: true });
    window.ReactNativeWebView = { postMessage: resolve };
    try {
      new Function(script)();
    } catch (error) {
      reject(error);
    }
  });
}

beforeAll(() => {
  // A document that is not shown measures nothing.
  const box = { x: 0, y: 0, width: 40, height: 20 };
  Object.assign(window.SVGElement.prototype, { getBBox: () => box, getComputedTextLength: () => 40 });
  Object.assign(globalThis, { structuredClone: globalThis.structuredClone ?? ((value: unknown) => JSON.parse(JSON.stringify(value))) });
});

it.each([
  ["a flowchart", "graph TD; A[Start]-->B{Ok?}", "Start"],
  ["a sequence", "sequenceDiagram\n Ann->>Bob: Hello", "Hello"],
  ["states", "stateDiagram-v2\n [*] --> Idle", "Idle"],
  ["classes", "classDiagram\n Animal <|-- Duck", "Duck"],
  ["entities", "erDiagram\n USER ||--o{ ORDER : places", "ORDER"],
  ["a plan", "gantt\n dateFormat YYYY-MM-DD\n section A\n One :a1, 2027-01-01, 3d", "One"],
  ["a timeline", "timeline\n 2026 : Beginning", "Beginning"],
])("%s is drawn", async (_, text, word) => {
  const drawing = await draw(text);
  expect(drawing).toMatch(/^<svg/);
  expect(drawing).toContain(word);
});

it.each([
  ["a broken diagram", "graph TD; A--"],
  ["a kind that is not part of the app", "mindmap\n root"],
])("%s says that it failed", async (_, text) => {
  expect(JSON.parse(await draw(text))).toMatchObject({ on: "failed" });
});
