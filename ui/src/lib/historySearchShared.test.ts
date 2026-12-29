import { describe, expect, it } from "vitest";
import {
  formatHistoryCoverageSummary,
  isValidHistoryTag,
  normalizeDesktopHistoryHit,
  normalizeHistoryQuery,
  normalizeHistoryTag,
} from "./historySearchShared";

describe("historySearchShared", () => {
  it("normalizes query and tag whitespace", () => {
    expect(normalizeHistoryQuery("  hello world  ")).toBe("hello world");
    expect(normalizeHistoryTag("  bug-1.2_3  ")).toBe("bug-1.2_3");
  });

  it("validates history tags", () => {
    expect(isValidHistoryTag("")).toBe(true);
    expect(isValidHistoryTag("valid_tag-1.0")).toBe(true);
    expect(isValidHistoryTag("../bad")).toBe(false);
  });

  it("formats coverage summary", () => {
    expect(
      formatHistoryCoverageSummary({ indexedSources: 12, excludedRootCount: 2, capReached: true }),
    ).toBe(
      "Searched 12 conversations. The index is full, so the oldest conversations may be missing. 2 history folders were not indexed.",
    );
  });

  it("normalizes desktop history hit rows", () => {
    const row = normalizeDesktopHistoryHit({
      entryKey: "entry-1",
      provider: "claude",
      providerSession: { key: "session_id", id: "sess-1" },
      cwd: "/repo",
      accountId: "acc-1",
      messageId: "msg-1",
      ordinal: 1,
      role: "assistant",
      snippet: { text: "hi", matches: [] },
      score: 1,
      timestampMs: 0,
      rankBucket: 0,
      rowid: 42,
    });
    expect(row.key).toBe("entry-1:msg-1:42");
    expect(row.providerLabel).toBe("Claude");
    expect(row.role).toBe("assistant");
  });
});
