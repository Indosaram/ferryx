import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";
import { DESKTOP_CHAT_REFRESH_FAILED, desktopChatTransportFrom, type DesktopChatHandlers } from "./desktopChat";
import { chatNoAgentText, chatNoReaderText } from "./chatHostRefusal";
import {
  DESKTOP_CHAT_FILE_CAPABILITY,
  describeFileRefusal,
  useDesktopChat,
  type DesktopChatFileStaging,
} from "./desktopChatLane";
import { SEND_QUEUE_UNSUPPORTED } from "../remote/chat/scheduledSendQueue";
import { ReferenceFileError, referenceSha256Hex } from "../remote/chat/referenceFiles";
import type { ReferenceSubmitPayload } from "../remote/chat/referenceTypes";
import type { TerminalSession } from "./types";

let sequence = 0;
function setup(capabilities: readonly string[] | null = [DESKTOP_CHAT_FILE_CAPABILITY]) {
  sequence += 1;
  const session: TerminalSession = {
    id: `attachment-pane-${sequence}`, cwd: "/repo", workspaceId: "ws", worktree: null,
    backendSessionId: `attachment-backend-${sequence}`, lifecycle: "running",
    ownerId: "owner", daemonEpoch: "1", agentType: "claude",
  };
  let resolveSubmit!: (payload: ReferenceSubmitPayload) => void;
  const submitted = new Promise<ReferenceSubmitPayload>((resolve) => { resolveSubmit = resolve; });
  const submit = vi.fn<DesktopChatHandlers["submit"]>(async (request) => {
    resolveSubmit(request.params);
    return { ok: true, data: null };
  });
  const transport = desktopChatTransportFrom({
    history: async () => ({ ok: true, data: {
      source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
    } }),
    prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
    submit,
    stop: async () => ({ ok: true, data: null }),
    answer: async () => ({ ok: true, data: null }),
    resolvePrompt: async () => ({ ok: true, data: null }),
  });
  const bytes = new TextEncoder().encode("notes");
  const file = new File([bytes], "notes.txt", { type: "text/plain" });
  // jsdom File does not implement arrayBuffer in every supported version.
  Object.defineProperty(file, "arrayBuffer", { value: async () => bytes.slice().buffer });
  const stage = vi.fn<DesktopChatFileStaging["transport"]["stage"]>(async (target, payload) => ({
    receipt: {
      hostId: target.hostId, attachmentId: "att-notes", sha256: await referenceSha256Hex(bytes),
      sizeBytes: payload.sizeBytes, mediaType: payload.mediaType,
    },
    displayName: payload.name,
    mentionText: "@notes.txt ",
  }));
  const fileStaging: DesktopChatFileStaging | undefined = capabilities === null
    ? undefined
    : {
        capabilities,
        transport: { stage, cancel: vi.fn(async () => true), remove: vi.fn(async () => true) },
      };
  const hook = renderHook(() => useDesktopChat({
    session, activityState: null, identity: { hostId: "local" }, transport, visible: false, pollMs: 0, fileStaging,
  }));
  return { ...hook, file, stage, submit, submitted, fileStaging };
}

afterEach(() => { cleanup(); localStorage.clear(); });

