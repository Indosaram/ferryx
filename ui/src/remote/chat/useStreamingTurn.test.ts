import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import type { CancelTurnResult, ChatEvent, ChatResult, ResumeStreamSnapshot } from "../../lib/supervisorChatTypes";
import { useStreamingTurn } from "./useStreamingTurn";

function makeMockClient(overrides?: {
  cancelTurn?: SupervisorChatClient["cancelTurn"];
  threadEvents?: SupervisorChatClient["threadEvents"];
}) {
  const listeners = new Set<(event: ChatEvent) => void>();
  const cancelTurn =
    overrides?.cancelTurn ??
    vi.fn(async (): Promise<{ ok: true; value: CancelTurnResult }> => ({
      ok: true,
      value: { cancelled: true, status: "cancelling" },
    }));
  const threadEvents =
    overrides?.threadEvents ??
    vi.fn(async () => ({
      ok: true as const,
      value: { events: [] },
    }));

  const client = {
    subscribe: vi.fn((handler: (event: ChatEvent) => void) => {
      listeners.add(handler);
      return () => {
        listeners.delete(handler);
      };
    }),
    cancelTurn,
    threadEvents,
  } as unknown as SupervisorChatClient;

  const emit = (event: ChatEvent) => {
    for (const listener of listeners) {
      listener(event);
    }
  };

  return { client, emit, cancelTurn, threadEvents };
}

