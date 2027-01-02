import { describe, expect, it } from "vitest";
import { TunnelError } from "../remote/attachTunnel";
import { errorDetail, isHostUnknownError, plainError, userFacingCode, userFacingError } from "./userFacingError";
import { hubOnlyResumeText } from "./rolePanes";

class Coded extends Error {
  constructor(readonly code: string, message: string, readonly status?: number) {
    super(message);
  }
}

describe("userFacingError", () => {
  it("says to open the supervisor when a role conversation was resumed outside its hub", () => {
    const refused = new Coded("LAUNCH_PROFILE_HUB_ONLY", "this conversation belongs to the supervisor's hub; only the hub resumes it");
    expect(userFacingError(refused, { action: "open this session" })).toBe(hubOnlyResumeText("en"));
  });

  it("never leaks the raw provider message, code or id", () => {
    const raw = new Coded(
      "MAIL_FAILED",
      'Resend API error 422 Unprocessable Entity: {"message":"Invalid `to` field","statusCode":422}',
    );
    const text = userFacingError(raw, { action: "send the sign-in link" });
    expect(text).toBe("Couldn't send the sign-in link. We couldn't send the sign-in email. Check the address and try again.");
    expect(text).not.toMatch(/MAIL_FAILED|Resend|422|statusCode/);
  });

  it("maps closed-stream families and session-specific messages to plain copy", () => {
    const err = new Coded("ATTACH_STREAM_CLOSED", "STREAM_CLOSED: session 0c9e1f2a-77 dropped");
    expect(userFacingCode(err)).toBe("STREAM_CLOSED");
    expect(userFacingError(err)).not.toContain("0c9e1f2a");
  });

  it("classifies by HTTP status when there is no code", () => {
    expect(userFacingCode({ status: 401 })).toBe("UNAUTHORIZED");
    expect(userFacingError({ status: 503 })).toBe("Something went wrong on our side. Try again in a moment.");
  });

  it("treats a fetch TypeError as a network failure", () => {
    expect(userFacingCode(new TypeError("Failed to fetch"))).toBe("NETWORK");
    expect(userFacingError(new TypeError("Load failed"))).not.toContain("Load failed");
  });

  it("falls back to generic copy for unknown errors without echoing them", () => {
    const text = userFacingError(new Error("daemon epoch changed for 7f3a"), { action: "open this worktree" });
    expect(text).toBe("Couldn't open this worktree. Something went wrong. Try again.");
  });

  it("maps structured tunnel errors to plain copy", () => {
    expect(userFacingCode(new TunnelError("STREAM_CLOSED", "transport has been closed"))).toBe("STREAM_CLOSED");
    expect(userFacingCode(new TunnelError("PREMATURE_CLOSE", "socket closed before handshake completed"))).toBe("STREAM_CLOSED");
    expect(userFacingCode(new TunnelError("HTTP_TIMEOUT", "no complete response"))).toBe("TIMEOUT");
    expect(userFacingCode(new TunnelError("HANDSHAKE_TIMEOUT", "handshake timed out"))).toBe("TIMEOUT");
    expect(userFacingCode(new TunnelError("WEBSOCKET_UPGRADE_FAILED", "server returned status 401", 401))).toBe("UNAUTHORIZED");
    expect(userFacingError(new TunnelError("STREAM_CLOSED", "transport has been closed"))).toBe(
      "The connection to your computer dropped. Reconnecting usually fixes this.",
    );
  });

  it("blames the relay, not the computer, for allocation failures", () => {
    expect(userFacingCode(new Coded("RELAY_TIMEOUT", "allocation timed out"))).toBe("RELAY_TIMEOUT");
    expect(userFacingCode(new Coded("RELAY_UNREACHABLE", "could not reach the relay"))).toBe("RELAY_UNREACHABLE");
    expect(userFacingCode(new Coded("ACCOUNT_UNAVAILABLE", "no control relay", 503))).toBe("ACCOUNT_UNAVAILABLE");
  });

  it("keeps an occupancy refusal distinguishable from an expired session", () => {
    // The tunnel surfaces the refusal body as the error code; both collapse to 409 on the
    // wire, so only the code tells a user whether to take over or to reopen.
    const conflict = new TunnelError("CONTROL_CONFLICT", "server returned status 409 (CONTROL_CONFLICT)", 409);
    const expired = new TunnelError("SESSION_EXPIRED", "server returned status 409 (SESSION_EXPIRED)", 409);
    expect(userFacingCode(conflict)).toBe("CONTROL_CONFLICT");
    expect(userFacingCode(expired)).toBe("SESSION_EXPIRED");
    expect(userFacingError(conflict)).toBe(
      "This terminal is open on another device. Take it over here, or close it there first.",
    );
    expect(userFacingError(expired)).not.toBe(userFacingError(conflict));
  });

  it("never echoes a raw relay refusal, whatever its code", () => {
    const text = userFacingError({ code: "WEIRD", message: "HTTP 400: unknown host" }, { action: "load the worktrees" });
    expect(text).not.toMatch(/HTTP|unknown host/i);
    expect(userFacingError(new Coded("WEIRD", 'HTTP 502: {"error":"bad gateway"}'))).toBe("Something went wrong. Try again.");
  });

  it("words a computer the relay no longer knows as removed from the account", () => {
    const removed = "This computer is no longer connected to your account.";
    expect(userFacingError({ code: "HOST_UNKNOWN" })).toBe(removed);
    expect(userFacingCode(new Coded("MACHINE_NOT_FOUND", "no such machine on this account", 404))).toBe("HOST_UNKNOWN");
    expect(userFacingCode(new Coded("BAD_REQUEST", "unknown host: Indoui-MacBookPro-3.local", 400))).toBe("HOST_UNKNOWN");
    expect(userFacingCode({ code: "WEIRD", message: "HTTP 400: unknown host" })).toBe("HOST_UNKNOWN");
    expect(isHostUnknownError(new Coded("SERVER", "unknown host", 500))).toBe(false);
    expect(isHostUnknownError(new Coded("NOT_FOUND", "no such worktree", 404))).toBe(false);
  });

  it("keeps the original error out of the sentence and in the detail", () => {
    const shown = plainError({ code: "GIT_ERROR", message: "fatal: bad ref" }, "Couldn't create the worktree.");
    expect(shown.text).toBe("Couldn't create the worktree. Something went wrong. Try again.");
    expect(shown.detail).toBe("GIT_ERROR: fatal: bad ref");
    expect(errorDetail({ code: "GIT_ERROR", message: "GIT_ERROR: fatal" })).toBe("GIT_ERROR: fatal");
  });

  it("says Ferryx is reconnecting when an action met a lost connection", () => {
    expect(userFacingError({ code: "HOST_UNAVAILABLE", message: "x" }, { lead: "Couldn't save the file." }))
      .toBe("Couldn't save the file. Ferryx is reconnecting. Try again in a moment.");
  });
});
