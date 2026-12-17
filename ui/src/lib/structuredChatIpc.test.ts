import { describe, expect, it, vi } from "vitest";
import {
  PAIRED_STRUCTURED_CHAT_COMMAND,
  STRUCTURED_CHAT_COMMAND,
  desktopStructuredChatTransport,
  openPairedStructuredChat,
  pairedStructuredChatTransport,
} from "./structuredChatIpc";
import { bindStructuredChatRemote, remoteStructuredChatTransport } from "./structuredChatRemote";
import type { StructuredChatOp } from "./structuredChatTransport";

const SIGNAL = new AbortController().signal;

describe("desktop structured chat adapter", () => {
  it("sends the op and body through one Tauri command and decodes its answer", async () => {
    const call = vi.fn(async (request: { op: StructuredChatOp; sessionId?: string; body: unknown }) => {
      expect(request).toEqual({ op: "turn", sessionId: "s1", body: { text: "hi" } });
      return { seq: 4 };
    });
    const transport = desktopStructuredChatTransport(call);
    await expect(transport({ op: "turn", sessionId: "s1", body: { text: "hi" } }, SIGNAL)).resolves.toEqual({
      ok: true,
      data: 4,
    });
    expect(STRUCTURED_CHAT_COMMAND).toBe("cmd_structured_chat");
  });

  it("keeps a provider failure as its own code rather than the IPC code", async () => {
    const transport = desktopStructuredChatTransport(async () => {
      throw { code: "InternalError", message: "PROVIDER_FAILED: child died" };
    });
    await expect(
      transport({ op: "capabilities", sessionId: "s1", body: {} }, SIGNAL),
    ).resolves.toMatchObject({ ok: false, code: "PROVIDER_FAILED" });
  });

  it("maps a missing session to NOT_FOUND so the lane can resync", async () => {
    const transport = desktopStructuredChatTransport(async () => {
      throw { code: "SessionNotFound", message: "no such session" };
    });
    await expect(
      transport({ op: "history", sessionId: "gone", body: { after: 0 } }, SIGNAL),
    ).resolves.toMatchObject({ ok: false, code: "NOT_FOUND" });
  });
});

describe("paired structured chat adapter", () => {
  it("opens through the pane route and answers the owner's host, session and label", async () => {
    const call = vi.fn(async () => ({ hostId: "host-9", hostLabel: "studio", sessionId: "sc-1", cwdLabel: "." }));
    await expect(openPairedStructuredChat("daemon-session:abc", "codex", call)).resolves.toEqual({
      hostId: "host-9",
      hostLabel: "studio",
      sessionId: "sc-1",
      cwdLabel: ".",
    });
    expect(call).toHaveBeenCalledWith(
      { pane: { backendSessionId: "daemon-session:abc" } },
      { op: "openForPane", body: { provider: "codex" } },
    );
    expect(PAIRED_STRUCTURED_CHAT_COMMAND).toBe("cmd_paired_structured_chat");
  });

  it("names an owner that answered no label by its host id", async () => {
    const call = vi.fn(async () => ({ hostId: "host-9", hostLabel: " ", sessionId: "sc-1", cwdLabel: "." }));
    await expect(openPairedStructuredChat("daemon-session:abc", "codex", call)).resolves.toMatchObject({
      hostLabel: "host-9",
    });
  });

  it("never reports an open without a session as opened", async () => {
    await expect(openPairedStructuredChat("daemon-session:abc", "codex", async () => ({ ok: true }))).rejects.toMatchObject({
      code: "OPERATION_OUTCOME_UNKNOWN",
    });
  });

  it("sends every later op to the owning host and keeps the owner's refusal and details", async () => {
    const routes: unknown[] = [];
    const transport = pairedStructuredChatTransport("host-9", async (route, request) => {
      routes.push(route);
      if (request.op === "turn") {
        throw {
          code: "TARGET_EXPIRED",
          message: "the pane names daemon incarnation 3",
          details: { cause: "expired", hostId: "host-9", hostLabel: "studio" },
        };
      }
      return { seq: 2 };
    });
    await expect(transport({ op: "clear", sessionId: "sc-1", body: {} }, SIGNAL)).resolves.toEqual({ ok: true, data: 2 });
    await expect(transport({ op: "turn", sessionId: "sc-1", body: { text: "hi" } }, SIGNAL)).resolves.toEqual({
      ok: false,
      code: "TARGET_EXPIRED",
      message: "the pane names daemon incarnation 3",
      details: { cause: "expired", hostId: "host-9", hostLabel: "studio" },
    });
    expect(routes).toEqual([{ host: { hostId: "host-9" } }, { host: { hostId: "host-9" } }]);
  });

  it("keeps a forwarded mutation whose reply was lost as an unknown outcome", async () => {
    // cmd_paired_structured_chat rejects a lost forward with OPERATION_OUTCOME_UNKNOWN.
    const transport = pairedStructuredChatTransport("host-9", async () => {
      throw {
        code: "OPERATION_OUTCOME_UNKNOWN",
        message: "the owning host may already have applied this request",
        details: { type: "ambiguousDelivery" },
      };
    });
    await expect(transport({ op: "turn", sessionId: "sc-1", body: { text: "hi" } }, SIGNAL)).resolves.toMatchObject({
      ok: false,
      code: "OPERATION_OUTCOME_UNKNOWN",
    });
  });
});

describe("remote structured chat adapter", () => {
  it("refuses every call when the host is not connected", async () => {
    bindStructuredChatRemote(null);
    const transport = remoteStructuredChatTransport();
    await expect(
      transport({ op: "listSessions", body: {} }, SIGNAL),
    ).resolves.toMatchObject({ ok: false, code: "UNAUTHORIZED" });
  });

  it("carries the bearer token and the route the HTTP contract names", async () => {
    const seen: { path: string; auth: string | undefined; body?: unknown }[] = [];
    bindStructuredChatRemote({
      baseUrl: "https://host",
      token: "tok",
      fetchImpl: async (path, init) => {
        seen.push({
          path,
          auth: (init.headers as Record<string, string>).Authorization,
          body: init.body === undefined ? undefined : JSON.parse(String(init.body)),
        });
        return new Response(JSON.stringify({ parts: [] }), { status: 200 });
      },
    });
    const transport = remoteStructuredChatTransport();
    await expect(transport({ op: "events", sessionId: "s1", body: { after: 9 } }, SIGNAL)).resolves.toEqual({
      ok: true,
      data: { parts: [], nextSeq: 9 },
    });
    expect(seen[0]).toEqual({
      path: "/api/v1/structured-chat/sessions/s1/events?after=9",
      auth: "Bearer tok",
      body: undefined,
    });
    bindStructuredChatRemote(null);
  });
});