describe("desktopChatLane staged file delivery", () => {
  it("stages one file, puts its mention at the head of the draft, and forwards it in submit text", async () => {
    const { result, file, stage, submitted } = setup();
    act(() => result.current.setDraft("Read this"));
    await act(async () => { await result.current.attachFiles([file]); });
    expect(stage).toHaveBeenCalledTimes(1);
    expect(result.current.stagedFiles).toHaveLength(1);
    expect(result.current.attachError).toBeNull();
    expect(result.current.draft).toBe("@notes.txt Read this");
    // Editing the draft must not cause the lane to append a second copy of the receipt.
    act(() => result.current.setDraft(`${result.current.draft} carefully`));
    const text = result.current.draft;
    await act(async () => {
      expect(result.current.send(text)).toBe(true);
      expect(await submitted).toEqual({ text, attachmentIds: [], origin: "chat" });
    });
    expect(result.current.stagedFiles).toHaveLength(0);
  });

  it("refuses a host without the upload capability with a typed error and sends nothing", async () => {
    const { result, file, stage, submit } = setup([]);
    act(() => result.current.setDraft("Read this"));
    await act(async () => { await result.current.attachFiles([file]); });
    expect(result.current.attachError).toBeInstanceOf(ReferenceFileError);
    expect(result.current.attachError?.code).toBe("UNSUPPORTED");
    expect(result.current.attachError?.message).toContain("Update Ferryx on that computer");
    expect(result.current.attachError?.message).not.toContain(DESKTOP_CHAT_FILE_CAPABILITY);
    expect(result.current.draft).toBe("Read this");
    expect(result.current.send(result.current.draft)).toBe(false);
    expect(stage).not.toHaveBeenCalled();
    expect(submit).not.toHaveBeenCalled();
  });

  it("refuses with an honest local-chat error when no file staging transport is supplied", async () => {
    const { result, file, stage, submit } = setup(null);
    act(() => result.current.setDraft("Read this"));
    await act(async () => { await result.current.attachFiles([file]); });
    expect(result.current.attachError).toBeInstanceOf(ReferenceFileError);
    expect(result.current.attachError?.code).toBe("UNSUPPORTED");
    expect(result.current.attachError?.message).toContain("Files can't be attached in local chat yet.");
    expect(result.current.draft).toBe("Read this");
    expect(result.current.send(result.current.draft)).toBe(false);
    expect(stage).not.toHaveBeenCalled();
    expect(submit).not.toHaveBeenCalled();
  });

  it("keeps plain text free of mentions and attachment ids", async () => {
    const { result, stage, submitted } = setup();
    await act(async () => {
      expect(result.current.send("Plain text")).toBe(true);
      expect(await submitted).toEqual({ text: "Plain text", attachmentIds: [], origin: "chat" });
    });
    expect(stage).not.toHaveBeenCalled();
  });

  it("stages a prompt's answer file without touching the draft or the composer's staged files", async () => {
    const { result, file, stage } = setup();
    act(() => result.current.setDraft("Read this"));
    let receipts: readonly { mentionText: string }[] = [];
    await act(async () => { receipts = await result.current.attachAnswerFiles([file]); });
    expect(stage).toHaveBeenCalledTimes(1);
    // The answer text carries this mention; the card composes the answer, not this hook.
    expect(receipts.map((each) => each.mentionText)).toEqual(["@notes.txt "]);
    expect(result.current.draft).toBe("Read this");
    expect(result.current.stagedFiles).toHaveLength(0);
    expect(result.current.attachError).toBeNull();
  });

  it("refuses an answer file with a typed error where no staging route exists", async () => {
    const { result, file, stage } = setup(null);
    await act(async () => {
      await expect(result.current.attachAnswerFiles([file])).rejects.toMatchObject({
        name: "ReferenceFileError",
        code: "UNSUPPORTED",
      });
    });
    expect(stage).not.toHaveBeenCalled();
  });

  it("keeps the mention and receipt after a known failed submit without deleting the file", async () => {
    const { result, file, submit, fileStaging } = setup();
    let finish!: () => void;
    const completed = new Promise<void>((resolve) => { finish = resolve; });
    submit.mockImplementation(async () => {
      finish();
      return { ok: false, code: "FORBIDDEN", message: "View only" };
    });
    await act(async () => { await result.current.attachFiles([file]); });
    await act(async () => {
      expect(result.current.send(result.current.draft)).toBe(true);
      await completed;
    });
    expect(result.current.draft).toContain("@notes.txt");
    expect(result.current.stagedFiles).toHaveLength(1);
    if (!fileStaging) throw new Error("expected fileStaging");
    expect(fileStaging.transport.remove).not.toHaveBeenCalled();
    expect(fileStaging.transport.cancel).not.toHaveBeenCalled();
  });

  it("names the owning host when it refuses a staged file, and Retry clears that refusal", async () => {
    const { result, file, stage } = setup();
    stage.mockRejectedValueOnce(new ReferenceFileError("TIMEOUT", "no route", false, {
      hostId: "host-9", hostLabel: "studio", cause: "unreachable",
    }));
    await act(async () => { await result.current.attachFiles([file]); });
    expect(result.current.attachError?.details).toMatchObject({ cause: "unreachable" });
    expect(result.current.hostRefusal).toEqual({ cause: "unreachable", hostId: "host-9", hostLabel: "studio" });
    await act(async () => { await result.current.retryHost(); });
    expect(result.current.attachError).toBeNull();
    expect(result.current.hostRefusal).toBeNull();
  });

  it("names the owning host when it refuses a send and keeps the draft", async () => {
    const { result, submit } = setup();
    let finish!: () => void;
    const completed = new Promise<void>((resolve) => { finish = resolve; });
    submit.mockImplementation(async () => {
      finish();
      return {
        ok: false,
        code: "TARGET_EXPIRED",
        message: "retired",
        details: { hostId: "host-9", hostLabel: "studio", cause: "expired" },
      };
    });
    act(() => result.current.setDraft("hello"));
    await act(async () => {
      expect(result.current.send("hello")).toBe(true);
      await completed;
    });
    expect(result.current.hostRefusal).toMatchObject({ cause: "expired", hostLabel: "studio" });
    expect(result.current.draft).toBe("hello");
  });
});

