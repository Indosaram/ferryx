import { describe, expect, it } from "vitest";

import { isRetryableProjectsRefusal, projectsRefusal } from "./useAccountWorktrees";

const refusal = (status: number, body: unknown) => ({ status, body: new TextEncoder().encode(JSON.stringify(body)) });

describe("projects read refusals", () => {
  it("retries only a refusal the computer marks as transient", () => {
    expect(isRetryableProjectsRefusal(refusal(503, { code: "CAPACITY_EXCEEDED", message: "busy" }))).toBe(true);
    expect(isRetryableProjectsRefusal(refusal(504, { error: { code: "TIMEOUT", message: "slow" } }))).toBe(true);
    expect(isRetryableProjectsRefusal(refusal(409, { error: { code: "STALE_REVISION", message: "STALE_REVISION", retryable: false } }))).toBe(true);
    expect(isRetryableProjectsRefusal(refusal(503, { code: "OTHER", retryable: true }))).toBe(true);
    expect(isRetryableProjectsRefusal(refusal(503, { code: "OTHER", retryable: false }))).toBe(false);
    expect(isRetryableProjectsRefusal(refusal(401, { code: "UNAUTHORIZED" }))).toBe(false);
    expect(isRetryableProjectsRefusal({ status: 500, body: new TextEncoder().encode("not json") })).toBe(false);
  });

  it("keeps the computer's own code on the error the picker reads", () => {
    expect(projectsRefusal(refusal(403, { error: { code: "FORBIDDEN", message: "no" } })).code).toBe("FORBIDDEN");
    expect(projectsRefusal({ status: 500, body: new Uint8Array() }).code).toBeUndefined();
  });
});
