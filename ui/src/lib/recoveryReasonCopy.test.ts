import { describe, expect, it } from "vitest";
import { formatOutageDuration, recoveryReasonCode, recoveryReasonCopy } from "./recoveryReasonCopy";

describe("recoveryReasonCopy", () => {
  it("maps known wire codes to readable sentences and exposes code only via recoveryReasonCode", () => {
    expect(recoveryReasonCopy("identity_conflict")).not.toContain("identity_conflict");
    expect(recoveryReasonCopy("PAIRED_HOST_UNAUTHORIZED")).not.toContain("PAIRED_HOST_UNAUTHORIZED");
    expect(recoveryReasonCode("PAIRED_HOST_UNAUTHORIZED")).toBe("PAIRED_HOST_UNAUTHORIZED");
  });

  it("hides unknown code-like tokens behind a generic sentence and preserves plain sentences", () => {
    expect(recoveryReasonCopy("SOME_FUTURE_ERROR_CODE")).toBe("Recovery stopped for an unexpected reason.");
    expect(recoveryReasonCode("SOME_FUTURE_ERROR_CODE")).toBe("SOME_FUTURE_ERROR_CODE");
    expect(recoveryReasonCopy("Owner daemon unavailable")).toBe("Owner daemon unavailable");
    expect(recoveryReasonCode("Owner daemon unavailable")).toBeNull();
  });

  it("formats outage durations compactly", () => {
    expect(formatOutageDuration(900)).toBe("0s");
    expect(formatOutageDuration(12_000)).toBe("12s");
    expect(formatOutageDuration(125_000)).toBe("2m");
    expect(formatOutageDuration(3_900_000)).toBe("1h 5m");
  });
});
