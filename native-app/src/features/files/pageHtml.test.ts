import { pageHtml, strangerHtml } from "./pageHtml";
import { parsePageEvent } from "./protocol";

const LOOK = { colors: {}, words: {} } as unknown as Parameters<typeof pageHtml>[0]["look"];

test("a document cannot leave the element that carries it", () => {
  const text = "</script><script>alert(1)</script>\u2028";
  const html = pageHtml({ content: { kind: "markdown", text }, look: LOOK, nonce: "n1", packed: "AAAA", style: "" });
  expect(html).not.toContain("<script>alert");
  const carried = /id="document">(.*?)<\/script>/s.exec(html)?.[1];
  expect(JSON.parse(carried ?? "")).toMatchObject({ content: { text } });
});

test("only the app's script may run in its own page", () => {
  const html = pageHtml({ content: { kind: "text", text: "", name: "a", language: null, line: null }, look: LOOK, nonce: "n1", packed: "AAAA", style: "" });
  const policy = /Content-Security-Policy" content="([^"]*)"/.exec(html)?.[1] ?? "";
  expect(policy).toContain("default-src 'none'");
  expect(/script-src ([^;]*)/.exec(policy)?.[1]).toBe("'nonce-n1' 'wasm-unsafe-eval'");
});

test("a foreign page runs in a frame without this page's origin", () => {
  const html = strangerHtml('<p title="x">hi</p>');
  const sandbox = /sandbox="([^"]*)"/.exec(html)?.[1];
  expect(sandbox).toBeDefined();
  expect(sandbox).not.toMatch(/allow-(same-origin|top-navigation|popups|forms|modals)/);
  expect(html).not.toContain('<p title="x">');
});

test.each([
  ["not json", null],
  ['{"on":"link"}', null],
  ['{"on":"copy","text":"a","what":"password"}', null],
  ['{"on":"unknown"}', null],
  ['{"on":"link","href":"a.md"}', { on: "link", href: "a.md" }],
  ['{"on":"failed","what":"file"}', { on: "failed", what: "file", detail: "" }],
])("a message of a page is taken only when it is whole: %s", (raw, event) => {
  expect(parsePageEvent(raw)).toEqual(event);
});
