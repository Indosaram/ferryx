import {
  createRichTextBuffer,
  getToolbarVisibility,
  handleBackspaceInCompose,
  handleEnterInQuoteHeader,
  INITIAL_LINK_BAR_STATE,
  isTransactionAllowed,
  loadInlineImage,
  type MahoBlockNode,
  type MahoDocument,
  MAX_INLINE_IMAGE_BYTES,
  reduceLinkBar,
  relocateCaretFromQuoteHeader,
  RICH_TEXT_DEBOUNCE_MS,
  stripQuoteHeadersFromSlice,
  validateLinkUrl,
} from "../richText";
import { FakeClock } from "./testClock";

describe("RichText toolbar & link bar", () => {
  it("hides strike/blockquote/separators on mobile while preserving undo/redo (Defect #6 fix)", () => {
    const mobile = getToolbarVisibility("mobile");
    expect(mobile.bold).toBe(true);
    expect(mobile.image).toBe(true);
    expect(mobile.strike).toBe(false);
    expect(mobile.blockquote).toBe(false);
    expect(mobile.separators).toBe(false);
    expect(mobile.undo).toBe(true);
    expect(mobile.redo).toBe(true);

    const desktop = getToolbarVisibility("desktop");
    expect(desktop.strike).toBe(true);
    expect(desktop.blockquote).toBe(true);
    expect(desktop.separators).toBe(true);
  });

  it("blocks javascript: URLs and allows https/http/mailto (Defect #1 fix)", () => {
    expect(validateLinkUrl("javascript:alert(1)")).toEqual({
      kind: "invalid",
      reason: "DISALLOWED_SCHEME",
    });
    expect(validateLinkUrl("https://example.com/path")).toEqual({
      kind: "set",
      href: "https://example.com/path",
    });
    expect(validateLinkUrl("mailto:alice@example.com")).toEqual({
      kind: "set",
      href: "mailto:alice@example.com",
    });
    expect(validateLinkUrl("   ")).toEqual({ kind: "unset" });
  });

  it("handles link bar open, submit, unset, and escape cleanly", () => {
    const opened = reduceLinkBar(INITIAL_LINK_BAR_STATE, {
      type: "open",
      currentHref: "https://example.com",
    });
    expect(opened.state.open).toBe(true);
    expect(opened.state.draftUrl).toBe("https://example.com");

    const invalid = reduceLinkBar(
      reduceLinkBar(opened.state, { type: "change", value: "javascript:void(0)" }).state,
      { type: "submit" },
    );
    expect(invalid.command).toBeNull();
    expect(invalid.state.error).toBe("DISALLOWED_SCHEME");
    expect(invalid.state.open).toBe(true);

    const unset = reduceLinkBar(
      reduceLinkBar(opened.state, { type: "change", value: "" }).state,
      { type: "submit" },
    );
    expect(unset.command).toEqual({ kind: "unsetLink" });
    expect(unset.state.open).toBe(false);

    const escaped = reduceLinkBar(opened.state, { type: "escape" });
    expect(escaped.state).toEqual(INITIAL_LINK_BAR_STATE);
  });
});

