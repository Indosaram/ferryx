import { describe, expect, it } from "vitest";

import { redactError, redactErrorText, redactUrl } from "./redactUrl";
import { redactUrl as reexportedRedactUrl } from "./browserClient";

describe("redactUrl", () => {
  it("drops userinfo, the fragment and credential parameters but keeps the rest", () => {
    expect(redactUrl("wss://user:pass@relay.example.com/api/v1/terminal/a?render=grid&token=abc123&Ticket=t-9&PIN=482913&code=c&key=k#frag"))
      .toBe("wss://relay.example.com/api/v1/terminal/a?render=grid");
  });

  it("removes the query marker when every parameter was a credential", () => {
    expect(redactUrl("ws://localhost:8080/api/v1/browser?ticket=one-shot")).toBe("ws://localhost:8080/api/v1/browser");
  });

  it("redacts a relative path it cannot parse as a URL", () => {
    expect(redactUrl("/api/v1/terminal/a?ticket=xyz&cols=80#pin=123456")).toBe("/api/v1/terminal/a?ticket=[redacted]&cols=80");
  });

  it("is the same function browserClient exports", () => {
    expect(reexportedRedactUrl).toBe(redactUrl);
  });
});

describe("redactErrorText", () => {
  it("redacts URLs inside a sentence and keeps the trailing punctuation", () => {
    expect(redactErrorText("WebSocket error on wss://relay.example.com/t?token=secret-1&render=grid."))
      .toBe("WebSocket error on wss://relay.example.com/t?render=grid.");
  });

  it("replaces Authorization headers and bearer tokens", () => {
    expect(redactErrorText("request failed: Authorization: Bearer abc.def")).toBe("request failed: Authorization: [redacted]");
    expect(redactErrorText("sent bearer eyJhbGciOi.x-y to the relay")).toBe("sent Bearer [redacted] to the relay");
  });

  it("masks a standalone six-digit PIN without touching ports, status codes or dates", () => {
    expect(redactErrorText("pair with PIN 482913 now")).toBe("pair with PIN [redacted] now");
    expect(redactErrorText("HTTP 404 from http://localhost:8080/x at 20261210T101500Z"))
      .toBe("HTTP 404 from http://localhost:8080/x at 20261210T101500Z");
    expect(redactErrorText("closed 2026-12-10T10:15:00Z code 1006")).toBe("closed 2026-12-10T10:15:00Z code 1006");
  });

  it("redacts credential parameters in a bare path and drops its fragment", () => {
    expect(redactErrorText("GET /api/v1/terminal/a?render=grid&token=t1#k")).toBe("GET /api/v1/terminal/a?render=grid&token=[redacted]");
  });

  it("flattens control and bidi characters", () => {
    expect(redactErrorText("a\u202eb\nc\u0007d\u2028e")).toBe("a b c d e");
  });
});

describe("redactError", () => {
  it("redacts the message of any thrown value", () => {
    expect(redactError(new Error("dial ws://h/x?pin=123456 failed"))).toBe("dial ws://h/x failed");
    expect(redactError("ticket=abc")).toBe("ticket=[redacted]");
    expect(redactError({ message: "token=zzz" })).toBe("token=[redacted]");
    expect(redactError(482913)).toBe("[redacted]");
  });
});
