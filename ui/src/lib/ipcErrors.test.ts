import { describe, expect, it } from "vitest";

import type { StructuredIpcError } from "./types";
import { supervisorErrorMessage, worktreeErrorMessage } from "./ipcErrors";

function error(code: string, message: string): StructuredIpcError {
  return { code, message, details: {} };
}

describe("worktreeErrorMessage", () => {
  it("branches on the structured error code", () => {
    expect(worktreeErrorMessage(error("DIRTY_WORKTREE", "backend wording may change"))).toContain("uncommitted changes");
    expect(worktreeErrorMessage(error("WRITER_ALREADY_ACTIVE", "irrelevant"))).toContain("another writer session");
    expect(worktreeErrorMessage(error("GIT_ERROR", "irrelevant"))).toContain("base ref");
  });

  it("never infers an error code by parsing the message", () => {
    expect(worktreeErrorMessage(error("UNKNOWN", "DIRTY_WORKTREE: text only"))).toBe("DIRTY_WORKTREE: text only");
  });
});

describe("supervisorErrorMessage", () => {
  const generic = "The paired host could not complete the request.";
  const forwarded = [
    "SUPERVISOR_STANDBY",
    "STALE_SUPERVISOR_FENCE",
    "SUPERVISOR_OWNED",
    "SUPERVISOR_INSTRUCTION_REQUIRED",
    "SUPERVISOR_CHECK_INVALID",
    "SUPERVISOR_SESSION_UNKNOWN",
    "SUPERVISOR_SESSION_NOT_OWNED",
    "SUPERVISOR_PROJECT_UNKNOWN",
    "SUPERVISOR_IDENTITY_MISSING",
    "SUPERVISOR_GOAL_LIVE",
    "SUPERVISOR_FLEET_UNAVAILABLE",
    "SUPERVISOR_SESSIONS_UNAVAILABLE",
    "REMOTE_HOST_UNMAPPED",
    "INVALID_STATE",
  ];

  it("gives every refusal a standby receives its own text instead of the generic phrase", () => {
    const texts = forwarded.map((code) => supervisorErrorMessage(error(code, generic)));
    texts.forEach((text, i) => {
      expect(text, forwarded[i]).not.toBe(generic);
      expect(text.trim(), forwarded[i]).not.toBe("");
    });
    expect(new Set(texts.filter((_, i) => forwarded[i] !== "SUPERVISOR_SESSIONS_UNAVAILABLE")).size).toBe(forwarded.length - 1);
  });

  it("names the holder a standby refusal carries", () => {
    const refusal = { code: "SUPERVISOR_STANDBY", message: generic, details: { holderLabel: "Studio" } };
    expect(supervisorErrorMessage(refusal)).toContain("Studio");
  });

  it("keeps the backend's message for any other code, never parsing it", () => {
    expect(supervisorErrorMessage(error("FORBIDDEN", "SUPERVISOR_OWNED: text only"))).toBe("SUPERVISOR_OWNED: text only");
  });
});
