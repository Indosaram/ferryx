// @vitest-environment node
//
// Runs the real agent page observer (crates/ferryx-browser/src/browser/agent/observe.js) in a jsdom page
// the way the host does: `(<source>)(<op>)` evaluated as page script. Covers stable refs
// across node replacement, a page that tampers with the globals the observer would otherwise
// use, password values, frames, postcondition checks and the identity check before acting.
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { JSDOM } from "jsdom";
import { describe, expect, it } from "vitest";

const SOURCE = readFileSync(resolve(__dirname, "../../../crates/ferryx-browser/src/browser/agent/observe.js"), "utf8");
const KEY = "__ferryxAgentTest";
const FIELDS = ["isolated", "max", "ref", "expect", "action", "check", "mode", "maxChars"] as const;

type ObservedElement = {
  reference: string;
  role: string;
  name: string;
  tagName: string;
  disabled: boolean;
  checked: boolean | null;
};
type Observation = {
  ok: true;
  url: string;
  title: string;
  doc: string;
  elements: ObservedElement[];
  frames: { kind: string; title: string; src: string; entered: boolean; reason?: string }[];
  truncated: boolean;
};
type Failure = { ok: false; code: string; message: string };

function page(body: string, beforeScript = "") {
  const dom = new JSDOM(`<!DOCTYPE html><html><head><title>Fixture</title></head><body>${body}</body></html>`, {
    url: "http://127.0.0.1:18761/replace",
    runScripts: "outside-only",
  });
  const evaluate = (code: string) => (dom.window as unknown as { eval: (code: string) => unknown }).eval(code);
  if (beforeScript) evaluate(beforeScript);
  const run = (op: Record<string, unknown>) => {
    const full: Record<string, unknown> = { key: KEY };
    for (const field of FIELDS) full[field] = null;
    Object.assign(full, op);
    // The host serializes the op with serde_json; the page sees an object literal.
    return evaluate(`(${SOURCE})(${JSON.stringify(full)})`) as Observation | Failure | Record<string, unknown>;
  };
  const observe = () => {
    const result = run({ op: "observe", max: 1000 }) as Observation;
    expect(result.ok).toBe(true);
    return result;
  };
  const fingerprint = (element: ObservedElement) =>
    `${element.tagName}\n${element.role}\n${element.role === "textbox" || element.role === "searchbox" ? "" : element.name}`;
  const act = (element: ObservedElement, action: Record<string, unknown>, expectOverride?: string) =>
    run({ op: "act", ref: element.reference, expect: expectOverride ?? fingerprint(element), action });
  return { dom, window: dom.window, document: dom.window.document, run, observe, act, fingerprint };
}

function find(observation: Observation, role: string, name: string): ObservedElement {
  const matches = observation.elements.filter((element) => element.role === role && element.name === name);
  expect(matches).toHaveLength(1);
  return matches[0];
}

