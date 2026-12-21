import { describe, expect, it } from "vitest";

import { browserErrorText, describeBrowserError, isVaultUnavailable, VAULT_UNAVAILABLE_CODE } from "./browserErrorText";

describe("browserErrorText", () => {
  it("never shows a known code verbatim", () => {
    for (const code of [
      "BROWSER_FIND_FAILED",
      "BROWSER_NOT_FOUND",
      "IO_ERROR",
      "INTERNAL_ERROR",
      "INVALID_ARGUMENT",
      VAULT_UNAVAILABLE_CODE,
      "UNKNOWN_ERROR",
    ]) {
      expect(browserErrorText(code)).not.toContain(code);
    }
  });

  it("names a refused presence check as a retryable save", () => {
    const text = describeBrowserError({ code: "BROWSER_VAULT_PRESENCE_REFUSED", message: "denied" });
    expect(text).not.toBe("BROWSER_VAULT_PRESENCE_REFUSED");
    expect(text).not.toBe(browserErrorText("BROWSER_VAULT_PROMPT_EXPIRED"));
  });

  it("never lets an unknown raw code reach the user and keeps translated prose intact", () => {
    expect(browserErrorText("SOME_NEW_CODE")).toBe("Something went wrong.");
    expect(describeBrowserError({ code: "SOME_NEW_CODE", message: "x" })).toBe("Something went wrong.");
    expect(browserErrorText("That download has already finished.")).toBe("That download has already finished.");
  });

  it("recognizes the vault-unavailable rejection", () => {
    expect(isVaultUnavailable({ code: VAULT_UNAVAILABLE_CODE, message: "no keyring" })).toBe(true);
    expect(isVaultUnavailable({ code: "BROWSER_VAULT_NOT_FOUND", message: "gone" })).toBe(false);
  });
});
