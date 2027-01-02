import { describe, expect, it, vi } from "vitest";

import { browserErrorText, describeBrowserError, isVaultUnavailable, logBrowserError, plainBrowserError, VAULT_UNAVAILABLE_CODE } from "./browserErrorText";

describe("browserErrorText", () => {
  it("never shows a known code verbatim", () => {
    for (const code of [
      "BROWSER_FIND_FAILED",
      "BROWSER_NOT_FOUND",
      "BROWSER_APPROVAL_NOT_FOUND",
      "ERR_NAME_NOT_RESOLVED",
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

  it("never lets unknown, mixed-case, or Net::ERR_* raw codes reach the user", () => {
    for (const raw of ["SOME_NEW_CODE", "BrowserNotFound", "Net::ERR_UNKNOWN_NET_CODE"]) {
      expect(browserErrorText(raw)).toBe("Something went wrong.");
      expect(describeBrowserError({ code: raw, message: "x" })).toBe("Something went wrong.");
    }
    const refused = browserErrorText("Net::ERR_CONNECTION_REFUSED");
    expect(refused).toBe("The site refused the connection.");
    expect(refused).not.toContain("Net::");
    expect(refused).not.toContain("ERR_CONNECTION_REFUSED");
    expect(browserErrorText("That download has already finished.")).toBe("That download has already finished.");
  });

  it("logs converted errors with console.warn and strips private-tab URLs and messages", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      logBrowserError("navigate", { code: "ERR_NAME_NOT_RESOLVED", message: "https://secret.example/token=1" }, { privateTab: true });
      expect(warn).toHaveBeenCalledTimes(1);
      const serialized = warn.mock.calls[0].map((arg) => JSON.stringify(arg)).join(" ");
      expect(serialized).toContain("ERR_NAME_NOT_RESOLVED");
      expect(serialized).not.toContain("secret.example");
      expect(serialized).not.toContain("token=1");
      logBrowserError("navigate", new Error("could not load https://secret.example/token=1"), { privateTab: true });
      expect(JSON.stringify(warn.mock.calls[1])).not.toContain("secret.example");
    } finally {
      warn.mockRestore();
    }
  });

  it("recognizes the vault-unavailable rejection", () => {
    expect(isVaultUnavailable({ code: VAULT_UNAVAILABLE_CODE, message: "no keyring" })).toBe(true);
    expect(isVaultUnavailable({ code: "BROWSER_VAULT_NOT_FOUND", message: "gone" })).toBe(false);
  });

  it("never leaks raw Error messages and keeps original details only in plainBrowserError.detail", () => {
    expect(describeBrowserError(new Error("sqlite busy: /var/db"))).toBe("Something went wrong.");
    const plain = plainBrowserError({ code: "BROWSER_NOT_FOUND", message: "session missing" }, { lead: "Couldn't open tab." });
    expect(plain.text).toBe("Couldn't open tab. This tab is no longer open.");
    expect(plain.detail).toBe("BROWSER_NOT_FOUND: session missing");
  });
});
