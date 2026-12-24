// @vitest-environment node
//
// Reader view over the real distiller: the fixture pages run through observe.js `read` the way
// the host does (`(<source>)(<op>)` as page script), then through the reader's shaping.
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { JSDOM } from "jsdom";
import { describe, expect, it, vi } from "vitest";

import {
  isBrowserReaderOpen,
  readerLinkUrl,
  readerViewFromRead,
  setBrowserReaderOpen,
  toggleBrowserReader,
  type BrowserReaderRead,
} from "./browserReader";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const SOURCE = readFileSync(resolve(__dirname, "../../../crates/ferryx-browser/src/browser/agent/observe.js"), "utf8");
const PAGE_URL = "https://blog.test/posts/reader";

/** The same op `cmd_browser_reader_read` sends: markdown, the largest read. */
function readFixture(body: string): BrowserReaderRead {
  const dom = new JSDOM(`<!DOCTYPE html><html><head><title>Fixture page</title></head><body>${body}</body></html>`, {
    url: PAGE_URL,
    runScripts: "outside-only",
  });
  const op: Record<string, unknown> = { key: "__ferryxReaderTest" };
  for (const field of ["isolated", "max", "ref", "expect", "action", "check", "mode", "maxChars"]) op[field] = null;
  Object.assign(op, { op: "read", mode: "markdown", isolated: true, maxChars: 200000 });
  const raw = (dom.window as unknown as { eval: (code: string) => unknown }).eval(`(${SOURCE})(${JSON.stringify(op)})`);
  const result = raw as BrowserReaderRead & { ok: boolean };
  expect(result.ok).toBe(true);
  return result;
}

const ARTICLE = `
  <header class="site-header"><nav><a href="/">Home</a> <a href="/pricing">Pricing</a></nav></header>
  <aside class="sidebar"><h3>Popular posts</h3><ul><li><a href="/x">Other post</a></li></ul></aside>
  <main><article>
    <header><h1>Reading without the clutter</h1><p class="byline">By Grace Hopper</p></header>
    <p>A reader view keeps the article and drops navigation, sidebars and footers so the text is the only thing on screen.</p>
    <h2>Why it matters</h2>
    <p>Long posts are easier to follow in one calm column, as the <a href="/docs/reader">reader guide</a> explains in detail.</p>
    <div class="share-buttons"><a href="https://social.test/share">Share this post</a></div>
  </article></main>
  <footer><p>Copyright 2026 footer links and other page chrome that is not article text.</p></footer>`;

const DASHBOARD = `
  <nav><a href="/">Home</a> <a href="/settings">Settings</a></nav>
  <div class="app"><h1>Dashboard</h1><div class="card"><span>3 builds running</span></div><button>Refresh</button></div>`;

describe("readerViewFromRead on distilled fixture pages", () => {
  it("shows an article with its title and byline in the header and only the article body below", () => {
    const view = readerViewFromRead(readFixture(ARTICLE));
    expect(view.kind).toBe("article");
    if (view.kind !== "article") return;
    expect(view.title).toBe("Reading without the clutter");
    expect(view.byline).toBe("By Grace Hopper");
    expect(view.body.startsWith("A reader view keeps the article")).toBe(true);
    expect(view.body).toContain("## Why it matters");
    expect(view.body).not.toContain("# Reading without the clutter");
    expect(view.body).not.toContain("By Grace Hopper");
    for (const chrome of ["Pricing", "Popular posts", "Share this post", "footer links"]) {
      expect(view.body).not.toContain(chrome);
    }
  });

  it("gives a page with no article the typed no-readable-content state with its text on offer", () => {
    const view = readerViewFromRead(readFixture(DASHBOARD));
    expect(view.kind).toBe("no-readable-content");
    if (view.kind !== "no-readable-content") return;
    expect(view.reason).toEqual(expect.any(String));
    expect(view.pageText).toContain("3 builds running");
  });

  it("gives an empty page the no-readable-content state with no text to offer", () => {
    const view = readerViewFromRead(readFixture(""));
    expect(view).toMatchObject({ kind: "no-readable-content", pageText: null });
  });

  it("treats a distilled read with nothing past its title as no readable content", () => {
    const read: BrowserReaderRead = {
      url: PAGE_URL,
      title: "Only a title",
      content: "# Only a title",
      truncated: false,
      byline: null,
      distilled: true,
      note: null,
    };
    expect(readerViewFromRead(read).kind).toBe("no-readable-content");
  });
});

describe("readerLinkUrl", () => {
  it("resolves a relative link against the page and keeps web links", () => {
    expect(readerLinkUrl("/docs/reader", PAGE_URL)).toBe("https://blog.test/docs/reader");
    expect(readerLinkUrl("http://other.test/a", PAGE_URL)).toBe("http://other.test/a");
  });

  it("refuses links that are not web pages", () => {
    for (const href of ["javascript:alert(1)", "data:text/html,x", "file:///etc/passwd", undefined]) {
      expect(readerLinkUrl(href, PAGE_URL)).toBeNull();
    }
  });
});

describe("per-tab reader toggle", () => {
  it("toggles one tab without touching another", () => {
    toggleBrowserReader("tab-a");
    expect(isBrowserReaderOpen("tab-a")).toBe(true);
    expect(isBrowserReaderOpen("tab-b")).toBe(false);
    toggleBrowserReader("tab-a");
    expect(isBrowserReaderOpen("tab-a")).toBe(false);
    setBrowserReaderOpen("tab-b", true);
    expect(isBrowserReaderOpen("tab-b")).toBe(true);
    setBrowserReaderOpen("tab-b", false);
  });
});
