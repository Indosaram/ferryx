import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";
import { DESKTOP_CHAT_QUEUE_BUSY, DESKTOP_CHAT_REFRESH_FAILED, desktopChatTransportFrom, type DesktopChatHandlers } from "./desktopChat";
import { CHAT_NO_AGENT, CHAT_NO_READER } from "./chatHostRefusal";
import {
  DESKTOP_CHAT_FILE_CAPABILITY,
  useDesktopChat,
  type DesktopChatFileStaging,
} from "./desktopChatLane";
import { ReferenceFileError, referenceSha256Hex } from "../remote/chat/referenceFiles";
import type { ReferencePrompt, ReferenceSubmitPayload } from "../remote/chat/referenceTypes";
import type { TerminalActivityState } from "./activity";
import type { TerminalSession } from "./types";

let sequence = 0;
function setup(capabilities: readonly string[] | null = [DESKTOP_CHAT_FILE_CAPABILITY], queue = false) {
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
      ...(queue ? { composer: { models: null, options: [], slashCommands: [], followUp: { queue: true, steer: false } } } : {}),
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
    session, activityState: queue ? "working" : null, identity: { hostId: "local" }, transport, visible: queue, pollMs: 0, fileStaging,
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
    expect(result.current.attachError?.message).toContain(DESKTOP_CHAT_FILE_CAPABILITY);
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
    expect(result.current.attachError?.message).toContain("no file staging route");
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
  it("queues follow-ups while working, supports edit/cancel, and drains automatically when idle", async () => {
    sequence += 1;
    const baseSession: TerminalSession = {
      id: `queue-pane-${sequence}`,
      cwd: "/repo",
      workspaceId: "ws",
      worktree: null,
      backendSessionId: `queue-backend-${sequence}`,
      lifecycle: "running",
      ownerId: "owner",
      daemonEpoch: "1",
      agentType: "claude",
    };
    const submitted: string[] = [];
    const submit = vi.fn<DesktopChatHandlers["submit"]>(async (request) => {
      submitted.push(request.params.text);
      return { ok: true, data: null };
    });
    const transport = desktopChatTransportFrom({
      history: async () => ({
        ok: true,
        data: {
          source: "claude-transcript",
          availability: "native",
          turns: [],
          hasMore: false,
          generation: "g1",
          composer: {
            models: null,
            options: [],
            slashCommands: [],
            followUp: { queue: true, steer: true },
          },
        },
      }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit,
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });

    const { result, rerender } = renderHook(
      ({ activityState }: { activityState: TerminalActivityState }) =>
        useDesktopChat({
          session: baseSession,
          activityState,
          identity: { hostId: "local" },
          transport,
          visible: true,
          pollMs: 0,
        }),
      { initialProps: { activityState: "working" } as { activityState: TerminalActivityState } },
    );

    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));

    act(() => {
      expect(result.current.queueMessage("first follow-up")).toBe(true);
      expect(result.current.queueMessage("second follow-up")).toBe(true);
    });
    expect(result.current.queuedMessages.map((row) => row.text)).toEqual(["first follow-up", "second follow-up"]);

    const firstId = result.current.queuedMessages[0]!.id;
    act(() => {
      result.current.editQueued(firstId, "edited follow-up");
    });
    // An edited message keeps its place ahead of the ones queued after it.
    expect(result.current.queuedMessages.map((row) => row.text)).toEqual(["edited follow-up", "second follow-up"]);

    const secondId = result.current.queuedMessages[1]!.id;
    act(() => {
      result.current.cancelQueued(secondId);
    });
    expect(result.current.queuedMessages.map((row) => row.text)).toEqual(["edited follow-up"]);

    rerender({ activityState: "done" });
    await vi.waitFor(() => expect(submitted).toEqual(["edited follow-up"]));
    await vi.waitFor(() => expect(result.current.queuedMessages).toHaveLength(0));
  });

  it.each([null, "done"] as const)(
    "does not call a fresh pane running while its agent rests (activity %s)",
    async (activityState) => {
      sequence += 1;
      const session: TerminalSession = {
        id: `fresh-pane-${sequence}`, cwd: "/repo", workspaceId: "ws", worktree: null,
        backendSessionId: `fresh-backend-${sequence}`,
        // A spawned tab stays "working" for as long as its terminal process does.
        lifecycle: "working", ownerId: "owner", daemonEpoch: "1", agentType: "claude",
      };
      const submitted: string[] = [];
      const transport = desktopChatTransportFrom({
        history: async () => ({ ok: true, data: {
          source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
          composer: { models: null, options: [], slashCommands: [], followUp: { queue: true, steer: false } },
        } }),
        prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
        submit: async (request) => {
          submitted.push(request.params.text);
          return { ok: true, data: null };
        },
        stop: async () => ({ ok: true, data: null }),
        answer: async () => ({ ok: true, data: null }),
        resolvePrompt: async () => ({ ok: true, data: null }),
      });
      const { result } = renderHook(() => useDesktopChat({
        session, activityState, identity: { hostId: "local" }, transport, visible: true, pollMs: 0,
      }));
      await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
      expect(result.current.isRunning).toBe(false);
      expect(result.current.queueMessage("hello")).toBe(false);
      await act(async () => { expect(result.current.send("hello")).toBe(true); });
      await vi.waitFor(() => expect(submitted).toEqual(["hello"]));
    },
  );

  it("keeps a queued message in place when Send now is refused, and sends it once accepted", async () => {
    sequence += 1;
    const session: TerminalSession = {
      id: `send-now-pane-${sequence}`, cwd: "/repo", workspaceId: "ws", worktree: null,
      backendSessionId: `send-now-backend-${sequence}`, lifecycle: "running",
      ownerId: "owner", daemonEpoch: "1", agentType: "claude",
    };
    const submitted: string[] = [];
    let prompt: ReferencePrompt | null = null;
    const transport = desktopChatTransportFrom({
      history: async () => ({ ok: true, data: {
        source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
        composer: { models: null, options: [], slashCommands: [], followUp: { queue: true, steer: false } },
      } }),
      prompt: async () => ({ ok: true, data: { prompt, screenRevision: prompt === null ? null : "rev-1" } }),
      submit: async (request) => {
        submitted.push(request.params.text);
        return { ok: true, data: null };
      },
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });
    const { result } = renderHook(() => useDesktopChat({
      session, activityState: "working", identity: { hostId: "local" }, transport, visible: true, pollMs: 0,
    }));
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
    act(() => {
      result.current.queueMessage("first");
      result.current.queueMessage("second");
    });
    const rows = result.current.queuedMessages;
    expect(rows).toHaveLength(2);

    // An open question holds the row, even when its text names one of the options.
    prompt = {
      id: "p1", agent: "claude", kind: "question", title: "Question", question: "Which?",
      options: [{ label: "first" }, { label: "other" }], multiSelect: false,
    };
    await act(async () => { await result.current.refresh(); });
    expect(result.current.prompt).not.toBeNull();
    act(() => result.current.sendQueuedNow(rows[0]!.id));
    expect(result.current.queuedMessages).toEqual(rows);
    expect(submitted).toEqual([]);

    prompt = null;
    await act(async () => { await result.current.refresh(); });
    await act(async () => { result.current.sendQueuedNow(rows[0]!.id); });
    await vi.waitFor(() => expect(submitted).toEqual(["first"]));
    expect(result.current.queuedMessages).toEqual([rows[1]]);

    // No staging route here: attaching leaves an error, which refuses every send.
    await act(async () => { await result.current.attachFiles([new File(["x"], "x.txt")]); });
    expect(result.current.attachError).not.toBeNull();
    act(() => result.current.sendQueuedNow(rows[1]!.id));
    expect(result.current.queuedMessages).toEqual([rows[1]]);
    expect(submitted).toEqual(["first"]);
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
    expect(result.current.warnings).toContain(CHAT_NO_AGENT);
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
    expect(result.current.warnings).toEqual([CHAT_NO_READER]);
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

  it("says why Send now waits while another message is on its way, until that one lands", async () => {
    sequence += 1;
    const session: TerminalSession = {
      id: `send-busy-pane-${sequence}`, cwd: "/repo", workspaceId: "ws", worktree: null,
      backendSessionId: `send-busy-backend-${sequence}`, lifecycle: "running",
      ownerId: "owner", daemonEpoch: "1", agentType: "claude",
    };
    const submitted: string[] = [];
    let land!: () => void;
    const transport = desktopChatTransportFrom({
      history: async () => ({ ok: true, data: {
        source: "claude-transcript", availability: "native", turns: [], hasMore: false, generation: "g1",
        composer: { models: null, options: [], slashCommands: [], followUp: { queue: true, steer: false } },
      } }),
      prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
      submit: (request) => {
        submitted.push(request.params.text);
        return new Promise((resolve) => { land = () => resolve({ ok: true, data: null }); });
      },
      stop: async () => ({ ok: true, data: null }),
      answer: async () => ({ ok: true, data: null }),
      resolvePrompt: async () => ({ ok: true, data: null }),
    });
    const { result } = renderHook(() => useDesktopChat({
      session, activityState: "working", identity: { hostId: "local" }, transport, visible: true, pollMs: 0,
    }));
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
    act(() => {
      result.current.queueMessage("first");
      result.current.queueMessage("second");
    });
    const rows = result.current.queuedMessages;
    act(() => result.current.sendQueuedNow(rows[0]!.id));
    await vi.waitFor(() => expect(submitted).toEqual(["first"]));
    expect(result.current.warnings).not.toContain(DESKTOP_CHAT_QUEUE_BUSY);

    act(() => result.current.sendQueuedNow(rows[1]!.id));
    expect(result.current.warnings).toContain(DESKTOP_CHAT_QUEUE_BUSY);
    expect(result.current.queuedMessages).toEqual([rows[1]]);

    await act(async () => { land(); });
    await vi.waitFor(() => expect(result.current.warnings).not.toContain(DESKTOP_CHAT_QUEUE_BUSY));
    expect(submitted).toEqual(["first"]);
  });

  it("stops saying a queued message waits for a file once the file is attached", async () => {
    const { result, file, stage } = setup(undefined, true);
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
    act(() => { result.current.queueMessage("later"); });
    const staged = stage.getMockImplementation()!;
    let arrive!: () => void;
    const arrived = new Promise<void>((resolve) => { arrive = resolve; });
    stage.mockImplementation(async (...args) => {
      await arrived;
      return staged(...args);
    });
    let attaching!: Promise<void>;
    act(() => { attaching = result.current.attachFiles([file]); });
    act(() => result.current.sendQueuedNow(result.current.queuedMessages[0]!.id));
    expect(result.current.warnings).toContain(DESKTOP_CHAT_QUEUE_BUSY);
    await act(async () => {
      arrive();
      await attaching;
    });
    expect(result.current.stagedFiles).toHaveLength(1);
    expect(result.current.warnings).not.toContain(DESKTOP_CHAT_QUEUE_BUSY);
    expect(result.current.queuedMessages).toHaveLength(1);
  });

  it.each([
    ["the other send fails", "INTERNAL"],
    ["the unconfirmed send is released", "OPERATION_OUTCOME_UNKNOWN"],
  ])("stops saying a queued message waits once %s", async (_name, code) => {
    const { result, submit } = setup(undefined, true);
    await vi.waitFor(() => expect(result.current.composerCapabilities?.followUp.queue).toBe(true));
    act(() => {
      result.current.queueMessage("first");
      result.current.queueMessage("second");
    });
    const rows = result.current.queuedMessages;
    let answer!: () => void;
    submit.mockImplementation(() => new Promise((resolve) => {
      answer = () => resolve({ ok: false, code, message: "no" });
    }));
    act(() => result.current.sendQueuedNow(rows[0]!.id));
    await vi.waitFor(() => expect(submit).toHaveBeenCalledTimes(1));
    act(() => result.current.sendQueuedNow(rows[1]!.id));
    expect(result.current.warnings).toContain(DESKTOP_CHAT_QUEUE_BUSY);

    await act(async () => { answer(); });
    if (code === "OPERATION_OUTCOME_UNKNOWN") {
      await vi.waitFor(() => expect(result.current.composerWarningAction).not.toBeNull());
      expect(result.current.warnings).toContain(DESKTOP_CHAT_QUEUE_BUSY);
      act(() => result.current.composerWarningAction!.onAction());
    }
    await vi.waitFor(() => expect(result.current.warnings).not.toContain(DESKTOP_CHAT_QUEUE_BUSY));
    expect(result.current.queuedMessages).toEqual([rows[1]]);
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
