import { describe, expect, it } from "vitest";

import { canRetryPane, paneContinuityNotice } from "./paneContinuity";

// Every reason in crates/ferryx-daemon/src/daemon/pane_continuity, and the client's own endedByOwner.
const REASONS = [
  "notSaved", "cwdMissing", "spawnFailed", "conversationMissing", "cwdMismatch", "agentNotInstalled", "accountMissing",
  "workspaceMissing", "worktreeMissing", "processSurvived", "agentNotResumable", "endedAtShutdown",
  "restoreAttemptsExhausted", "noRecord", "olderVersionRan", "endedByOwner",
];

describe("pane continuity reasons", () => {
  const ended = (state: "failed" | "interrupted", reason?: string) =>
    paneContinuityNotice({ lifecycle: "exited", continuity: { state, owned: true, reason } });

  it("gives every daemon reason its own sentence and never shows a code", () => {
    const notices = REASONS.map((reason) => ended("failed", reason));
    expect(new Set([...notices, ended("failed")]).size).toBe(REASONS.length + 1);
    notices.forEach((notice, index) => expect(notice).not.toContain(REASONS[index]));
  });

  it("falls back to the plain outcome for a reason it does not know", () => {
    expect(ended("failed", "somethingNew")).toBe(ended("failed"));
    expect(ended("interrupted", "somethingNew")).toBe(ended("interrupted"));
    expect(ended("interrupted")).not.toBe(ended("failed"));
  });

  it("refuses Retry only for an agent the daemon can never resume and a pane that ended while its owner ran on", () => {
    expect(REASONS.filter((reason) => !canRetryPane({ state: "failed", owned: true, reason }))).toEqual(["agentNotResumable", "endedByOwner"]);
    expect(canRetryPane({ state: "restored", owned: true })).toBe(false);
  });
});
