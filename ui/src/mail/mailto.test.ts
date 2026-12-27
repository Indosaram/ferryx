import { describe, expect, it } from "vitest";
import { MAILTO_MAX_BYTES, parseMailtoUrl } from "./mailto";

describe("parseMailtoUrl", () => {
  it("parses to, cc, bcc, subject, and body", () => {
    const draft = parseMailtoUrl(
      "mailto:alice@example.com,bob@example.com?cc=carol@example.com&bcc=dave@example.com&subject=Hello%20World&body=Line%201%0ALine%202",
    );
    expect(draft).toEqual({
      to: ["alice@example.com", "bob@example.com"],
      cc: ["carol@example.com"],
      bcc: ["dave@example.com"],
      subject: "Hello World",
      body: "Line 1\nLine 2",
    });
  });

  it("ignores attachment parameters and unknown fields", () => {
    const draft = parseMailtoUrl(
      "mailto:alice@example.com?subject=Hi&attach=/etc/passwd&attachment=secret.pdf&attachments=a.txt&x-custom=1",
    );
    expect(draft).toEqual({
      to: ["alice@example.com"],
      cc: [],
      bcc: [],
      subject: "Hi",
      body: "",
    });
  });

  it("decodes UTF-8 percent sequences and keeps the plus sign literal", () => {
    const draft = parseMailtoUrl("mailto:a+tag@example.com?subject=%ED%95%9C%EA%B8%80+1&body=a+b%0D%0Ac");
    expect(draft).toMatchObject({ to: ["a+tag@example.com"], subject: "한글+1", body: "a+b\nc" });
    expect(parseMailtoUrl("mailto:a@example.com?subject=%C3%28")).toBeNull();
  });

  it("keeps CR/LF out of header fields", () => {
    const draft = parseMailtoUrl(
      "mailto:a@example.com?subject=Hi%0D%0ABcc:%20evil@example.com&cc=b@example.com%0ABcc:x@example.com",
    );
    expect(draft).toMatchObject({ subject: "Hi Bcc: evil@example.com", cc: [], bcc: [] });
  });

  it("refuses URLs above 64 KiB", () => {
    const body = "a".repeat(MAILTO_MAX_BYTES);
    expect(parseMailtoUrl(`mailto:alice@example.com?body=${body}`)).toBeNull();
  });

  it("returns null for non-mailto URLs and malformed percent-encoding", () => {
    expect(parseMailtoUrl("https://example.com")).toBeNull();
    expect(parseMailtoUrl("mailto:alice@example.com?subject=%E0%A4%A")).toBeNull();
  });
});
