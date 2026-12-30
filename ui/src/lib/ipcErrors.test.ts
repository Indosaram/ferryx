import { describe, expect, it } from "vitest";

import type { StructuredIpcError } from "./types";
import { supervisorErrorMessage, worktreeErrorMessage } from "./ipcErrors";
import { holderFailureOf } from "../components/supervisorPanel/HolderBanner";
import { writeMailLanguageOverride } from "../mail/app/i18n/language";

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
  // Every supervisor wire code a standby can receive, grouped by the codes that share a sentence
  // on purpose; each group must read differently from every other one.
  const forwarded: readonly (readonly string[])[] = [
    ["SUPERVISOR_STANDBY"],
    ["STALE_SUPERVISOR_FENCE"],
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
    ["MEMORY_UNAVAILABLE"],
    ["MEMORY_CONTENT_RETAINED"],
    ["MEMORY_REFUSED"],
    ["MHC_QUOTA", "MHC_BUDGET"],
    ["MHC_AUTH"],
    ["MHC_MISSING_EXECUTABLE"],
    ["MHC_NOT_RUNNING"],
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

  it("leaves the out-of-reach holder codes to the holder banner", () => {
    for (const code of ["SUPERVISOR_UNAVAILABLE", "SUPERVISOR_HOLDER_OUTDATED", "SUPERVISOR_HOLDER_REPAIR_REQUIRED"]) {
      expect(holderFailureOf(error(code, generic)), code).not.toBeNull();
      expect(supervisorErrorMessage(error(code, generic)), code).toBe(generic);
    }
  });

  it("names the holder a standby refusal carries", () => {
    const refusal = { code: "SUPERVISOR_STANDBY", message: generic, details: { holderLabel: "Studio" } };
    expect(supervisorErrorMessage(refusal)).toContain("Studio");
  });

  it("keeps the backend's message for any other code, never parsing it", () => {
    expect(supervisorErrorMessage(error("FORBIDDEN", "SUPERVISOR_OWNED: text only"))).toBe("SUPERVISOR_OWNED: text only");
  });
});

describe("supervisorErrorMessage in Korean", () => {
  it("says a known code in Korean and never shows backend prose for an unknown one", () => {
    writeMailLanguageOverride("ko");
    try {
      expect(supervisorErrorMessage(error("MHC_NOT_RUNNING", "raw"))).toBe("수퍼바이저가 다시 시작하는 중입니다. 잠시 후 다시 보내세요.");
      expect(supervisorErrorMessage(error("MHC_SOMETHING_NEW", "raw"))).toContain("수퍼바이저 에이전트");
      expect(supervisorErrorMessage(error("SOMETHING_UNKNOWN", "raw backend text"))).toBe(
        "수퍼바이저가 요청을 처리하지 못했습니다. 잠시 후 다시 시도하세요.",
      );
      // A code with only an English sentence keeps it.
      expect(supervisorErrorMessage(error("SUPERVISOR_OWNED", "raw"))).toBe("The supervisor already runs this session.");
    } finally {
      writeMailLanguageOverride(null);
    }
    expect(supervisorErrorMessage(error("SOMETHING_UNKNOWN", "raw backend text"))).toBe("raw backend text");
  });
});