describe("desktopChatLane follow-up queue, controls, and workspace files", () => {
  /** The host's queue, as the reference-chat queue route keeps it. */
  function hostQueue(initial: { id: string; text: string; state: "queued" | "unknown" }[] = []) {
    let rows = [...initial];
    const handler = vi.fn<NonNullable<DesktopChatHandlers["queue"]>>(async (request) => {
      const params = request.params;
      if (params.action === "enqueue") rows = [...rows, { id: request.requestId, text: params.text, state: "queued" }];
      else if (params.action === "edit") rows = rows.map((row) => (row.id === params.id ? { ...row, text: params.text } : row));
      else if (params.action === "remove") rows = rows.filter((row) => row.id !== params.id);
      else if (params.action === "retry") {
        rows = rows.map((row) => (row.id === params.id ? { id: request.requestId, text: row.text, state: "queued" } : row));
      }
      return { ok: true, data: { rows } };
    });
    return { handler, rows: () => rows };
  }

  function queueLane(queue: NonNullable<DesktopChatHandlers["queue"]>) {
    sequence += 1;
    const session: TerminalSession = {
      id: `queue-pane-${sequence}`, cwd: "/repo", workspaceId: "ws", worktree: null,
      backendSessionId: `queue-backend-${sequence}`, lifecycle: "running",
      ownerId: "owner", daemonEpoch: "1", agentType: "claude", agentSessionId: "conversation-1",
    };
    const submit = vi.fn<DesktopChatHandlers["submit"]>(async () => ({ ok: true, data: null }));
    const transport = desktopChatTransportFrom({
      history: async () => ({ ok: true, data: {
        source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
        composer: { models: null, options: [], slashCommands: [], followUp: { queue: true, steer: true } },
      } }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit,
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
      queue,
    });
    const hook = renderHook(() => useDesktopChat({
      session, activityState: "working", identity: { hostId: "local" }, transport, visible: true, pollMs: 0,
    }));
    return { ...hook, submit };
  }

  it("queues on the host with the conversation it expects, then edits, sends now and removes there", async () => {
    const host = hostQueue();
    const { result, submit } = queueLane(host.handler);
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));

    for (const text of ["first", "second"]) {
      act(() => result.current.setDraft(text));
      await act(async () => { result.current.queueMessage(text); });
    }
    expect(result.current.queuedMessages.map((row) => row.text)).toEqual(["first", "second"]);
    expect(result.current.draft).toBe("");
    const enqueue = host.handler.mock.calls.map(([request]) => request).find((request) => request.params.action === "enqueue");
    expect(enqueue?.target.providerSessionId).toBe("conversation-1");

    const [first, second] = result.current.queuedMessages;
    await act(async () => { result.current.editQueued(first!.id, "edited"); });
    expect(result.current.queuedMessages.map((row) => row.text)).toEqual(["edited", "second"]);
    await act(async () => { result.current.sendQueuedNow(first!.id); });
    expect(host.handler.mock.calls.at(-1)?.[0].params).toEqual({ action: "sendNow", id: first!.id });
    await act(async () => { result.current.cancelQueued(second!.id); });
    expect(result.current.queuedMessages.map((row) => row.text)).toEqual(["edited"]);
    expect(submit).not.toHaveBeenCalled();
  });

  it("says a message is on its way only until the host takes it, and why a shell refused one", async () => {
    const session: TerminalSession = {
      id: "ended-pane", cwd: "/repo", workspaceId: "ws", worktree: null, backendSessionId: "ended-backend",
      lifecycle: "running", ownerId: "owner", daemonEpoch: "1", agentType: "maho",
    };
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    let agent = true;
    const transport = desktopChatTransportFrom({
      history: async () => ({ ok: true, data: {
        source: "omo-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
      } }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: async () => {
        if (!agent) return { ok: false, code: "UNSUPPORTED", message: "refused", details: { cause: "noAgent" } };
        await held;
        return { ok: true, data: null };
      },
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });
    const { result } = renderHook(() => useDesktopChat({
      session, activityState: null, identity: { hostId: "local" }, transport, visible: false, pollMs: 0,
    }));
    act(() => { void result.current.send("/exit"); });
    await vi.waitFor(() => expect(result.current.messages).toMatchObject([{ content: "/exit", pending: true }]));
    await act(async () => { release(); await held; });
    await vi.waitFor(() => expect(result.current.messages).toMatchObject([{ content: "/exit", pending: false }]));

    agent = false;
    await act(async () => { await result.current.send("still there?"); });
    expect(result.current.warnings).toContain(chatNoAgentText());
    expect(result.current.draft).toBe("still there?");
  });

  it("says no agent is running instead of asking for a chat only an agent has", async () => {
    const history = vi.fn<DesktopChatHandlers["history"]>(async () => ({ ok: true, data: {
      source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
    } }));
    const transport = desktopChatTransportFrom({
      history,
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: async () => ({ ok: true, data: null }),
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });
    const pane = (agentType: TerminalSession["agentType"]): TerminalSession => ({
      id: "bare-pane", cwd: "/repo", workspaceId: "ws", worktree: null, backendSessionId: "bare-backend",
      lifecycle: "running", ownerId: "owner", daemonEpoch: "1", agentType,
    });
    const { result, rerender } = renderHook(({ session }) => useDesktopChat({
      session, activityState: null, identity: { hostId: "local" }, transport, visible: false, pollMs: 0,
    }), { initialProps: { session: pane(null) } });
    await act(async () => { await result.current.refresh(); });
    expect(result.current.warnings).toEqual([chatNoReaderText()]);
    expect(history).not.toHaveBeenCalled();
    rerender({ session: pane("claude") });
    await act(async () => { await result.current.refresh(); });
    expect(result.current.warnings).toEqual([]);
  });

  it("reports a failed refresh, but not an agent that has no conversation yet", async () => {
    const session: TerminalSession = {
      id: "unstarted-pane", cwd: "/repo", workspaceId: "ws", worktree: null, backendSessionId: "unstarted-backend",
      lifecycle: "running", ownerId: "owner", daemonEpoch: "1", agentType: "antigravity",
    };
    let code = "INTERNAL";
    const transport = desktopChatTransportFrom({
      history: async () => ({ ok: false, code, message: "refused" }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: async () => ({ ok: true, data: null }),
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });
    const { result } = renderHook(() => useDesktopChat({
      session, activityState: null, identity: { hostId: "local" }, transport, visible: false, pollMs: 0,
    }));
    await act(async () => { await result.current.refresh(); });
    expect(result.current.warnings).toContain(DESKTOP_CHAT_REFRESH_FAILED);
    code = "NOT_FOUND";
    await act(async () => { await result.current.refresh(); });
    expect(result.current.warnings).toEqual([]);
  });

  it("shows an unconfirmed row and sends it again only on Retry", async () => {
    const host = hostQueue([{ id: "lost", text: "did it arrive", state: "unknown" }]);
    const { result } = queueLane(host.handler);
    await vi.waitFor(() => expect(result.current.queuedMessages.map((row) => row.state)).toEqual(["unknown"]));
    expect(host.handler.mock.calls.map(([request]) => request.params.action)).toEqual(["list"]);

    await act(async () => { result.current.retryQueued("lost"); });
    expect(result.current.queuedMessages.map((row) => row.state)).toEqual(["queued"]);
    expect(result.current.queuedMessages[0]!.id).not.toBe("lost");
  });

  it("keeps the text in the composer when the host has no queue", async () => {
    const { result } = queueLane(vi.fn<NonNullable<DesktopChatHandlers["queue"]>>(async (request) =>
      request.params.action === "list"
        ? { ok: true, data: { rows: [] } }
        : { ok: false, code: "UNSUPPORTED", message: "owner too old", details: { cause: "ownerTooOld" } }));
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
    act(() => result.current.setDraft("keep me"));
    await act(async () => { result.current.queueMessage("keep me"); });
    expect(result.current.draft).toBe("keep me");
    expect(result.current.warnings).toContain(SEND_QUEUE_UNSUPPORTED);
  });

  it("shows a plain user-facing message for a queue refusal that is not a missing queue", async () => {
    const { result } = queueLane(vi.fn<NonNullable<DesktopChatHandlers["queue"]>>(async (request) =>
      request.params.action === "list"
        ? { ok: true, data: { rows: [] } }
        : { ok: false, code: "UNSUPPORTED", message: "start an agent first" }));
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
    await act(async () => { result.current.queueMessage("keep me"); });
    expect(result.current.warnings.some((warning) => warning.includes("Couldn't update the message queue."))).toBe(true);
    expect(result.current.warnings).not.toContain("start an agent first");
    expect(result.current.warnings).not.toContain(SEND_QUEUE_UNSUPPORTED);
  });

  it("applies live controls, rejects start-only controls, and holds an unconfirmed value but not another one", async () => {
    sequence += 1;
    const session: TerminalSession = {
      id: `ctrl-pane-${sequence}`,
      cwd: "/repo",
      workspaceId: "ws",
      worktree: null,
      backendSessionId: `ctrl-backend-${sequence}`,
      lifecycle: "running",
      ownerId: "owner",
      daemonEpoch: "1",
      agentType: "claude",
    };
    const control = vi
      .fn<NonNullable<DesktopChatHandlers["control"]>>()
      .mockResolvedValueOnce({ ok: true, data: { status: "applied" } })
      .mockResolvedValueOnce({ ok: false, code: "OPERATION_OUTCOME_UNKNOWN", message: "timed out" })
      .mockResolvedValueOnce({ ok: true, data: { status: "applied" } });
    const workspaceFiles = vi.fn<NonNullable<DesktopChatHandlers["workspaceFiles"]>>(async () => ({
      ok: true,
      data: { files: ["src/index.ts", "src/App.tsx"] },
    }));
    const transport = desktopChatTransportFrom({
      history: async () => ({
        ok: true,
        data: { source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1" },
      }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: async () => ({ ok: true, data: null }),
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
      control,
      workspaceFiles,
    });

    const { result } = renderHook(() =>
      useDesktopChat({ session, identity: { hostId: "local" }, transport, visible: true, pollMs: 0 }),
    );

    act(() => {
      result.current.applyControl({ controlId: "sandbox", valueId: "strict", label: "Strict", apply: "start-only" });
    });
    expect(result.current.controlNotice).toEqual({
      status: "rejected",
      message: "This option applies only when the session starts.",
    });
    expect(control).not.toHaveBeenCalled();

    act(() => {
      result.current.applyControl({ controlId: "model", valueId: "opus", label: "Opus", apply: "command" });
    });
    await vi.waitFor(() => expect(result.current.controlNotice).toEqual({ status: "applied", message: "Applied." }));

    act(() => {
      result.current.applyControl({ controlId: "model", valueId: "sonnet", label: "Sonnet", apply: "command" });
    });
    await vi.waitFor(() => expect(result.current.controlNotice?.status).toBe("unknown"));

    act(() => {
      result.current.applyControl({ controlId: "model", valueId: "sonnet", label: "Sonnet", apply: "command" });
    });
    expect(control).toHaveBeenCalledTimes(2);

    act(() => {
      result.current.applyControl({ controlId: "model", valueId: "haiku", label: "Haiku", apply: "command" });
    });
    await vi.waitFor(() => expect(result.current.controlNotice?.status).toBe("applied"));
    expect(control).toHaveBeenCalledTimes(3);

    const files = await result.current.searchWorkspaceFiles("App");
    expect(files).toEqual([
      { id: "src/index.ts", kind: "file", label: "src/index.ts" },
      { id: "src/App.tsx", kind: "file", label: "src/App.tsx" },
    ]);
  });
});

describe("desktopChatLane file refusal wording", () => {
  it("shows the shared limit sentence on an ordinary pane and keeps the code and details", () => {
    const refusal = new ReferenceFileError("PAYLOAD_TOO_LARGE", "413 from host", false, { hostId: "h1" });
    const shown = describeFileRefusal({}, refusal);
    expect(shown.message).toBe("Your computer didn't take that file: this message has too many files, or they are too large.");
    expect(shown.code).toBe("PAYLOAD_TOO_LARGE");
    expect(shown.details).toEqual({ hostId: "h1" });
  });

  it("keeps a surface's own wording, so the supervisor pane's localized limits are not replaced", () => {
    const own = new ReferenceFileError("PAYLOAD_TOO_LARGE", "파일은 최대 8개, 각 10MB까지 보낼 수 있습니다.");
    const shown = describeFileRefusal({ describe: () => own }, new ReferenceFileError("PAYLOAD_TOO_LARGE", "413"));
    expect(shown).toBe(own);
  });

  it("passes any other refusal through unchanged", () => {
    const refusal = new ReferenceFileError("NOT_FOUND", "gone");
    expect(describeFileRefusal({}, refusal)).toBe(refusal);
  });
});
