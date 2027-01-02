import { initialViewer, shownDocument, viewerReducer } from "./viewerState";

test("the source of a document starts a new page with nothing remembered", () => {
  const found = viewerReducer({ ...initialViewer, finding: true }, { type: "page", event: { on: "found", query: "a", count: 2, index: 1, more: false } });
  expect(found.found).toEqual({ count: 2, index: 1, more: false });
  expect(viewerReducer(found, { type: "source", on: true })).toEqual({ ...initialViewer, source: true });
});

test("only what is drawn has a source to show", () => {
  expect(shownDocument({ kind: "markdown", text: "# a" }, "a.md", true)).toMatchObject({ kind: "text", text: "# a", language: "markdown" });
  const csv = { kind: "csv", text: "a", name: "a.csv" } as const;
  expect(shownDocument(csv, "a.csv", true)).toBe(csv);
});
