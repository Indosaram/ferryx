import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import type { CancelTurnResult, ChatEvent, ChatResult } from "../../lib/supervisorChatTypes";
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
});