describe("useStreamingTurn", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("streams multi-chunk deltas, updates ActivityState, handles Stop, and reconciles on turnAssistant", async () => {
    const { client, emit, cancelTurn } = makeMockClient();
    const onReconcile = vi.fn();

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
        onReconcile,
      }),
    );

    expect(result.current.isStreaming).toBe(false);
    expect(result.current.activityState).toBe("idle");
    expect(result.current.stopLabel).toBe("Stop");

    act(() => {
      emit({
        kind: "activityChanged",
        threadId: "thr-1",
        turnId: "turn-1",
        state: "thinking",
      });
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "Hello ",
        seq: 0,
      });
      emit({
        kind: "activityChanged",
        threadId: "thr-1",
        turnId: "turn-1",
        state: "running_tool",
        label: "bash",
      });
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "world!",
        seq: 1,
      });
    });

    expect(result.current.isStreaming).toBe(true);
    expect(result.current.streamingText).toBe("Hello world!");
    expect(result.current.activityState).toBe("running_tool");
    expect(result.current.activityLabel).toBe("bash");
    expect(result.current.activeRequestId).toBe("req-1");

    let cancelRes: ChatResult<CancelTurnResult> | null = null;
    await act(async () => {
      cancelRes = await result.current.cancelTurn();
    });

    expect(cancelTurn).toHaveBeenCalledTimes(1);
    expect(cancelTurn).toHaveBeenCalledWith("thr-1", "req-1");
    expect(cancelRes).toEqual({ ok: true, value: { cancelled: true, status: "cancelling" } });
    expect(result.current.isStopping).toBe(true);
    expect(result.current.stopLabel).toBe("Stopping...");

    act(() => {
      emit({
        kind: "turnAssistant",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        content: "Hello world!",
        createdAt: "2026-12-23T00:00:00Z",
      });
    });

    expect(result.current.isStreaming).toBe(false);
    expect(result.current.isStopping).toBe(false);
    expect(result.current.stopLabel).toBe("Stop");
    expect(result.current.streamingText).toBe("");
    expect(result.current.activityState).toBe("idle");
    expect(onReconcile).toHaveBeenCalledTimes(1);
  });

  it("deduplicates duplicate seq and orders out-of-order deltas", () => {
    const { client, emit } = makeMockClient();

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
      }),
    );

    act(() => {
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "A",
        seq: 0,
      });
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "C",
        seq: 2,
      });
      // Duplicate seq 2 should be ignored.
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "DUP",
        seq: 2,
      });
      // Out-of-order seq 1 should slot cleanly between 0 and 2.
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "B",
        seq: 1,
      });
    });

    expect(result.current.streamingText).toBe("ABC");
  });

  it("makes repeated cancelTurn calls idempotent while stopping", async () => {
    let resolveCancel: ((value: { ok: true; value: CancelTurnResult }) => void) | null = null;
    const cancelTurn = vi.fn(
      () =>
        new Promise<{ ok: true; value: CancelTurnResult }>((resolve) => {
          resolveCancel = resolve;
        }),
    );
    const { client, emit } = makeMockClient({ cancelTurn });

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
      }),
    );

    act(() => {
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "hi",
        seq: 0,
      });
    });

    let p1!: Promise<ChatResult<CancelTurnResult> | null>;
    let p2!: Promise<ChatResult<CancelTurnResult> | null>;
    act(() => {
      p1 = result.current.cancelTurn();
      p2 = result.current.cancelTurn();
    });

    expect(result.current.isStopping).toBe(true);
    expect(result.current.stopLabel).toBe("Stopping...");
    expect(cancelTurn).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveCancel?.({ ok: true, value: { cancelled: true, status: "cancelling" } });
      await Promise.all([p1, p2]);
    });

    expect(result.current.isStopping).toBe(true);
    expect(result.current.lastCancelResult).toEqual({
      cancelled: true,
      status: "cancelling",
    });
  });

  it("isolates streaming state per (supervisorId, threadId)", () => {
    const { client, emit } = makeMockClient();

    const { result, rerender } = renderHook(
      ({ supervisorId, threadId }) =>
        useStreamingTurn({ client, supervisorId, threadId }),
      { initialProps: { supervisorId: "sup-1", threadId: "thr-1" } },
    );

    act(() => {
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "sup1-thr1",
        seq: 0,
      });
      // Event for another thread must be ignored.
      emit({
        kind: "turnDelta",
        threadId: "thr-2",
        turnId: "turn-2",
        requestId: "req-2",
        delta: "other-thread",
        seq: 0,
      });
    });

    expect(result.current.streamingText).toBe("sup1-thr1");

    // Switching supervisor with the same threadId isolates state.
    rerender({ supervisorId: "sup-2", threadId: "thr-1" });
    expect(result.current.streamingText).toBe("");
    expect(result.current.isStreaming).toBe(false);

    // Switching back restores sup-1/thr-1 intact.
    rerender({ supervisorId: "sup-1", threadId: "thr-1" });
    expect(result.current.streamingText).toBe("sup1-thr1");
  });

  it("falls back to polling threadEvents on socket drop and stops on reconnect", async () => {
    vi.useFakeTimers();
    const threadEvents = vi
      .fn()
      .mockResolvedValueOnce({ ok: true, value: { events: [{ eventId: "e1" }] } })
      .mockResolvedValue({
        ok: true,
        value: { events: [{ eventId: "e1" }, { eventId: "e2" }] },
      });
    const { client } = makeMockClient({ threadEvents });
    const onReconcile = vi.fn();

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
        onReconcile,
        fallbackPollMs: 1000,
      }),
    );

    expect(result.current.usingFallback).toBe(false);

    await act(async () => {
      result.current.setSocketConnected(false);
    });

    expect(result.current.usingFallback).toBe(true);
    expect(threadEvents).toHaveBeenCalledTimes(1);
    expect(onReconcile).toHaveBeenCalledTimes(1);

    await act(async () => {
      vi.advanceTimersByTime(1000);
    });

    expect(threadEvents).toHaveBeenCalledTimes(2);
    expect(onReconcile).toHaveBeenCalledTimes(2);

    await act(async () => {
      result.current.setSocketConnected(true);
    });

    expect(result.current.usingFallback).toBe(false);

    await act(async () => {
      vi.advanceTimersByTime(3000);
    });

    expect(threadEvents).toHaveBeenCalledTimes(2);
  });

  it("tracks toolCallUpdated live, clears turnId on activityChanged(idle), and settles cleanly on turnCancelled", () => {
    const { client, emit } = makeMockClient();
    const onReconcile = vi.fn();

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
        onReconcile,
      }),
    );

    act(() => {
      emit({
        kind: "toolCallUpdated",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        callId: "call-1",
        name: "bash",
        status: "running",
        summary: "ls -la",
        seq: 1,
      });
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "Partial ",
        seq: 2,
      });
    });

    expect(result.current.isStreaming).toBe(true);
    expect(result.current.streamingToolCalls).toEqual([
      { callId: "call-1", name: "bash", status: "running", summary: "ls -la", ok: null },
    ]);
    expect(result.current.activityState).toBe("running_tool");

    // Trailing synthetic ActivityChanged(Idle) leaves activeTurnId === null.
    act(() => {
      emit({
        kind: "activityChanged",
        threadId: "thr-1",
        turnId: "turn-1:cancelled",
        state: "idle",
      });
    });
    expect(result.current.activeTurnId).toBeNull();
    expect(result.current.activityState).toBe("idle");

    // Terminal turnCancelled clears deltas, toolCalls, stopping flags and triggers reconcile.
    act(() => {
      emit({
        kind: "turnCancelled",
        threadId: "thr-1",
        turnId: "turn-1",
        assistantTurnId: "asst-1",
        requestId: "req-1",
        partialContent: "Partial ",
        createdAt: "2026-12-25T00:00:00Z",
      });
    });

    expect(result.current.isStreaming).toBe(false);
    expect(result.current.streamingText).toBe("");
    expect(result.current.streamingToolCalls).toEqual([]);
    expect(result.current.activeTurnId).toBeNull();
    expect(result.current.isStopping).toBe(false);
    expect(onReconcile).toHaveBeenCalledTimes(1);
  });

  it("resumes missed frames via resumeStream(afterSeq) on reconnect and falls back silently on 400/404", async () => {
    const resumeStream = vi.fn().mockResolvedValueOnce({
      ok: true as const,
      value: {
        state: "streaming" as const,
        streamId: "s1",
        requestId: "req-1",
        turnId: "turn-1",
        lastSeq: 2,
        gap: false,
        frames: [
          {
            seq: 2,
            event: {
              kind: "turnDelta" as const,
              threadId: "thr-1",
              turnId: "turn-1",
              requestId: "req-1",
              delta: "world",
              seq: 2,
            },
          },
        ],
      },
    });

    const { client, emit } = makeMockClient();
    (client as unknown as { resumeStream: typeof resumeStream }).resumeStream = resumeStream;
    const onReconcile = vi.fn();

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
        onReconcile,
      }),
    );

    act(() => {
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "Hello ",
        seq: 1,
      });
    });

    await act(async () => {
      result.current.setSocketConnected(false);
    });
    await act(async () => {
      result.current.setSocketConnected(true);
    });

    expect(resumeStream).toHaveBeenCalledWith("thr-1", 1);
    expect(result.current.streamingText).toBe("Hello world");
    expect(result.current.lastError).toBeNull();

    // Older holder returning 404 NOT_FOUND falls back silently to onReconcile without setting lastError.
    resumeStream.mockResolvedValueOnce({
      ok: false as const,
      error: {
        code: "NOT_FOUND",
        message: "not found",
        status: 404,
        holderMachineId: null,
        holderLabel: null,
      },
    });
    const before = onReconcile.mock.calls.length;
    await act(async () => {
      result.current.setSocketConnected(false);
    });
    await act(async () => {
      result.current.setSocketConnected(true);
    });

    expect(onReconcile.mock.calls.length).toBeGreaterThan(before);
    expect(result.current.lastError).toBeNull();
  });

  it("discards stale in-flight resumeStream responses after a live terminal event or newer turn", async () => {
    let resolveResume!: (value: unknown) => void;
    const resumeStream = vi.fn().mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveResume = resolve;
        }),
    );

    const { client, emit } = makeMockClient();
    (client as unknown as { resumeStream: typeof resumeStream }).resumeStream = resumeStream;
    const onReconcile = vi.fn();

    const { result } = renderHook(() =>
      useStreamingTurn({
        client,
        supervisorId: "sup-1",
        threadId: "thr-1",
        onReconcile,
      }),
    );

    act(() => {
      emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        delta: "Part 1",
        seq: 1,
      });
    });

    await act(async () => {
      result.current.setSocketConnected(false);
    });
    await act(async () => {
      result.current.setSocketConnected(true);
    });
    expect(resumeStream).toHaveBeenCalledTimes(1);

    // Live WS delivers turnAssistant for turn-1 BEFORE the HTTP resumeStream resolves.
    act(() => {
      emit({
        kind: "turnAssistant",
        threadId: "thr-1",
        turnId: "turn-1",
        requestId: "req-1",
        content: "Part 1 done",
        createdAt: "2026-12-25T00:00:00Z",
      });
    });
    expect(result.current.isStreaming).toBe(false);

    // Now the stale resumeStream response arrives still claiming turn-1 is streaming.
    await act(async () => {
      resolveResume({
        ok: true as const,
        value: {
          state: "streaming" as const,
          streamId: "s1",
          requestId: "req-1",
          turnId: "turn-1",
          lastSeq: 2,
          gap: false,
          frames: [
            {
              seq: 2,
              event: {
                kind: "turnDelta" as const,
                threadId: "thr-1",
                turnId: "turn-1",
                requestId: "req-1",
                delta: " stale ghost",
                seq: 2,
              },
            },
          ],
        },
      });
    });

    // Ghost stream must NOT be resurrected.
    expect(result.current.isStreaming).toBe(false);
    expect(result.current.streamingText).toBe("");
    expect(result.current.activityState).toBe("idle");
  });

  const delta = (turnId: string, seq: number, text: string): ChatEvent => ({
    kind: "turnDelta", threadId: "thr-1", turnId, requestId: `req-${turnId}`, delta: text, seq,
  });
  const snapshot = (
    state: ResumeStreamSnapshot["state"],
    turnId: string,
    events: readonly ChatEvent[],
  ): { ok: true; value: ResumeStreamSnapshot } => ({
    ok: true,
    value: {
      state,
      turnId,
      requestId: `req-${turnId}`,
      lastSeq: events.length,
      gap: false,
      frames: events.map((event, index) => ({ seq: "seq" in event ? event.seq : index + 1, event })),
    },
  });
  const reply: ChatEvent = {
    kind: "turnAssistant", threadId: "thr-1", turnId: "turn-1", requestId: "req-turn-1",
    content: "Hello world", createdAt: "2026-12-25T00:00:00Z",
  };
  function mountResumable(resumeStream: SupervisorChatClient["resumeStream"]) {
    const { client, emit } = makeMockClient();
    (client as { resumeStream: SupervisorChatClient["resumeStream"] }).resumeStream = resumeStream;
    const onReconcile = vi.fn();
    const hook = renderHook(
      ({ threadId }: { threadId: string | null }) =>
        useStreamingTurn({ client, supervisorId: "sup-1", threadId, onReconcile }),
      { initialProps: { threadId: "thr-1" } as { threadId: string | null } },
    );
    const reconnect = async () => {
      await act(async () => hook.result.current.setSocketConnected(false));
      await act(async () => hook.result.current.setSocketConnected(true));
    };
    return { ...hook, emit, onReconcile, reconnect };
  }

  it.each(["thr-2", null])("settles a turn that finished while %s was open instead", async (away) => {
    const resumeStream = vi.fn<SupervisorChatClient["resumeStream"]>(async () => snapshot("idle", "turn-1", [reply]));
    const { result, rerender, emit, onReconcile } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 1, "Hello ")));
    rerender({ threadId: away });
    act(() => emit(reply));
    expect(resumeStream).not.toHaveBeenCalled();

    await act(async () => rerender({ threadId: "thr-1" }));
    expect(resumeStream).toHaveBeenCalledTimes(1);
    expect(resumeStream).toHaveBeenCalledWith("thr-1", 1);
    expect(result.current.isStreaming).toBe(false);
    expect(result.current.activeRequestId).toBeNull();
    expect(onReconcile).toHaveBeenCalledTimes(1);
  });

  it("drops the partial reply of a returned-to thread when the holder cannot resume it", async () => {
    const resumeStream = vi.fn<SupervisorChatClient["resumeStream"]>(async () => ({
      ok: false,
      error: { code: "NOT_FOUND", message: "not found", status: 404, holderMachineId: null, holderLabel: null },
    }));
    const { result, rerender, emit, onReconcile } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 1, "Hello ")));
    rerender({ threadId: "thr-2" });
    await act(async () => rerender({ threadId: "thr-1" }));
    expect(result.current.isStreaming).toBe(false);
    expect(onReconcile).toHaveBeenCalledTimes(1);
  });

  it("drops the held turn when a later one has finished too", async () => {
    const resumeStream = vi.fn<SupervisorChatClient["resumeStream"]>(async () => snapshot("idle", "turn-2", []));
    const { result, emit, onReconcile, reconnect } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 1, "old")));
    await reconnect();
    expect(resumeStream).toHaveBeenCalledTimes(1);
    expect(result.current.isStreaming).toBe(false);
    expect(onReconcile).toHaveBeenCalledTimes(1);
  });

  it("shows a turn that began while disconnected from its first frame", async () => {
    const all = [delta("turn-2", 1, "one "), delta("turn-2", 2, "two "), delta("turn-2", 3, "three ")];
    const resumeStream = vi.fn<SupervisorChatClient["resumeStream"]>(async (_threadId, afterSeq = 0) =>
      snapshot("streaming", "turn-2", all.slice(afterSeq)),
    );
    const { result, emit, onReconcile, reconnect } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 2, "old")));
    await reconnect();
    expect(resumeStream.mock.calls).toEqual([["thr-1", 2], ["thr-1", undefined]]);
    expect(result.current.streamingText).toBe("one two three ");
    expect(result.current.activeTurnId).toBe("turn-2");
    expect(onReconcile).toHaveBeenCalledTimes(1);

    act(() => emit(delta("turn-2", 4, "four")));
    expect(result.current.streamingText).toBe("one two three four");
  });

  it("fills in the beginning of a new turn whose live frames overtook the resume answer", async () => {
    const all = [delta("turn-2", 1, "one "), delta("turn-2", 2, "two "), delta("turn-2", 3, "three")];
    let answerFirst!: (value: Awaited<ReturnType<SupervisorChatClient["resumeStream"]>>) => void;
    const resumeStream = vi
      .fn<SupervisorChatClient["resumeStream"]>(async () => snapshot("streaming", "turn-2", all))
      .mockImplementationOnce(() => new Promise((resolve) => { answerFirst = resolve; }));
    const { result, emit, reconnect } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 2, "old")));
    await reconnect();
    act(() => emit(all[2]!));
    expect(result.current.streamingText).toBe("three");
    await act(async () => answerFirst(snapshot("streaming", "turn-2", all.slice(2))));
    expect(result.current.streamingText).toBe("one two three");
  });

  it.each([
    ["reply", reply],
    ["cancel", {
      kind: "turnCancelled", threadId: "thr-1", turnId: "user-1", assistantTurnId: "turn-1",
      requestId: "req-turn-1", createdAt: "2026-12-25T00:00:00Z",
    }],
    ["error", {
      kind: "turnError", threadId: "thr-1", turnId: "user-1", requestId: "req-turn-1", error: "boom",
      createdAt: "2026-12-25T00:00:00Z",
    }],
  ] satisfies readonly (readonly [string, ChatEvent])[])(
    "ignores frames of a turn that arrive after its %s",
    (_name, terminal) => {
      const { client, emit } = makeMockClient();
      const { result } = renderHook(() => useStreamingTurn({ client, supervisorId: "sup-1", threadId: "thr-1" }));
      act(() => {
        emit(delta("turn-1", 1, "Hello "));
        emit({ kind: "activityChanged", threadId: "thr-1", turnId: "turn-1", state: "idle" });
        emit(terminal);
        emit(delta("turn-1", 2, "world"));
        emit({
          kind: "toolCallUpdated", threadId: "thr-1", turnId: "turn-1", requestId: "req-turn-1",
          callId: "call-1", name: "bash", status: "running", seq: 3,
        });
        emit({ kind: "activityChanged", threadId: "thr-1", turnId: "turn-1", state: "thinking" });
      });
      expect(result.current.isStreaming).toBe(false);
      expect(result.current.activeRequestId).toBeNull();

      act(() => emit(delta("turn-2", 1, "Next")));
      expect(result.current.streamingText).toBe("Next");
    },
  );

  it("asks again when a resume fails, until the finished turn is settled", async () => {
    vi.useFakeTimers();
    const resumeStream = vi
      .fn<SupervisorChatClient["resumeStream"]>(async () => snapshot("idle", "turn-1", [reply]))
      .mockResolvedValueOnce({
        ok: false,
        error: { code: "OFFLINE", message: "lost", status: null, holderMachineId: null, holderLabel: null },
      });
    const { result, rerender, emit, onReconcile } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 1, "Hello ")));
    rerender({ threadId: "thr-2" });
    await act(async () => rerender({ threadId: "thr-1" }));
    expect(resumeStream).toHaveBeenCalledTimes(1);
    expect(result.current.isStreaming).toBe(true);
    // A frame that arrives meanwhile does not hide the ones missed before it.
    act(() => emit(delta("turn-1", 4, "!")));

    await act(async () => { await vi.runOnlyPendingTimersAsync(); });
    expect(resumeStream.mock.calls).toEqual([["thr-1", 1], ["thr-1", 1]]);
    expect(result.current.isStreaming).toBe(false);
    expect(onReconcile).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("stops asking once the turn ends live", async () => {
    vi.useFakeTimers();
    const resumeStream = vi.fn<SupervisorChatClient["resumeStream"]>(async () => ({
      ok: false,
      error: { code: "INTERNAL", message: "busy", status: 503, holderMachineId: null, holderLabel: null },
    }));
    const { emit, reconnect } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 1, "Hello ")));
    await reconnect();
    act(() => emit(reply));
    await act(async () => { await vi.runOnlyPendingTimersAsync(); });
    expect(resumeStream).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("replays a new turn whole when the thread was left before its replay arrived", async () => {
    const all = [delta("turn-2", 1, "one "), delta("turn-2", 2, "two")];
    const resumeStream = vi
      .fn<SupervisorChatClient["resumeStream"]>(async () => snapshot("streaming", "turn-2", all))
      .mockResolvedValueOnce(snapshot("streaming", "turn-2", all.slice(1)))
      .mockImplementationOnce(() => new Promise(() => undefined));
    const { result, rerender, emit, reconnect } = mountResumable(resumeStream);
    act(() => emit(delta("turn-1", 1, "old")));
    await reconnect();
    expect(resumeStream).toHaveBeenCalledTimes(2);

    rerender({ threadId: "thr-2" });
    await act(async () => rerender({ threadId: "thr-1" }));
    expect(resumeStream).toHaveBeenLastCalledWith("thr-1", undefined);
    expect(result.current.streamingText).toBe("one two");
  });

  it("drops the held reply when Stop answers that nothing runs", async () => {
    const { client, emit } = makeMockClient({
      cancelTurn: vi.fn(async () => ({ ok: true as const, value: { cancelled: false, status: "not_running" as const } })),
    });
    const onReconcile = vi.fn();
    const { result } = renderHook(() =>
      useStreamingTurn({ client, supervisorId: "sup-1", threadId: "thr-1", onReconcile }),
    );
    act(() => emit(delta("turn-1", 1, "Hello ")));
    await act(async () => { await result.current.cancelTurn(); });
    expect(result.current.isStreaming).toBe(false);
    expect(result.current.isStopping).toBe(false);
    expect(onReconcile).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["reply", reply],
    ["cancel", {
      kind: "turnCancelled", threadId: "thr-1", turnId: "user-1", assistantTurnId: "turn-1",
      requestId: "req-turn-1", createdAt: "2026-12-25T00:00:00Z",
    }],
    ["error", {
      kind: "turnError", threadId: "thr-1", turnId: "user-1", requestId: "req-turn-1", error: "boom",
      createdAt: "2026-12-25T00:00:00Z",
    }],
  ] satisfies readonly (readonly [string, ChatEvent])[])(
    "keeps the next turn when the previous turn's %s arrives late",
    (_name, terminal) => {
      const { client, emit } = makeMockClient();
      const onReconcile = vi.fn();
      const { result } = renderHook(() =>
        useStreamingTurn({ client, supervisorId: "sup-1", threadId: "thr-1", onReconcile }),
      );
      act(() => {
        emit(delta("turn-1", 1, "old"));
        emit(delta("turn-2", 1, "one "));
        emit(terminal);
      });
      expect(result.current.streamingText).toBe("one ");
      expect(result.current.lastError).toBeNull();
      expect(onReconcile).toHaveBeenCalledTimes(1);
      act(() => emit(delta("turn-2", 2, "two")));
      expect(result.current.streamingText).toBe("one two");
    },
  );

  it("keeps a turn that only started thinking when a question is shown again", () => {
    const { client, emit } = makeMockClient();
    const onReconcile = vi.fn();
    const { result } = renderHook(() =>
      useStreamingTurn({ client, supervisorId: "sup-1", threadId: "thr-1", onReconcile }),
    );
    act(() => {
      emit({ kind: "activityChanged", threadId: "thr-1", turnId: "turn-2", state: "thinking" });
      emit({
        kind: "turnAssistant", threadId: "thr-1", turnId: "post-1", requestId: "post-1",
        content: "Which project?", createdAt: "2026-12-25T00:00:00Z",
      });
    });
    expect(result.current.activityState).toBe("thinking");
    expect(result.current.isStreaming).toBe(true);
    expect(onReconcile).toHaveBeenCalledTimes(1);
    act(() => emit(delta("turn-2", 1, "one")));
    expect(result.current.streamingText).toBe("one");
  });

  it("does not take a turn that only started thinking for the one that failed", () => {
    const { client, emit } = makeMockClient();
    const { result } = renderHook(() => useStreamingTurn({ client, supervisorId: "sup-1", threadId: "thr-1" }));
    act(() => {
      emit(delta("turn-1", 1, "old"));
      emit({ kind: "activityChanged", threadId: "thr-1", turnId: "turn-2", state: "thinking" });
      emit({
        kind: "turnError", threadId: "thr-1", turnId: "user-1", requestId: "req-turn-1", error: "boom",
        createdAt: "2026-12-25T00:00:00Z",
      });
      emit(delta("turn-2", 1, "one"));
    });
    expect(result.current.streamingText).toBe("one");
  });
});
