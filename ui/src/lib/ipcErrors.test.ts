import { describe, expect, it } from "vitest";

import type { StructuredIpcError } from "./types";
import { supervisorErrorMessage, worktreeErrorMessage } from "./ipcErrors";
import { reconnectingText } from "./supervisorConnection";

function error(code: string, message: string): StructuredIpcError {
  return { code, message, details: {} };
}

describe("worktreeErrorMessage", () => {
  it("branches on the structured error code", () => {
    expect(worktreeErrorMessage(error("DIRTY_WORKTREE", "backend wording may change"))).toContain("uncommitted changes");
    expect(worktreeErrorMessage(error("WRITER_ALREADY_ACTIVE", "irrelevant"))).toContain("another writer session");
    expect(worktreeErrorMessage(error("GIT_ERROR", "irrelevant"))).toContain("base ref");
  });

  it("never infers an error code by parsing the message or leaks raw text", () => {
    const text = worktreeErrorMessage(error("UNKNOWN", "DIRTY_WORKTREE: text only"));
    expect(text).not.toContain("DIRTY_WORKTREE");
    expect(text).not.toContain("text only");
    expect(text.trim()).not.toBe("");
  });
});

describe("supervisorErrorMessage", () => {
  const generic = "The paired host could not complete the request.";
  // Every supervisor wire code a standby can receive, grouped by the codes that share a sentence
  // on purpose; each group must read differently from every other one.
  const forwarded: readonly (readonly string[])[] = [
    ["SUPERVISOR_OWNED"],
    ["SUPERVISOR_INSTRUCTION_REQUIRED"],
    ["SUPERVISOR_CHECK_INVALID"],
    ["SUPERVISOR_SESSION_UNKNOWN"],
    ["SUPERVISOR_SESSION_NOT_OWNED"],
    ["SUPERVISOR_PROJECT_UNKNOWN"],
    ["SUPERVISOR_IDENTITY_MISSING"],
    ["SUPERVISOR_GOAL_LIVE"],
    ["SUPERVISOR_FLEET_UNAVAILABLE", "SUPERVISOR_SESSIONS_UNAVAILABLE"],
    ["REMOTE_HOST_UNMAPPED"],
    ["INVALID_STATE"],
    ["WAIT_CYCLE"],
    ["CROSS_OWNER"],
    ["LEGACY_DONE_CHECK_INVALID"],
    ["HOLD_UNCONFIRMED"],
    ["REVISION_CONFLICT"],
    ["NO_LIVE_RUN"],
    ["DISPATCH_IN_FLIGHT"],
    ["SUPERSEDED"],
    ["REQUEST_CONFLICT"],
    ["ILLEGAL_TRANSITION"],
    ["GOAL_CLOSED"],
    ["STALE_GENERATION"],
    ["DISPATCH_PENDING"],
    ["NOT_CLAIMABLE"],
    ["RECEIPT_OUT_OF_ORDER"],
    ["RUN_MISMATCH"],
    ["SESSION_MISMATCH"],
    ["TURN_IN_FLIGHT"],
    ["NOTHING_TO_RELEASE"],
    ["SETUP_CONFLICT"],
    ["SCOPE_NEEDS_OWNER"],
    ["LEGACY_LANE_LIVE"],
    ["LEGACY_TERMS_CHANGED"],
    ["LEGACY_GOAL_OFF"],
    ["TURN_LIMIT"],
    ["JUDGE_UNAVAILABLE"],
    ["INVENTORY_INCOMPLETE"],
    ["MEMORY_CONTENT_RETAINED"],
    ["MEMORY_REFUSED"],
    ["MHC_QUOTA", "MHC_BUDGET"],
    ["MHC_AUTH"],
    ["MHC_MISSING_EXECUTABLE"],
    // The rest of each family shares one sentence.
    ["MHC_TIMEOUT", "MHC_PROVIDER", "MHC_TRANSPORT_LOST", "MHC_CAPABILITY_MISSING"],
    ["MEMORY_SOMETHING_NEW"],
  ];

  it("gives every refusal a standby receives its own text instead of the generic phrase", () => {
    const groupTexts = forwarded.map((group) => {
      const texts = group.map((code) => supervisorErrorMessage(error(code, generic)));
      texts.forEach((text, i) => {
        expect(text, group[i]).not.toBe(generic);
        expect(text.trim(), group[i]).not.toBe("");
      });
      expect(new Set(texts).size, group.join(",")).toBe(1);
      return texts[0];
    });
    expect(new Set(groupTexts).size).toBe(forwarded.length);
  });

  it("says only that it is reconnecting for a supervisor out of touch or moving", () => {
    for (const code of ["SUPERVISOR_STANDBY", "STALE_SUPERVISOR_FENCE", "SUPERVISOR_UNAVAILABLE", "SUPERVISOR_HOLDER_OUTDATED", "SUPERVISOR_HOLDER_REPAIR_REQUIRED", "MEMORY_UNAVAILABLE", "MHC_NOT_RUNNING"]) {
      const refusal = { code, message: generic, details: { holderLabel: "Studio" } };
      expect(supervisorErrorMessage(refusal), code).toBe(reconnectingText());
    }
  });

  it("never returns the raw backend message for an unknown or generic code", () => {
    const forbidden = supervisorErrorMessage(error("FORBIDDEN", "SUPERVISOR_OWNED: text only"));
    expect(forbidden).not.toContain("SUPERVISOR_OWNED");
    expect(forbidden).not.toContain("text only");
    const unknown = supervisorErrorMessage(error("SOME_FUTURE_CODE", "raw backend prose"));
    expect(unknown).not.toContain("raw backend prose");
    expect(unknown).not.toContain("SOME_FUTURE_CODE");
    expect(unknown.trim()).not.toBe("");
  });
});

