import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useAutoSync } from "../useAutoSync";

const mockListeners = new Map<string, Function>();

vi.mock("../../events", () => ({
  listen: vi.fn((event: string, handler: Function) => {
    mockListeners.set(event, handler);
    const unlisten = vi.fn(() => { mockListeners.delete(event); });
    return Promise.resolve(unlisten);
  }),
}));

describe("useAutoSync", () => {
  beforeEach(() => {
    mockListeners.clear();
    vi.clearAllMocks();
  });

  it("registers event listeners for provided callbacks", async () => {
    const onNewEmails = vi.fn();
    const onSyncStarted = vi.fn();
    const onSyncCompleted = vi.fn();
    const onSyncError = vi.fn();

    const { listen } = await import("../../events");

    renderHook(() =>
      useAutoSync({
        onNewEmails,
        onSyncStarted,
        onSyncCompleted,
        onSyncError,
      })
    );

    await act(async () => {
      await Promise.resolve();
    });

    expect(listen).toHaveBeenCalledWith("new-emails", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("sync-started", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("sync-completed", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("sync-error", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("snooze-triggered", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("reminder-triggered", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("send-later-sent", expect.any(Function));
    expect(listen).toHaveBeenCalledWith("send-later-failed", expect.any(Function));
    expect(listen).not.toHaveBeenCalledWith("idle:new-mail", expect.any(Function));
    expect(listen).toHaveBeenCalledTimes(14);
  });

  it("only registers listeners for provided callbacks", async () => {
    const onNewEmails = vi.fn();

    const { listen } = await import("../../events");

    renderHook(() =>
      useAutoSync({
        onNewEmails,
      })
    );

    await act(async () => {
      await Promise.resolve();
    });

    expect(listen).toHaveBeenCalledWith("new-emails", expect.any(Function));
    expect(listen).toHaveBeenCalledTimes(11);
  });

  it("calls onNewEmails when event fires", async () => {
    const onNewEmails = vi.fn();

    renderHook(() =>
      useAutoSync({
        onNewEmails,
      })
    );

    await act(async () => {
      await Promise.resolve();
    });

    const handler = mockListeners.get("new-emails");
    expect(handler).toBeDefined();
    act(() => {
      handler!({ payload: { account_id: "account-123", message_ids: ["<msg1@test>"] } });
    });

    expect(onNewEmails).toHaveBeenCalledTimes(1);
    expect(onNewEmails).toHaveBeenCalledWith("account-123", ["<msg1@test>"]);
  });

  it("calls onSyncError with sync error event payload", async () => {
    const onSyncError = vi.fn();

    renderHook(() =>
      useAutoSync({
        onSyncError,
      })
    );

    await act(async () => {
      await Promise.resolve();
    });

    const handler = mockListeners.get("sync-error");
    expect(handler).toBeDefined();
    act(() => {
      handler!({
        payload: {
          account_id: "account-123",
          error: "connection failed",
          error_type: "network",
        },
      });
    });

    expect(onSyncError).toHaveBeenCalledWith({
      account_id: "account-123",
      error: "connection failed",
      error_type: "network",
    });
  });

  it("delivers scheduler, agent-send and dead-lettered mutation events to their handlers", async () => {
    const onSendLaterUncertain = vi.fn();
    const onAgentSendEvent = vi.fn();
    const onMutationFailed = vi.fn();
    const onSyncStarted = vi.fn();

    renderHook(() => useAutoSync({ onSendLaterUncertain, onAgentSendEvent, onMutationFailed, onSyncStarted }));
    await act(async () => {
      await Promise.resolve();
    });

    act(() => {
      mockListeners.get("send-later-uncertain")!({ payload: { id: "s1", error: "timeout" } });
      mockListeners.get("agent-send-queued")!({ payload: { id: "q1", error: "" } });
      mockListeners.get("mutation-failed")!({ payload: { account_id: "a", email_ids: ["e1"], op: "move", error: "gone" } });
      mockListeners.get("sync-started")!({ payload: { account_id: "a" } });
    });

    expect(onSendLaterUncertain).toHaveBeenCalledWith({ id: "s1", error: "timeout" });
    expect(onAgentSendEvent).toHaveBeenCalledWith("queued", { id: "q1", error: "" });
    expect(onMutationFailed).toHaveBeenCalledWith({ account_id: "a", email_ids: ["e1"], op: "move", error: "gone" });
    expect(onSyncStarted).toHaveBeenCalledWith("a");
  });

  it("cleanup unlistens all listeners on unmount", async () => {
    const onNewEmails = vi.fn();
    const onSyncStarted = vi.fn();
    const onSyncCompleted = vi.fn();
    const onSyncError = vi.fn();

    const { listen } = await import("../../events");

    const { unmount } = renderHook(() =>
      useAutoSync({
        onNewEmails,
        onSyncStarted,
        onSyncCompleted,
        onSyncError,
      })
    );

    await act(async () => {
      await Promise.resolve();
    });

    const listenMock = vi.mocked(listen);
    const unlistenFns: Array<() => void> = [];
    for (const result of listenMock.mock.results) {
      if (result.type === "return") {
        unlistenFns.push(await result.value);
      }
    }

    unmount();

    for (const unlisten of unlistenFns) {
      expect(unlisten).toHaveBeenCalledTimes(1);
    }
  });

  it("subscribes listeners in parallel, isolates failures, and cleans up mid-flight unmounts", async () => {
    const { listen } = await import("../../events");
    const pending: Array<{ event: string; resolve: (fn: () => void) => void; unlisten: ReturnType<typeof vi.fn<() => void>> }> = [];

    vi.mocked(listen).mockImplementation((event: string) => {
      if (event === "send-later-sent") {
        return Promise.reject(new Error("transient listen error"));
      }
      const unlisten = vi.fn<() => void>();
      return new Promise<() => void>((resolve) => {
        pending.push({ event, resolve, unlisten });
      });
    });

    const { unmount } = renderHook(() =>
      useAutoSync({
        onNewEmails: vi.fn(),
        onSyncStarted: vi.fn(),
        onSyncCompleted: vi.fn(),
        onSyncError: vi.fn(),
      }),
    );

    // All 14 listen() calls are initiated concurrently before any single promise resolves (1 rejected + 13 pending)
    expect(listen).toHaveBeenCalledTimes(14);
    expect(pending).toHaveLength(13);

    // Unmount while all subscriptions are still in flight
    unmount();

    for (const item of pending) {
      item.resolve(item.unlisten);
    }
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Every resolved listener must be immediately unlistened with zero leaks
    for (const item of pending) {
      expect(item.unlisten).toHaveBeenCalledTimes(1);
    }
  });
});
