import { gunzipSync } from "node:zlib";

import { packed } from "../generated/editorPage";
import type { EditorCommand, EditorContent, EditorEvent, EditorStart } from "../protocol";

// What the bundler made is run here, since a part it left out would show on a phone only.
const script = gunzipSync(Buffer.from(packed, "base64")).toString();
const look = { scheme: "light", fontSize: 17, colors: { screen: "#fff", text: "#111", textSecondary: "#666", border: "#ddd", link: "#06c" }, placeholder: "Write", label: "Message" };

function open(start: EditorStart, plain = false) {
  document.body.innerHTML = '<div id="root"></div><script type="application/json" id="document"></script>';
  document.getElementById("document")!.textContent = JSON.stringify({ start, look, plain });
  const events: EditorEvent[] = [];
  window.ReactNativeWebView = { postMessage: (raw: string) => void events.push(JSON.parse(raw) as EditorEvent) };
  new Function(script)();
  const run = (command: EditorCommand) => window.ferryxCommand!(command);
  const content = (): EditorContent => {
    run({ do: "tell", id: 1 });
    const { html, text, own } = events.findLast((event) => event.on === "content")!;
    return { html, text, own };
  };
  return { events, run, content };
}

beforeAll(() => {
  // A document that is not shown measures nothing.
  Object.assign(Range.prototype, { getClientRects: () => [], getBoundingClientRect: () => new DOMRect() });
  Object.assign(document, { elementFromPoint: () => null });
});

const signature = { body_html: "<p>Kim</p>", body_text: "Kim" };
const quote = { original_from: "lee@example.com", original_date: "Jan 1", original_body_text: "Noon?", original_body_html: "<p>Noon?</p>" };

test("a reply opens with the text, the signature and the quote, and only the text is the person's own", () => {
  const { html, text, own } = open({ text: "Sure.", signature, quote }).content();
  expect(own).toBe("Sure.");
  expect(text).toContain("On Jan 1, lee@example.com wrote:");
  expect(html.indexOf("Sure.")).toBeLessThan(html.indexOf("Kim"));
  expect(html.indexOf("Kim")).toBeLessThan(html.indexOf("Noon?"));
});

test("a draft comes back as it was saved", () => {
  const first = open({ text: "한글 본문\nsecond line", signature, quote });
  first.run({ do: "template", body: { body_html: '<h2>Plan</h2><ul><li><p><strong>one</strong></p></li><li><p><em>two</em></p></li></ul><p><a href="https://example.com">site</a></p><p><img src="data:image/png;base64,AAAA" alt="a"></p>', body_text: "" } });
  const saved = first.content();
  const again = open({ html: saved.html }).content();
  expect(again).toEqual(saved);
});

test("another signature takes the place of the first, and the rest stays", () => {
  const editor = open({ text: "Sure.", signature, quote });
  editor.run({ do: "signature", signature: { body_html: "<p>Best, Park</p>", body_text: "Best, Park" } });
  expect(editor.content().html).not.toContain("Kim");
  expect(editor.content().html).toContain("Best, Park");
  editor.run({ do: "signature", signature: null });
  const { html, own } = editor.content();
  expect(html).not.toContain("Park");
  expect(html).toContain("Noon?");
  expect(own).toBe("Sure.");
});

test("a new version of the text that comes after a change is not taken", () => {
  const editor = open({ text: "Send it now.", signature, quote });
  editor.run({ do: "rewrite", was: "Something else", text: "Please send it." });
  expect(editor.events).toContainEqual({ on: "rewriteRefused" });
  expect(editor.content().own).toBe("Send it now.");
  editor.run({ do: "rewrite", was: "Send it now.", text: "Please <send> it." });
  expect(editor.content().own).toBe("Please <send> it.");
  expect(editor.content().html).toContain("Noon?");
});

test("nothing that runs or calls out comes in with a draft", () => {
  const { html } = open({ html: '<p onclick="steal()">a</p><script>steal()</script><img src="x" onerror="steal()"><a href="javascript:steal()">b</a>' }).content();
  expect(html).not.toMatch(/steal/);
});

test("plain text has no formatting", () => {
  const editor = open({ html: "<p><strong>one</strong></p><p>two</p>" });
  editor.run({ do: "plain", on: true });
  expect(editor.content()).toMatchObject({ text: expect.stringMatching(/one\s+two/), html: expect.not.stringContaining("<strong>") });
});
