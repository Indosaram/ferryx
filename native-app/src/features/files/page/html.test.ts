import { prepareHtml } from "./html";
import { emptyPage, last } from "./testing";

jest.mock("../../../../../ui/src/lib/previewHtmlAssets", () => ({
  hasLocalHtmlAssets: () => true,
  inlineHtmlAssets: () => Promise.reject(new Error("inline failed")),
}));

test("a failure while preparing an HTML page reports failed", async () => {
  emptyPage(600);
  prepareHtml('<img src="a.png">');
  for (let i = 0; i < 6; i++) await Promise.resolve();
  expect(last("failed")).toEqual({ on: "failed", what: "file", detail: "Error: inline failed" });
});
