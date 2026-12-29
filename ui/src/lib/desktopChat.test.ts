import { describe, expect, it, vi } from "vitest";
import {
  desktopChatMessagesFromTurns,
  desktopChatMutate,
  desktopChatRestoreDraft,
  desktopChatStopCapability,
  desktopChatTargetFor,
  desktopChatTransportFrom,
  desktopChatUserTextCount,
  type DesktopChatHandlers,
} from "./desktopChat";
import type { TerminalSession } from "./types";

function session(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "pane-1",
    cwd: "/repo",
    workspaceId: "ws",
    worktree: null,
    backendSessionId: "be-1",
    lifecycle: "running",
    ownerId: "owner-1",
    daemonEpoch: "7",
    ...overrides,
  };
}

const target = { target: { hostId: "local", ownerId: "o", epoch: "1", backendSessionId: "b" } };

describe("desktopChat", () => {
  it("dispatches each request kind to its own handler", async () => {
    const page = { source: "scrollback" as const, availability: "scrollback" as const, turns: [], hasMore: false, generation: "g" };
    const handlers: DesktopChatHandlers = {
      history: vi.fn(async () => ({ ok: true as const, data: page })),
      prompt: vi.fn(async () => ({ ok: true as const, data: { prompt: null, screenRevision: null } })),
      submit: vi.fn(async () => ({ ok: true as const, data: null })),
      stop: vi.fn(async () => ({ ok: true as const, data: null })),
      answer: vi.fn(async () => ({ ok: true as const, data: null })),
      resolvePrompt: vi.fn(async () => ({ ok: true as const, data: null })),
    };
    const transport = desktopChatTransportFrom(handlers);
    const signal = new AbortController().signal;
    const history = await transport({ kind: "history", requestId: "r1", target, registryId: null, params: { cursor: null } }, signal);
    await transport({ kind: "resolvePrompt", requestId: "r2", target, registryId: null,
      params: { promptId: "p1", screenRevision: "rev-1" } }, signal);
    expect(handlers.resolvePrompt).toHaveBeenCalledTimes(1);
    expect(history).toEqual({ ok: true, data: page });
    await transport(
      { kind: "stop", requestId: "r2", target, registryId: "claude", params: { capability: "providerInterrupt" } },
      signal,
    );
    expect(handlers.history).toHaveBeenCalledTimes(1);
    expect(handlers.stop).toHaveBeenCalledWith(expect.objectContaining({ kind: "stop", requestId: "r2" }), signal);
    expect(handlers.submit).not.toHaveBeenCalled();
  });

  it("addresses a pane by host, owner, epoch and backend session, and only when all are known", () => {
    expect(desktopChatTargetFor(session(), { hostId: "local" })).toEqual({
      target: { hostId: "local", ownerId: "owner-1", epoch: "7", backendSessionId: "be-1" },
      providerSessionId: null,
    });
    expect(desktopChatTargetFor(session({ daemonEpoch: null }), { hostId: "local" })).toBeNull();
    expect(desktopChatTargetFor(session({ backendSessionId: null }), { hostId: "local" })).toBeNull();
    expect(desktopChatTargetFor(session(), { hostId: "local", ownerId: "new-owner", epoch: "8" })?.target)
      .toEqual({ hostId: "local", ownerId: "owner-1", epoch: "7", backendSessionId: "be-1" });
    const exited = session({ backendSessionId: null, lastBackendSessionId: "be-old", lifecycle: "exited" });
    expect(desktopChatTargetFor(exited, { hostId: "local" })?.target.backendSessionId).toBe("be-old");
  });

  it("treats a thrown mutation as an unknown outcome", async () => {
    const outcome = await desktopChatMutate(async () => {
      throw new Error("socket closed");
    });
    expect(outcome).toEqual({ ok: false, code: "OPERATION_OUTCOME_UNKNOWN", message: "socket closed" });
  });

  it("refuses stop for an unknown agent and restores unsent text ahead of new typing", () => {
    expect(desktopChatStopCapability(null)).toBe("refused");
    expect(desktopChatStopCapability("claude")).toBe("providerInterrupt");
    expect(desktopChatRestoreDraft("", "hi")).toBe("hi");
    expect(desktopChatRestoreDraft("hi there", "hi")).toBe("hi there");
    expect(desktopChatRestoreDraft("later", "hi")).toBe("hi\nlater");
  });

  it("maps turns to messages without inventing ids or assistant text", () => {
    const messages = desktopChatMessagesFromTurns([
      { role: "user", id: "t1", parts: [{ kind: "text", text: "hello" }] },
      { role: "assistant", parts: [{ kind: "tool", name: "Read", summary: "", input: "", output: "" }] },
    ]);
    expect(messages[0]).toMatchObject({ id: "t1", role: "user", content: "hello" });
    expect(messages[1].id).toMatch(/^turn-/);
    expect(messages[1].content).toBe("");
  });

  it("dispatches extended control/payload/image/workspaceFiles handlers and falls back to UNSUPPORTED when omitted", async () => {
    const page = { source: "scrollback" as const, availability: "scrollback" as const, turns: [], hasMore: false, generation: "g" };
    const minimal = desktopChatTransportFrom({
      history: async () => ({ ok: true, data: page }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: async () => ({ ok: true, data: null }),
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });
    const signal = new AbortController().signal;
    expect(
      await minimal(
        { kind: "control", requestId: "c1", target, registryId: "claude", params: { controlId: "model", valueId: "opus", apply: "command" } },
        signal,
      ),
    ).toMatchObject({ ok: false, code: "UNSUPPORTED" });
    expect(
      await minimal({ kind: "workspaceFiles", requestId: "f1", target, registryId: "claude", params: { q: "App", limit: 20 } }, signal),
    ).toMatchObject({ ok: false, code: "UNSUPPORTED" });

    const control = vi.fn(async () => ({ ok: true as const, data: { status: "applied" } }));
    const payload = vi.fn(async () => ({
      ok: true as const,
      data: {
        status: "loaded" as const,
        kind: "output" as const,
        body: "full",
        byteLength: 4,
        digest: "0".repeat(64),
        cap: 1024,
        truncated: false as const,
      },
    }));
    const image = vi.fn(async () => ({
      ok: true as const,
      data: { mediaType: "image/png", contentBase64: "AAAA", byteLength: 3 },
    }));
    const workspaceFiles = vi.fn(async () => ({ ok: true as const, data: { files: ["src/App.tsx"] } }));
    const extended = desktopChatTransportFrom({
      history: async () => ({ ok: true, data: page }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: async () => ({ ok: true, data: null }),
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
      control,
      payload,
      image,
      workspaceFiles,
    });
    expect(
      await extended(
        { kind: "control", requestId: "c2", target, registryId: "claude", params: { controlId: "model", valueId: "opus", apply: "command" } },
        signal,
      ),
    ).toEqual({ ok: true, data: { status: "applied" } });
    expect(
      await extended({ kind: "payload", requestId: "p2", target, registryId: "claude", params: { ref: "pay-1" } }, signal),
    ).toMatchObject({ ok: true, data: { status: "loaded", body: "full" } });
    expect(
      await extended({ kind: "image", requestId: "i2", target, registryId: "claude", params: { ref: "img-1", thumbnail: true } }, signal),
    ).toEqual({ ok: true, data: { mediaType: "image/png", contentBase64: "AAAA", byteLength: 3 } });
    expect(
      await extended({ kind: "workspaceFiles", requestId: "w2", target, registryId: "claude", params: { q: "App", limit: 20 } }, signal),
    ).toEqual({ ok: true, data: { files: ["src/App.tsx"] } });
  });

  it("collapses repeated provider failure turns into one agent-failure notice", () => {
    const messages = desktopChatMessagesFromTurns([
      { role: "assistant", id: "e1", parts: [{ kind: "text", text: "Error: 529 overloaded" }] },
      { role: "assistant", id: "e2", parts: [{ kind: "text", text: "Error: 529 overloaded" }] },
    ]);
    expect(messages).toHaveLength(1);
    expect(messages[0].referenceParts).toEqual([
      expect.objectContaining({
        kind: "notice",
        source: "agent-failure",
        attempts: 2,
      }),
    ]);
  });
});

describe("desktopChatUserTextCount", () => {
  it("counts a turn the agent recorded without the staged image's mention", () => {
    const turn = { role: "user" as const, id: "u1", parts: [{ kind: "text" as const, text: "what is this?" }] };
    expect(desktopChatUserTextCount([turn], "@.ferryx-reference-chat-files/a1/shot.png what is this?")).toBe(1);
    expect(desktopChatUserTextCount([turn], "what is that?")).toBe(0);
  });
});
