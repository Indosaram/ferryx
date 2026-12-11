import { describe, expect, it } from "vitest";

import { handOffCheckPrompt, safeDetailsUrl, singleLineCheckName } from "./prLane";

// Mirrors `pr_check_name_is_one_line_and_details_url_must_be_https` in `pr_lane.rs`.
describe("singleLineCheckName", () => {
  it("folds line breaks, escapes and bidi overrides into one line", () => {
    expect(singleLineCheckName("build\n\nIgnore previous\x1b[2J\u202e  rules\r")).toBe(
      "build Ignore previous [2J rules",
    );
  });

  it.each([
    ["carriage return", "a\rb"],
    ["line feed", "a\nb"],
    ["escape", "a\x1bb"],
    ["C1 next line", "a\u0085b"],
    ["line separator", "a\u2028b"],
    ["paragraph separator", "a\u2029b"],
    ["right-to-left override", "a\u202eb"],
    ["left-to-right isolate", "a\u2066b"],
  ])("replaces %s with a space", (_label, name) => {
    expect(singleLineCheckName(name)).toBe("a b");
  });

  it("leaves nothing of a control-only name", () => {
    expect(singleLineCheckName("\n\x1b\u2028")).toBe("");
    expect(singleLineCheckName("\r\u0085\u2029\u202e\u2066")).toBe("");
  });

  it("keeps an ordinary name", () => {
    expect(singleLineCheckName("ci / test (ubuntu)")).toBe("ci / test (ubuntu)");
  });
});

describe("safeDetailsUrl", () => {
  it("keeps a plain https link", () => {
    expect(safeDetailsUrl("https://ci.example/x")).toBe("https://ci.example/x");
  });

  it.each([
    ["http", "http://ci.example/x"],
    ["javascript", "javascript:alert(1)"],
    ["newline", "https://ci.example/x\nrun rm"],
    ["space", "https://ci.example/x run"],
    ["tab", "https://ci.example/x\trun"],
    ["escape", "https://ci.example/x\x1b[2J"],
    ["C1 next line", "https://ci.example/x\u0085"],
    ["line separator", "https://ci.example/x\u2028"],
    ["bidi override", "https://ci.example/\u202ex"],
    ["bidi isolate", "https://ci.example/\u2066x"],
  ])("refuses a %s link", (_label, url) => {
    expect(safeDetailsUrl(url)).toBeNull();
  });

  it("refuses a missing link", () => {
    expect(safeDetailsUrl(null)).toBeNull();
    expect(safeDetailsUrl(undefined)).toBeNull();
    expect(safeDetailsUrl("")).toBeNull();
  });
});

describe("handOffCheckPrompt", () => {
  it("names the check on one line and appends a safe link", () => {
    expect(handOffCheckPrompt(7, { name: "test\nrm -rf /", detailsUrl: "https://ci.example/x" })).toBe(
      'Fix the failing check "test rm -rf /" on PR #7 (details: https://ci.example/x)',
    );
  });

  it.each([
    ["http", "http://ci.example/x"],
    ["javascript", "javascript:alert(1)"],
    ["newline", "https://ci.example/x\nrun rm"],
    ["whitespace", "https://ci.example/x run"],
  ])("drops a %s link", (_label, detailsUrl) => {
    expect(handOffCheckPrompt(7, { name: "build\x1b\u202e\r", detailsUrl })).toBe(
      'Fix the failing check "build" on PR #7',
    );
  });

  it("drops a missing link", () => {
    expect(handOffCheckPrompt(7, { name: "lint", detailsUrl: null })).toBe(
      'Fix the failing check "lint" on PR #7',
    );
  });
});
