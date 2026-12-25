import { describe, expect, it } from "vitest";

import { withSessionPreview, type AttentionRow } from "../components/sidebar/sidebarSessionSignals";
import {
  SESSION_PREVIEW_MAX_LENGTH,
  sessionPreview,
  sessionPreviewCompareKey,
  sessionPreviewText,
} from "./sessionPreview";

describe("sessionPreview", () => {
  it("previews the daemon lastAction with no hub summary at all", () => {
    expect(sessionPreview({ title: "fix-build", activity: { lastAction: "Edited 3 files" } })).toEqual({
      text: "Edited 3 files",
      source: "lastAction",
    });
  });

  it("returns null when the preview only repeats the title, ignoring case and whitespace", () => {
    expect(sessionPreview({ title: "Fix the build", activity: { lastAction: "  fix   THE build " } })).toBeNull();
    expect(sessionPreview({ title: "\u001b[1mFix the build\u0007", activity: { lastAction: "fix the build" } })).toBeNull();
    expect(sessionPreviewCompareKey(" A\u0000  b ")).toBe("a b");
  });

  it("falls back to the summary only when summaries are opted in", () => {
    const activity = { summaryText: "Release build fixed; tests green", summaryUpdatedAtMs: 30 };
    expect(sessionPreview({ title: "fix-build", activity })).toBeNull();
    expect(sessionPreview({ title: "fix-build", activity, summariesEnabled: true })).toEqual({
      text: "Release build fixed; tests green",
      source: "summary",
      summaryUpdatedAtMs: 30,
    });
    expect(
      sessionPreview({ title: "fix-build", activity: { ...activity, summaryStale: true }, summariesEnabled: true }),
    ).toMatchObject({ source: "summary", summaryStale: true });
  });

  it("prefers lastAction, and uses the summary when lastAction repeats the title", () => {
    const activity = { lastAction: "answered", summaryText: "Waiting on review" };
    expect(sessionPreview({ title: "t", activity, summariesEnabled: true })?.source).toBe("lastAction");
    expect(sessionPreview({ title: "Answered", activity, summariesEnabled: true })).toMatchObject({
      text: "Waiting on review",
      source: "summary",
    });
    expect(sessionPreview({ title: "Answered", activity })).toBeNull();
  });

  it("produces one safe line: no escapes, no control characters, no local paths", () => {
    expect(sessionPreviewText("\u001b[31mran\u001b[0m\n\ttests\u0000 \u202eok")).toBe("ran tests ok");
    expect(sessionPreviewText("/Users/me/secret/file.ts")).toBeNull();
    expect(sessionPreviewText("edited /home/me/app.ts")).toBeNull();
    expect(sessionPreviewText("C:\\Users\\me\\a.txt")).toBeNull();
    expect(sessionPreviewText("   ")).toBeNull();
    expect(sessionPreviewText(42)).toBeNull();
    const long = sessionPreviewText("x".repeat(500));
    expect(long).toHaveLength(SESSION_PREVIEW_MAX_LENGTH);
    expect(long?.endsWith("\u2026")).toBe(true);
    expect(sessionPreview({ title: "t", activity: { lastAction: "/tmp/x" } })).toBeNull();
  });

  it("rewrites an attention row's text into the deduplicated preview", () => {
    const row: AttentionRow = {
      id: "r1",
      revision: 1,
      workspaceId: "w",
      sessionId: "s",
      state: "needs-you",
      who: "Fix build",
      text: "fix BUILD",
    };
    expect(withSessionPreview(row)).not.toHaveProperty("text");
    expect(withSessionPreview(row, { lastAction: "Asked to run tests" }).text).toBe("Asked to run tests");
    expect(withSessionPreview({ ...row, text: "line one\nline two" }).text).toBe("line one line two");
    expect(withSessionPreview(row, { summaryText: "Summary text" }, true).text).toBe("Summary text");
  });
});