describe("agent observe.js", () => {
  it("names elements by role and accessible name, never reads values, and lists frames", () => {
    const { observe } = page(`
      <label for="name">Name</label><input id="name" value="Ferryx draft">
      <label for="pw">Password</label><input id="pw" type="password" value="ferryx-fixture-password-7f3c9a">
      <input type="hidden" name="csrf" value="token-1">
      <button>Submit</button><a href="/docs">Docs</a>
      <input type="checkbox" aria-label="Remember" checked>
      <div hidden><button>Hidden action</button></div>
      <button disabled>Later</button>
      <iframe title="Other origin frame" src="http://127.0.0.1:18762/frame"></iframe>`);
    const observation = observe();
    const text = JSON.stringify(observation);
    expect(text).not.toContain("ferryx-fixture-password-7f3c9a");
    expect(text).not.toContain("Ferryx draft");
    expect(text).not.toContain("token-1");
    expect(text).not.toContain("Hidden action");
    expect(find(observation, "textbox", "Name").tagName).toBe("input");
    expect(find(observation, "textbox", "Password")).toBeTruthy();
    expect(find(observation, "button", "Submit").disabled).toBe(false);
    expect(find(observation, "button", "Later").disabled).toBe(true);
    expect(find(observation, "link", "Docs")).toBeTruthy();
    expect(find(observation, "checkbox", "Remember").checked).toBe(true);
    // jsdom loads no frame source: the frame shows an empty same-origin document, which the
    // observe enters (its cross-origin case is below).
    expect(observation.frames).toEqual([
      { kind: "iframe", title: "Other origin frame", src: "http://127.0.0.1:18762/frame", entered: true },
    ]);
    expect(observation.title).toBe("Fixture");
    expect(observation.truncated).toBe(false);
  });

  it("gives the element picker's pick the ref an observe names it by", () => {
    const { window, document, run, observe } = page(`<button id="picked">Picked action</button>`);
    expect(run({ op: "pickRef" })).toMatchObject({ ok: false, code: "stale" });
    (window as unknown as { __ferryxWorld: unknown }).__ferryxWorld = {
      picker: { target: document.getElementById("picked") },
    };
    const picked = run({ op: "pickRef" }) as { ok: true; ref: string; tag: string; role: string; name: string };
    expect(picked).toMatchObject({ ok: true, tag: "button", role: "button", name: "Picked action" });
    expect(find(observe(), "button", "Picked action").reference).toBe(picked.ref);
  });

  it("keeps a node's ref across observes and fails a replaced node as stale", () => {
    const { document, window, observe, act } = page(`<section id="slot"><button id="target">Target action</button></section>`);
    const first = find(observe(), "button", "Target action");
    expect(find(observe(), "button", "Target action").reference).toBe(first.reference);

    let clicks = 0;
    const replacement = document.createElement("button");
    replacement.textContent = "Target action";
    replacement.addEventListener("click", () => {
      clicks += 1;
    });
    document.getElementById("target")!.replaceWith(replacement);

    expect(act(first, { type: "click" })).toMatchObject({ ok: false, code: "stale" });
    expect(clicks).toBe(0);
    const next = find(observe(), "button", "Target action");
    expect(next.reference).not.toBe(first.reference);
    expect(act(next, { type: "click" })).toEqual({ ok: true });
    expect(clicks).toBe(1);
    expect(window.document.title).toBe("Fixture");
  });

  it("refuses a node whose identity changed and a ref from another document", () => {
    const { document, observe, act, run } = page(`<button id="go">Pay</button>`);
    const pay = find(observe(), "button", "Pay");
    document.getElementById("go")!.textContent = "Delete account";
    expect(act(pay, { type: "click" })).toMatchObject({ ok: false, code: "changed" });

    const other = page(`<button>Pay</button>`);
    other.observe();
    expect(other.act(pay, { type: "click" })).toMatchObject({ ok: false, code: "stale" });
    expect(run({ op: "act", ref: "nodot", expect: "", action: { type: "click" } })).toMatchObject({ ok: false, code: "stale" });
  });

  it("refuses to act on a document it never observed", () => {
    const { run } = page(`<button>Pay</button>`);
    expect(run({ op: "act", ref: "x.1", expect: "", action: { type: "click" } })).toMatchObject({ ok: false, code: "stale" });
  });

  it("works on a page that replaced the DOM and builtin globals it would use", () => {
    // The /replace fixture's tampering plus builtins the observer's own bookkeeping would use.
    const tamper = `
      window.__events = [];
      window.__valueOf = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').get;
      document.querySelector = function () { return null; };
      document.querySelectorAll = function () { return []; };
      Document.prototype.querySelectorAll = function () { return []; };
      document.getElementById = function () { return null; };
      Element.prototype.getAttribute = function () { return 'tampered'; };
      Element.prototype.getBoundingClientRect = function () { return { x: 0, y: 0, width: 0, height: 0, top: 0, left: 0 }; };
      HTMLElement.prototype.click = function () { window.__events.push('tampered-click'); };
      EventTarget.prototype.dispatchEvent = function () { window.__events.push('tampered-dispatch'); return true; };
      Object.defineProperty(HTMLInputElement.prototype, 'value', {
        set: function () { window.__events.push('tampered-value'); },
        get: function () { return ''; },
      });
      Map.prototype.get = function () { return undefined; };
      WeakMap.prototype.get = function () { return 'forged.1'; };
      Array.prototype.push = function () { throw new Error('tampered push'); };
      Object.defineProperty(Object.prototype, 'expect', { get: function () { return 'forged'; }, configurable: true });
      window.JSON = { parse: function () { throw new Error('tampered'); }, stringify: function () { return '"tampered"'; } };
    `;
    const { window, document, observe, act } = page(
      `<button id="target">Target action</button><label for="n">Name</label><input id="n" name="n">`,
      tamper,
    );
    const pageWindow = window as unknown as { __events: string[]; __valueOf: (this: unknown) => string };
    const button = document.body.firstElementChild!;
    const input = document.body.lastElementChild!;
    let clicked = 0;
    button.addEventListener("click", () => {
      clicked += 1;
    });

    const observation = observe();
    const target = find(observation, "button", "Target action");
    const name = find(observation, "textbox", "Name");
    expect(target.reference.startsWith(`${observation.doc}.`)).toBe(true);
    expect(act(target, { type: "click" })).toEqual({ ok: true });
    expect(clicked).toBe(1);
    expect(act(name, { type: "fill", value: "Ferryx" })).toEqual({ ok: true });
    expect(pageWindow.__valueOf.call(input)).toBe("Ferryx");
    expect(pageWindow.__events).toEqual([]);
  });

  it("checks postconditions against page state only", () => {
    const { run, document } = page(`<p id="out">Idle</p>`);
    const check = (kind: string, value: string) => run({ op: "check", check: { kind, value } });
    expect(check("text", "Saved")).toEqual({ ok: true, matched: false });
    document.getElementById("out")!.textContent = "Saved";
    expect(check("text", "Saved")).toEqual({ ok: true, matched: true });
    expect(check("selector", "#out")).toEqual({ ok: true, matched: true });
    expect(check("selector", "#missing")).toEqual({ ok: true, matched: false });
    expect(check("selector", "[[")).toMatchObject({ ok: false, code: "selector" });
    expect(check("url", "/replace")).toEqual({ ok: true, matched: true });
    // The load check follows document.readyState, whatever jsdom reports for this page.
    expect(check("load", "interactive")).toEqual({ ok: true, matched: document.readyState !== "loading" });
    expect(check("script", "true")).toMatchObject({ ok: false, code: "unsupported" });
  });

  it("fills, selects, checks and types through the element's own state", () => {
    const { document, observe, act } = page(`
      <label for="n">Name</label><input id="n">
      <label for="c">Country</label><select id="c"><option value="kr">Korea</option><option value="us">United States</option></select>
      <input id="t" type="checkbox" aria-label="Terms">
      <label for="note">Note</label><textarea id="note">ab</textarea>`);
    const changes: string[] = [];
    for (const id of ["n", "c", "t", "note"]) {
      document.getElementById(id)!.addEventListener("change", () => changes.push(id));
    }
    const observation = observe();
    expect(act(find(observation, "textbox", "Name"), { type: "fill", value: "Ferryx" })).toEqual({ ok: true });
    expect((document.getElementById("n") as HTMLInputElement).value).toBe("Ferryx");
    expect(act(find(observation, "combobox", "Country"), { type: "select", value: "United States" })).toEqual({ ok: true });
    expect((document.getElementById("c") as HTMLSelectElement).value).toBe("us");
    expect(act(find(observation, "combobox", "Country"), { type: "select", value: "Mars" })).toMatchObject({ ok: false, code: "noOption" });
    const terms = find(observation, "checkbox", "Terms");
    expect(act(terms, { type: "check" })).toEqual({ ok: true });
    expect((document.getElementById("t") as HTMLInputElement).checked).toBe(true);
    expect(act(terms, { type: "check" }, `input\ncheckbox\nTerms`)).toEqual({ ok: true });
    expect((document.getElementById("t") as HTMLInputElement).checked).toBe(true);
    expect(act(find(observation, "textbox", "Note"), { type: "type", text: "c😀" })).toEqual({ ok: true });
    expect((document.getElementById("note") as HTMLTextAreaElement).value).toBe("abc😀");
    expect(changes).toEqual(["n", "c", "t", "note"]);
  });

  it("caps the element list and reports truncation", () => {
    const buttons = Array.from({ length: 5 }, (_, index) => `<button>B${index}</button>`).join("");
    const { run } = page(buttons);
    const result = run({ op: "observe", max: 3 }) as Observation;
    expect(result.elements).toHaveLength(3);
    expect(result.truncated).toBe(true);
  });

  it("text mode lists headings, landmarks, refs and text in order and never reads values", () => {
    const { run, act, fingerprint } = page(`
      <nav><a href="/docs">Docs</a></nav>
      <main>
        <h1>Release notes</h1>
        <p>Version   two adds
          <b>tabs</b>.</p>
        <label for="pw">Password</label><input id="pw" type="password" value="ferryx-fixture-password-7f3c9a">
        <textarea aria-label="Draft">secret draft text</textarea>
        <div hidden><h2>Hidden heading</h2></div>
        <script>var leaked = "script-body";</script>
        <button>Save</button>
      </main>`);
    const result = run({ op: "observe", mode: "text", max: 1000 }) as Observation & { text: string };
    expect(result.ok).toBe(true);
    const lines = result.text.split("\n");
    const save = result.elements.find((element) => element.role === "button" && element.name === "Save");
    const docs = result.elements.find((element) => element.role === "link" && element.name === "Docs");
    expect(save && docs).toBeTruthy();
    expect(lines).toEqual([
      "[nav]",
      `[${docs!.reference}] link "Docs"`,
      "[main]",
      "# Release notes",
      "Version two adds tabs .",
      "Password",
      expect.stringMatching(/^\[.+\] textbox "Password"$/),
      expect.stringMatching(/^\[.+\] textbox "Draft"$/),
      `[${save!.reference}] button "Save"`,
    ]);
    for (const leaked of ["ferryx-fixture-password-7f3c9a", "secret draft text", "Hidden heading", "script-body"]) {
      expect(JSON.stringify(result)).not.toContain(leaked);
    }
    // A text-mode ref is the same node ref an observe issues, so it can be acted on.
    expect(act(save!, { type: "click" }, fingerprint(save!))).toEqual({ ok: true });
  });

  it("text mode stops at maxChars and reports truncation", () => {
    const { run } = page(Array.from({ length: 50 }, (_, index) => `<p>Paragraph number ${index}</p>`).join(""));
    const result = run({ op: "observe", mode: "text", maxChars: 100 }) as Observation & { text: string };
    expect(result.truncated).toBe(true);
    expect(result.text.length).toBeLessThanOrEqual(100);
    expect(result.text.startsWith("Paragraph number 0\nParagraph number 1")).toBe(true);
  });
  describe("read (distilled content)", () => {
    type Read = {
      ok: true;
      url: string;
      title: string;
      byline: string | null;
      content: string;
      truncated: boolean;
      distilled: boolean;
      note: string | null;
    };
    const ARTICLE = `
      <header class="site-header"><nav><a href="/">Home</a> <a href="/pricing">Pricing</a></nav><div class="newsletter">Sign up for our newsletter</div></header>
      <aside class="sidebar"><h3>Popular posts</h3><ul><li><a href="/x">Other post one</a></li></ul></aside>
      <main><article>
        <header><h1>Ferryx ships distilled reads</h1><p class="byline">By Ada Lovelace</p></header>
        <p>Agents that browse the web spend most of their budget on navigation menus, cookie banners, and footers, so Ferryx distills a page first.</p>
        <h2>How it works</h2>
        <p>The reader scores every paragraph, weights its ancestors, and keeps the container with the most prose, as the <a href="/docs/read">read documentation</a> says, <strong>never</strong> remotely.</p>
        <p>Markup-looking text stays text: &lt;img src=x onerror=alert(1)&gt; and a <a href="javascript:window.__ran=true">script link</a> are inert.</p>
        <ul><li>Headings survive</li><li>Links survive<ul><li>even nested ones</li></ul></li></ul>
        <pre>ferryx browser read --format markdown</pre>
        <div class="share-buttons"><a href="https://social.test/share">Share this post</a></div>
        <form><input type="password" value="ferryx-fixture-password-7f3c9a"><button>Subscribe</button></form>
        <script>var leaked = "script-body";</script>
        <div hidden><p>Hidden paragraph that must never be read by the distiller at all.</p></div>
      </article></main>
      <footer><p>Copyright 2026 Ferryx footer junk. All rights reserved, forever and ever.</p></footer>`;
    const NO_ARTICLE = `
      <nav><a href="/">Home</a> <a href="/settings">Settings</a></nav>
      <div class="app"><h1>Dashboard</h1><div class="card"><span>3 builds running</span></div><div class="card"><span>Last deploy: ok</span></div><button>Refresh</button></div>
      <footer>Footer links</footer>`;
    const CHROME = ["Home", "Pricing", "newsletter", "Popular posts", "Other post one", "Share this post", "footer junk"];
    const read = (run: ReturnType<typeof page>["run"], mode: string, extra: Record<string, unknown> = {}) =>
      run({ op: "read", mode, maxChars: 20000, ...extra }) as Read;

    it("distills an article to markdown with its title, byline, headings and links and drops page chrome", () => {
      const { run } = page(ARTICLE);
      const result = read(run, "markdown");
      expect(result.ok).toBe(true);
      expect(result.distilled).toBe(true);
      expect(result.note).toBeNull();
      expect(result.byline).toBe("By Ada Lovelace");
      const blocks = result.content.split("\n\n");
      expect(blocks[0]).toBe("# Ferryx ships distilled reads");
      expect(blocks).toContain("## How it works");
      expect(result.content).toContain("[read documentation](http://127.0.0.1:18761/docs/read)");
      expect(result.content).toContain("**never**");
      expect(result.content).toContain("- Headings survive\n- Links survive\n  - even nested ones");
      expect(result.content).toContain("```\nferryx browser read --format markdown\n```");
      for (const chrome of CHROME) expect(result.content).not.toContain(chrome);
    });

    it("distills the same article to plain text in the isolated world too", () => {
      const { run } = page(ARTICLE);
      const result = read(run, "text", { isolated: true });
      expect(result.distilled).toBe(true);
      expect(result.content.split("\n\n")[0]).toBe("Ferryx ships distilled reads");
      expect(result.content).toContain("as the read documentation says, never remotely.");
      expect(result.content).not.toMatch(/^#/m);
      expect(result.content).not.toContain("](");
      for (const chrome of CHROME) expect(result.content).not.toContain(chrome);
    });

    it("keeps extracted content inert and never reads values, scripts or hidden text", () => {
      const { run, window, document } = page(ARTICLE);
      const before = document.documentElement.outerHTML;
      const result = read(run, "markdown");
      expect(document.documentElement.outerHTML).toBe(before);
      expect((window as unknown as { __ran?: boolean }).__ran).toBeUndefined();
      // Page text that looks like markup is escaped, a script URL keeps only its label.
      expect(result.content).toContain("\\<img src=x onerror=alert(1)>");
      expect(result.content).toContain("a script link are inert");
      expect(result.content).not.toContain("javascript:");
      for (const leaked of ["ferryx-fixture-password-7f3c9a", "script-body", "Hidden paragraph", "Subscribe"]) {
        expect(JSON.stringify(result)).not.toContain(leaked);
      }
    });

    it("reads a page with no article as best-effort text with a note instead of failing", () => {
      const { run } = page(NO_ARTICLE);
      const result = read(run, "markdown");
      expect(result.ok).toBe(true);
      expect(result.distilled).toBe(false);
      expect(result.note).toEqual(expect.any(String));
      expect(result.content).toBe("# Dashboard\n\n3 builds running\n\nLast deploy: ok");
    });

    it("distills on a page that replaced the DOM and builtin globals it would use", () => {
      const tamper = `
        Document.prototype.querySelectorAll = function () { return []; };
        Element.prototype.querySelectorAll = function () { return []; };
        Element.prototype.getAttribute = function () { return 'nav'; };
        Object.defineProperty(Node.prototype, 'textContent', { get: function () { return 'forged'; }, configurable: true });
        Map.prototype.get = function () { return undefined; };
        Array.prototype.push = function () { throw new Error('tampered push'); };
        String.prototype.replace = function () { return 'forged'; };
        RegExp.prototype.test = function () { return true; };
      `;
      const { run } = page(ARTICLE, tamper);
      const result = read(run, "markdown");
      expect(result.distilled).toBe(true);
      expect(result.content.split("\n\n")[0]).toBe("# Ferryx ships distilled reads");
      expect(result.content).not.toContain("forged");
    });

    it("stops at maxChars and reports truncation", () => {
      const { run } = page(ARTICLE);
      const result = read(run, "markdown", { maxChars: 120 });
      expect(result.truncated).toBe(true);
      expect(result.content.length).toBeLessThanOrEqual(120);
      expect(result.content.startsWith("# Ferryx ships distilled reads")).toBe(true);
    });

    it("refuses an unknown read format through the envelope", () => {
      const { run } = page(ARTICLE);
      expect(run({ op: "read", mode: "pdf" })).toMatchObject({ ok: false, code: "unsupported" });
    });
  });
  describe("frames", () => {
    /** A page whose iframe document holds `inner` (same origin: jsdom loads no frame source). */
    function framed(inner: string, op: Record<string, unknown> = {}) {
      const fixture = page(`<button>Top</button><iframe title="Embedded"></iframe>`);
      const frame = fixture.document.querySelector("iframe")!;
      frame.contentDocument!.body.innerHTML = inner;
      const observe = () => fixture.run({ op: "observe", max: 1000, ...op }) as Observation;
      return { ...fixture, frame, inner: frame.contentDocument!, observe };
    }

    it("enters a same-origin frame and acts on its elements by ref", () => {
      const { inner, observe, act } = framed(`<button id="inner">Inner action</button>`);
      let clicks = 0;
      inner.getElementById("inner")!.addEventListener("click", () => {
        clicks += 1;
      });
      const observation = observe();
      expect(observation.frames).toEqual([{ kind: "iframe", title: "Embedded", src: "", entered: true }]);
      const button = find(observation, "button", "Inner action");
      expect(find(observation, "button", "Top")).toBeTruthy();
      // One store for the whole observe: the frame's refs carry the top document's token.
      expect(button.reference.split(".")[0]).toBe(observation.doc);
      expect(act(button, { type: "click" })).toEqual({ ok: true });
      expect(clicks).toBe(1);
    });

    it("fails a frame element replaced since the observe as stale and a changed one as changed", () => {
      const { inner, observe, act } = framed(`<button id="inner">Inner action</button>`);
      const button = find(observe(), "button", "Inner action");
      inner.getElementById("inner")!.textContent = "Renamed";
      expect(act(button, { type: "click" })).toMatchObject({ ok: false, code: "changed" });
      inner.body.innerHTML = `<button>Inner action</button>`;
      expect(act(button, { type: "click" })).toMatchObject({ ok: false, code: "stale" });
    });

    it("fills inside a frame but never reads a frame's password value", () => {
      const { inner, observe, act } = framed(
        `<label for="q">Query</label><input id="q"><label for="pw">Secret</label><input id="pw" type="password" value="frame-password-9b1d">`,
      );
      const observation = observe();
      expect(JSON.stringify(observation)).not.toContain("frame-password-9b1d");
      const query = find(observation, "textbox", "Query");
      expect(act(query, { type: "fill", value: "ferryx" })).toEqual({ ok: true });
      expect((inner.getElementById("q") as HTMLInputElement).value).toBe("ferryx");
      const secret = find(observation, "textbox", "Secret");
      expect(act(secret, { type: "fill", value: "x" })).toMatchObject({ ok: false, code: "BROWSER_CREDENTIAL_BLOCKED" });
    });

    it("lists a frame it cannot reach with the frame_unsupported reason and none of its content", () => {
      // An isolated-world run uses the page's own accessors; a cross-origin frame's document is
      // null there, which this stands in for.
      const fixture = page(`<button>Top</button><iframe title="Other origin" src="https://other.test/embed"></iframe>`);
      const frame = fixture.document.querySelector("iframe")!;
      const proto = fixture.window.HTMLIFrameElement.prototype;
      const original = Object.getOwnPropertyDescriptor(proto, "contentDocument")!;
      Object.defineProperty(proto, "contentDocument", {
        configurable: true,
        get(this: HTMLIFrameElement) {
          return this === frame ? null : original.get!.call(this);
        },
      });
      const observation = fixture.run({ op: "observe", isolated: true, max: 1000 }) as Observation;
      expect(observation.frames).toEqual([
        { kind: "iframe", title: "Other origin", src: "https://other.test/embed", entered: false, reason: "frame_unsupported" },
      ]);
      expect(observation.elements.map((element) => element.name)).toEqual(["Top"]);
    });

    it("does not enter a hidden frame", () => {
      const fixture = page(`<iframe hidden title="Invisible"></iframe>`);
      fixture.document.querySelector("iframe")!.contentDocument!.body.innerHTML = `<button>Ghost</button>`;
      const observation = fixture.observe();
      expect(observation.frames).toEqual([{ kind: "iframe", title: "Invisible", src: "", entered: false }]);
      expect(observation.elements).toEqual([]);
    });

    it("text mode walks a same-origin frame between frame markers", () => {
      const { observe } = framed(`<p>Frame paragraph</p><button>Inner</button>`, { mode: "text", maxChars: 2000 });
      const result = observe() as Observation & { text: string };
      const lines = result.text.split("\n");
      expect(lines[0]).toMatch(/^\[.+\] button "Top"$/);
      expect(lines.slice(1)).toEqual(["[frame]", "Frame paragraph", expect.stringMatching(/^\[.+\] button "Inner"$/), "[/frame]"]);
    });
  });
});
