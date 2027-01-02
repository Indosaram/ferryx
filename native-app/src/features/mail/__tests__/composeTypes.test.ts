import type { MutableRefObject } from "react";
import {
  EMAIL_RE,
  isAllowedInlineImageSrc,
  isAllowedLinkHref,
  type MailComposeScreenProps,
  type RichTextComposerProps,
  type RichTextEditorCommands,
  type RichTextEditorFlushResult,
  type SanitizeEmailHtmlFn,
} from "../composeTypes";

type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2
    ? true
    : false;

function assertType<T extends true>(value: T): T {
  return value;
}

describe("mail compose types and validators", () => {
  it("requires async getHtml and async flushRef contracts for bridge-backed editors", async () => {
    expect(
      assertType<Equal<ReturnType<RichTextEditorCommands["getHtml"]>, Promise<string>>>(true),
    ).toBe(true);
    expect(
      assertType<
        Equal<
          NonNullable<RichTextComposerProps["flushRef"]>,
          MutableRefObject<(() => Promise<RichTextEditorFlushResult>) | null>
        >
      >(true),
    ).toBe(true);
    expect(
      assertType<
        Equal<
          NonNullable<MailComposeScreenProps["flushRef"]>,
          MutableRefObject<(() => Promise<RichTextEditorFlushResult>) | null>
        >
      >(true),
    ).toBe(true);

    const flushRef: NonNullable<RichTextComposerProps["flushRef"]> = {
      current: async () => ({ html: "<p>Final edit</p>", hadPendingEdit: true }),
    };
    const flushed = await flushRef.current?.();
    expect(flushed).toEqual({ html: "<p>Final edit</p>", hadPendingEdit: true });
  });

  it("requires sanitizeEmailHtml on compose props and enforces link/image URL allowlists", () => {
    expect(
      assertType<Equal<RichTextComposerProps["sanitizeEmailHtml"], SanitizeEmailHtmlFn>>(true),
    ).toBe(true);
    expect(
      assertType<Equal<MailComposeScreenProps["sanitizeEmailHtml"], SanitizeEmailHtmlFn>>(true),
    ).toBe(true);

    expect(isAllowedLinkHref("https://example.com/docs?a=1")).toBe(true);
    expect(isAllowedLinkHref("http://example.com")).toBe(true);
    expect(isAllowedLinkHref("mailto:alice@example.com")).toBe(true);
    expect(isAllowedLinkHref("javascript:alert(1)")).toBe(false);
    expect(isAllowedLinkHref("JAVASCRIPT:alert(1)")).toBe(false);
    expect(isAllowedLinkHref("data:text/html,<script>alert(1)</script>")).toBe(false);
    expect(isAllowedLinkHref("file:///etc/passwd")).toBe(false);
    expect(isAllowedLinkHref("   ")).toBe(false);

    expect(isAllowedInlineImageSrc("data:image/png;base64,iVBORw0KGgo=")).toBe(true);
    expect(isAllowedInlineImageSrc("data:image/jpeg;base64,/9j/4AAQ")).toBe(true);
    expect(isAllowedInlineImageSrc("data:image/svg+xml;base64,PHN2Zz4=")).toBe(false);
    expect(isAllowedInlineImageSrc("data:text/html;base64,PHNjcmlwdD4=")).toBe(false);
    expect(isAllowedInlineImageSrc("file:///tmp/photo.png")).toBe(false);
    expect(isAllowedInlineImageSrc("https://example.com/photo.png")).toBe(false);
  });

  it("rejects malformed recipient domains in EMAIL_RE", () => {
    expect(EMAIL_RE.test("alice@example.com")).toBe(true);
    expect(EMAIL_RE.test("alice+tag@sub.example.co.uk")).toBe(true);
    expect(EMAIL_RE.test("alice@example..com")).toBe(false);
    expect(EMAIL_RE.test("alice@.com")).toBe(false);
    expect(EMAIL_RE.test("alice@example.")).toBe(false);
    expect(EMAIL_RE.test("alice@example.c")).toBe(false);
  });
});
