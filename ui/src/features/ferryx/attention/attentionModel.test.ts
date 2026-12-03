import { describe, expect, it } from "vitest";

import { formatAttentionTime } from "./attentionModel";
import { groupOf, withAttention } from "../../../lib/attentionGroup";
import { summarizeActivities, resolveActivityIndicator, type TerminalActivity } from "../../../lib/activity";

describe("completion attention episodes", () => {
  it.each([null, 10, 20, 30])("compares completion and seen timestamps on the same host (seen=%s)", (lastSeenAtMs) => {
    const local: TerminalActivity = { state: "done", title: "", isAgent: true, seen: true, completedAtMs: 20, lastSeenAtMs };
    const expected = lastSeenAtMs == null || lastSeenAtMs < 20 ? "unread" : "seen";
    expect(groupOf(local)).toBe(expected);
    const fused = withAttention(local, { group: "seen", completedAtMs: 20, lastSeenAtMs })!;
    expect(groupOf(fused)).toBe(expected);
    expect(resolveActivityIndicator(summarizeActivities([fused]))).toBe(expected === "unread" ? "done" : null);
  });

  it("does not use an old completion timestamp to erase a live local episode", () => {
    const local: TerminalActivity = { state: "working", source: "screen", title: "", isAgent: true, episodeId: "new", episodeAtMs: 30 };
    const fused = withAttention(local, { group: "seen", episodeId: "old", completedAtMs: 20, lastSeenAtMs: 20 })!;
    expect(fused).toMatchObject({ episodeId: "new", episodeAtMs: 30 });
    expect(resolveActivityIndicator(summarizeActivities([fused]))).toBe("working");
  });

  it("falls back to legacy boolean seen and identity when the peer sends no attention", () => {
    const local: TerminalActivity = { state: "done", title: "", isAgent: true };
    expect(withAttention(local, undefined)).toBe(local);
    expect(groupOf(local)).toBe("unread");
    expect(groupOf({ ...local, seen: true })).toBe("seen");
    expect(withAttention(undefined, undefined)).toBeUndefined();
  });
});

describe("formatting", () => {
  it("describes elapsed time", () => {
    const now = 10 * 24 * 60 * 60 * 1000;
    expect(formatAttentionTime(now - 30_000, now)).toBe("just now");
    expect(formatAttentionTime(now - 2 * 60_000, now)).toBe("2m ago");
    expect(formatAttentionTime(now - 3 * 60 * 60_000, now)).toBe("3h ago");
    expect(formatAttentionTime(now - 2 * 24 * 60 * 60_000, now)).toBe("2d ago");
    expect(formatAttentionTime(now + 5_000, now)).toBe("just now");
  });
});