describe("Inline image loading", () => {
  it("rejects images over 2 MB before reading", async () => {
    const readAsDataUrl = jest.fn<Promise<string>, [string]>();
    const result = await loadInlineImage(
      { fileId: "f1", fileName: "huge.png", sizeBytes: MAX_INLINE_IMAGE_BYTES + 1, mimeType: "image/png" },
      { readAsDataUrl },
      () => false,
    );
    expect(readAsDataUrl).not.toHaveBeenCalled();
    expect(result?.ok).toBe(false);
    if (result && !result.ok) {
      expect(result.errorKey).toBe("compose.imageTooLarge");
    }
  });

  it("strips file extension for alt and guards against unmount/errors (Defect #3 fix)", async () => {
    const okResult = await loadInlineImage(
      { fileId: "f2", fileName: "holiday.photo.jpeg", sizeBytes: 1024, mimeType: "image/jpeg" },
      { readAsDataUrl: async () => "data:image/jpeg;base64,AAAA" },
      () => false,
    );
    expect(okResult).toEqual({ ok: true, src: "data:image/jpeg;base64,AAAA", alt: "holiday.photo" });

    let disposed = false;
    const unmounted = await loadInlineImage(
      { fileId: "f3", fileName: "pic.png", sizeBytes: 512, mimeType: "image/png" },
      {
        readAsDataUrl: async () => {
          disposed = true;
          return "data:image/png;base64,BBBB";
        },
      },
      () => disposed,
    );
    expect(unmounted).toBeNull();

    const failed = await loadInlineImage(
      { fileId: "f4", fileName: "broken.png", sizeBytes: 512, mimeType: "image/png" },
      { readAsDataUrl: async () => Promise.reject(new Error("IO error")) },
      () => false,
    );
    expect(failed?.ok).toBe(false);
    if (failed && !failed.ok) {
      expect(failed.errorKey).toBe("compose.imageReadFailed");
    }
  });
});

describe("RichTextBuffer debounce, flush, and external content protection", () => {
  it("fires onPendingEdit once on first edit, debounces 150ms, and does not drop edits on external content (Defect #2 fix)", () => {
    const clock = new FakeClock();
    const committed: string[] = [];
    const pendingSpy = jest.fn();

    const buffer = createRichTextBuffer({
      clock,
      initialHtml: "<p>Init</p>",
      onChange: (html) => committed.push(html),
      onPendingEdit: pendingSpy,
    });

    buffer.edit("<p>A</p>");
    buffer.edit("<p>AB</p>");
    expect(pendingSpy).toHaveBeenCalledTimes(1);
    expect(committed).toEqual([]);

    // External content arriving before 150ms must NOT wipe pending local edits.
    expect(buffer.applyExternalContent("<p>Stale</p>")).toBe(false);
    expect(buffer.currentHtml()).toBe("<p>AB</p>");

    clock.advance(RICH_TEXT_DEBOUNCE_MS - 1);
    expect(committed).toEqual([]);
    clock.advance(1);
    expect(committed).toEqual(["<p>AB</p>"]);
    expect(buffer.hasPendingEdit()).toBe(false);
  });

  it("flushes synchronously on boundary and emits synchronously when debounceMs <= 0", () => {
    const clock = new FakeClock();
    const committed: string[] = [];
    const buffer = createRichTextBuffer({
      clock,
      initialHtml: "",
      onChange: (html) => committed.push(html),
    });

    buffer.edit("<p>Draft</p>");
    expect(buffer.flush()).toEqual({ html: "<p>Draft</p>", flushed: true });
    expect(committed).toEqual(["<p>Draft</p>"]);
    expect(buffer.flush()).toEqual({ html: "<p>Draft</p>", flushed: false });

    const syncCommitted: string[] = [];
    const syncBuffer = createRichTextBuffer({
      clock,
      initialHtml: "",
      debounceMs: 0,
      onChange: (html) => syncCommitted.push(html),
    });
    syncBuffer.edit("<p>Sync</p>");
    expect(syncCommitted).toEqual(["<p>Sync</p>"]);
  });
});

describe("Quote & Signature structural invariants", () => {
  it("enforces I1 (immutable header text) and I3 (no header in own signature)", () => {
    const prev: MahoDocument = {
      children: [
        { type: "paragraph", text: "Hi" },
        { type: "mahoQuoteHeader", id: "q1", text: "On Jan 1, Alice wrote:" },
        { type: "mahoSignature", children: [{ type: "paragraph", text: "-- Me" }] },
      ],
    };

    const rewrittenHeader: MahoDocument = {
      children: [
        { type: "paragraph", text: "Hi" },
        { type: "mahoQuoteHeader", id: "q1", text: "Tampered" },
        { type: "mahoSignature", children: [{ type: "paragraph", text: "-- Me" }] },
      ],
    };
    expect(isTransactionAllowed(prev, rewrittenHeader)).toBe(false);
    expect(isTransactionAllowed(prev, rewrittenHeader, { wholeDocReplacement: true })).toBe(true);

    const emptiedHeader: MahoDocument = {
      children: [
        { type: "paragraph", text: "Hi" },
        { type: "mahoQuoteHeader", id: "q1", text: "" },
        { type: "mahoSignature", children: [{ type: "paragraph", text: "-- Me" }] },
      ],
    };
    expect(isTransactionAllowed(prev, emptiedHeader)).toBe(true);

    const headerInSig: MahoDocument = {
      children: [
        { type: "paragraph", text: "Hi" },
        { type: "mahoQuoteHeader", id: "q1", text: "On Jan 1, Alice wrote:" },
        {
          type: "mahoSignature",
          children: [
            { type: "paragraph", text: "-- Me" },
            { type: "mahoQuoteHeader", id: "q2", text: "Injected" },
          ],
        },
      ],
    };
    expect(isTransactionAllowed(prev, headerInSig)).toBe(false);
  });

  it("strips mahoQuoteHeader to plain paragraph on paste", () => {
    const pasted: readonly MahoBlockNode[] = [
      { type: "mahoQuoteHeader", id: "q1", text: "On Jan 1:" },
      { type: "blockquote", mahoQuote: "true", children: [{ type: "mahoQuoteHeader", id: "q2", text: "Nested" }] },
    ];
    expect(stripQuoteHeadersFromSlice(pasted)).toEqual([
      { type: "paragraph", text: "On Jan 1:" },
      { type: "blockquote", mahoQuote: "true", children: [{ type: "paragraph", text: "Nested" }] },
    ]);
  });

  it("relocates caret past >64 consecutive headers (I2 + Defect #8 fix)", () => {
    const manyHeaders: MahoBlockNode[] = [];
    for (let i = 0; i < 70; i++) {
      manyHeaders.push({ type: "mahoQuoteHeader", id: `h${i}`, text: `Header ${i}` });
    }
    const doc: MahoDocument = {
      children: [
        { type: "paragraph", text: "Top" },
        ...manyHeaders,
        { type: "paragraph", text: "Bottom" },
      ],
    };
    const result = relocateCaretFromQuoteHeader(
      doc,
      { kind: "caret", path: [0], offset: 3 },
      { kind: "caret", path: [1], offset: 0 },
      { pointerPlacement: false, docChanged: false },
    );
    expect(result.relocated).toBe(true);
    expect(result.selection).toEqual({ kind: "caret", path: [71], offset: 0 });
  });

  it("handles Enter in header and Backspace barriers in quoted blockquote", () => {
    const doc: MahoDocument = {
      children: [
        { type: "mahoQuoteHeader", id: "q1", text: "On Jan 1:" },
        {
          type: "blockquote",
          mahoQuote: "true",
          children: [
            { type: "paragraph", text: "Line 1" },
            { type: "paragraph", text: "Line 2" },
          ],
        },
      ],
    };

    const enterAtStart = handleEnterInQuoteHeader(doc, { kind: "caret", path: [0], offset: 0 });
    expect(enterAtStart.handled).toBe(true);
    expect(enterAtStart.doc.children[0]).toEqual({ type: "paragraph", text: "" });
    expect(enterAtStart.selection).toEqual({ kind: "caret", path: [0], offset: 0 });

    // First non-empty child in quoted blockquote is an inert barrier.
    const barrier = handleBackspaceInCompose(doc, { kind: "caret", path: [1, 0], offset: 0 });
    expect(barrier.handled).toBe(true);
    expect(barrier.doc).toBe(doc);

    // Second paragraph joins explicitly with preceding paragraph.
    const joined = handleBackspaceInCompose(doc, { kind: "caret", path: [1, 1], offset: 0 });
    expect(joined.handled).toBe(true);
    expect(joined.selection).toEqual({ kind: "caret", path: [1, 0], offset: 6 });
    const quoteNode = joined.doc.children[1];
    expect(quoteNode?.type === "blockquote" ? quoteNode.children : []).toEqual([
      { type: "paragraph", text: "Line 1Line 2" },
    ]);
  });
});
