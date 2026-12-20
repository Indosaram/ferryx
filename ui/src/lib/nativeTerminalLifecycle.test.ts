import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./switchDebug", () => ({ switchDebug: vi.fn() }));

const eventMock = vi.hoisted(() => ({
  listen: vi.fn(),
  unlisten: vi.fn(),
  handler: undefined as ((event: { payload: unknown }) => void) | undefined,
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: (...args: unknown[]) => eventMock.listen(...args),
}));
vi.mock("./windowIdentity", () => ({ currentWindowLabel: () => "main" }));

import {
  attachNativeTerminalLifecycle,
  reattachNativeTerminalLifecycle,
  detachNativeTerminalLifecycle,
  presentNativeTerminalLifecycle,
  emitNativeTerminalPresentation,
  settleNativeTerminalExit,
  resetNativeTerminalLifecycleForTest,
  registerDurableNativeBinding,
  getDurableNativeBinding,
  nativeBindingRemainingMs,
  nativeBindingStartupExpired,
  subscribeNativeTerminalPresentation,
  subscribeNativeTerminalHibernation,
  handleNativeTerminalHibernated,
  type NativeTerminalHibernatedPayload,
  type NativeTerminalPresentationReceipt,
  type NativeTerminalPresentationSubscription,
} from "./nativeTerminalLifecycle";
import type { PaneAttachTuple } from "./types";

function deferred() {
  let resolve = () => {};
  let reject = (_error: Error) => {};
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("nativeTerminalLifecycle presentation budget", () => {
  const tuple: PaneAttachTuple = {
    backendSessionId: "back", incarnation: "life", daemonEpoch: "8",
    frontendSessionId: "front", paneIdentity: "pane", bindingKey: "binding", attemptGeneration: 3,
  };
  let nowMs = 0;

  beforeEach(() => {
    resetNativeTerminalLifecycleForTest();
    nowMs = 0;
    vi.spyOn(performance, "now").mockImplementation(() => nowMs);
  });
  afterEach(() => { vi.restoreAllMocks(); });

  it("gives post-ready geometry its operation cap after the startup deadline", () => {
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    nowMs = 14_000;
    expect(nativeBindingRemainingMs("back", 2_000)).toBe(1_000);
    let budgetAtPresentation = 0;
    subscribeNativeTerminalPresentation(tuple, () => {
      budgetAtPresentation = nativeBindingRemainingMs("back", 2_000);
    });

    emitNativeTerminalPresentation(tuple);
    nowMs = 16_000;

    expect(budgetAtPresentation).toBe(2_000);
    expect(nativeBindingRemainingMs("back", 2_000)).toBe(2_000);
    nowMs = 60_000;
    expect(nativeBindingRemainingMs("back", 500)).toBe(500);
    expect(nativeBindingRemainingMs("missing", 2_000)).toBe(0);
  });

  it("cancels retries only for a matching current exit incarnation", () => {
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    expect(settleNativeTerminalExit(tuple.frontendSessionId, { ...tuple, incarnation: "old-life" })).toBe(false);
    expect(getDurableNativeBinding(tuple.backendSessionId)).toEqual(tuple);
    expect(settleNativeTerminalExit(tuple.frontendSessionId, tuple)).toBe(true);
    // A duplicate receipt for the settled incarnation is idempotent, not an unknown session.
    expect(settleNativeTerminalExit(tuple.frontendSessionId, tuple)).toBe(true);
    expect(getDurableNativeBinding(tuple.backendSessionId)).toBeUndefined();
    expect(settleNativeTerminalExit(tuple.frontendSessionId, { ...tuple, attemptGeneration: 4 })).toBe(false);
    expect(attachNativeTerminalLifecycle(tuple.backendSessionId, async () => {})).resolves.toBeUndefined();
  });

  it("does not refresh an expired unready attempt or accept its late receipt", () => {
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    nowMs = 15_000;
    presentNativeTerminalLifecycle("back");
    expect(nativeBindingStartupExpired("back")).toBe(true);
    expect(registerDurableNativeBinding(tuple)).toBe(true);

    emitNativeTerminalPresentation(tuple);

    expect(nativeBindingStartupExpired("back")).toBe(true);
  });

  it("never sends a zero budget once the startup deadline has expired", () => {
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    nowMs = 15_000;

    expect(nativeBindingStartupExpired("back")).toBe(true);
    expect(nativeBindingRemainingMs("back", 2_000)).toBe(2_000);
    expect(nativeBindingRemainingMs("back", 4_000)).toBe(4_000);
  });

  it("does not complete startup for a receipt mismatching any tuple field", () => {
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    nowMs = 14_000;
    const stale: NativeTerminalPresentationReceipt[] = [
      { ...tuple, backendSessionId: "other" }, { ...tuple, incarnation: "other" },
      { ...tuple, daemonEpoch: "7" }, { ...tuple, frontendSessionId: "other" },
      { ...tuple, paneIdentity: "other" }, { ...tuple, bindingKey: "other" },
      { ...tuple, attemptGeneration: 2 },
    ];

    for (const receipt of stale) {
      emitNativeTerminalPresentation(receipt);
      expect(nativeBindingRemainingMs("back", 2_000)).toBe(1_000);
    }
    nowMs = 15_000;
    expect(nativeBindingStartupExpired("back")).toBe(true);
  });

  it("starts a new generation deadline without inheriting ready state", () => {
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    emitNativeTerminalPresentation(tuple);
    nowMs = 20_000;
    const retry = { ...tuple, attemptGeneration: 4 };

    expect(registerDurableNativeBinding(retry)).toBe(true);
    nowMs = 34_000;
    emitNativeTerminalPresentation(tuple);

    expect(nativeBindingRemainingMs("back", 2_000)).toBe(1_000);
    nowMs = 35_000;
    expect(nativeBindingStartupExpired("back")).toBe(true);
    nowMs = 36_000;
    const next = { ...tuple, attemptGeneration: 5 };
    expect(registerDurableNativeBinding(next)).toBe(true);
    expect(nativeBindingRemainingMs("back", 2_000)).toBe(2_000);
    nowMs = 50_000;
    emitNativeTerminalPresentation(next);
    nowMs = 52_000;
    expect(nativeBindingRemainingMs("back", 2_000)).toBe(2_000);
  });
});

describe("nativeTerminalLifecycle sibling pane ownership", () => {
  beforeEach(resetNativeTerminalLifecycleForTest);

  it("rejects stale tuple ownership and lets a bumped retry supersede it", () => {
    const tuple: PaneAttachTuple = {
      backendSessionId: "back", incarnation: "life", daemonEpoch: "8",
      frontendSessionId: "front", paneIdentity: "pane", bindingKey: "binding", attemptGeneration: 3,
    };
    expect(registerDurableNativeBinding(tuple)).toBe(true);
    const stale: PaneAttachTuple[] = [
      { ...tuple, incarnation: "other" }, { ...tuple, daemonEpoch: "7" },
      { ...tuple, frontendSessionId: "other" }, { ...tuple, paneIdentity: "other" },
      { ...tuple, bindingKey: "other" }, { ...tuple, attemptGeneration: 2 },
    ];
    for (const candidate of stale) {
      expect(registerDurableNativeBinding(candidate)).toBe(false);
      expect(getDurableNativeBinding("back")).toEqual(tuple);
    }
    const retry = { ...tuple, attemptGeneration: 4 };
    expect(registerDurableNativeBinding(retry)).toBe(true);
    expect(registerDurableNativeBinding(tuple)).toBe(false);
    expect(getDurableNativeBinding("back")).toEqual(retry);
  });

  it("replaces an authoritative binding only while its persisted predecessor is current", () => {
    const previous: PaneAttachTuple = { backendSessionId: "back", incarnation: "life", daemonEpoch: "8",
      frontendSessionId: "front", paneIdentity: "pane", bindingKey: "old", attemptGeneration: 3 };
    expect(registerDurableNativeBinding(previous)).toBe(true);
    const next = { ...previous, daemonEpoch: "9", bindingKey: "new", attemptGeneration: 4 };
    expect(registerDurableNativeBinding(next)).toBe(false);
    expect(registerDurableNativeBinding(next, performance.now(), previous)).toBe(true);
    expect(getDurableNativeBinding("back")).toEqual(next);
    expect(registerDurableNativeBinding({ ...previous, attemptGeneration: 5 }, performance.now(), previous)).toBe(false);
    expect(getDurableNativeBinding("back")).toEqual(next);
  });

  it("requires every supplied attach tuple field before becoming ready", () => {
    const tuple: NativeTerminalPresentationReceipt = {
      backendSessionId: "back", incarnation: "life", daemonEpoch: "8",
      frontendSessionId: "front", paneIdentity: "pane", bindingKey: "binding", attemptGeneration: 3,
    };
    let ready = false;
    subscribeNativeTerminalPresentation(tuple, () => { ready = true; });
    const stale = [
      { ...tuple, backendSessionId: "other" }, { ...tuple, incarnation: "other" },
      { ...tuple, daemonEpoch: "7" }, { ...tuple, frontendSessionId: "other" },
      { ...tuple, paneIdentity: "other" }, { ...tuple, bindingKey: "other" },
      { ...tuple, attemptGeneration: 2 },
    ];
    for (const receipt of stale) emitNativeTerminalPresentation(receipt);
    expect(ready).toBe(false);
    emitNativeTerminalPresentation(tuple);
    expect(ready).toBe(true);
  });

  it("listener mutation does not deliver an EOF receipt to newly added owners", () => {
    const receipt: NativeTerminalPresentationReceipt = {
      frontendSessionId: "front", paneIdentity: "pane", backendSessionId: "back",
      bindingKey: "binding", attemptGeneration: 1,
    };
    const seen: string[] = [];
    let remove = () => {};
    subscribeNativeTerminalPresentation({}, () => {
      seen.push("first"); remove();
      subscribeNativeTerminalPresentation({}, () => seen.push("new"));
    });
    remove = subscribeNativeTerminalPresentation({}, () => seen.push("removed"));
    emitNativeTerminalPresentation(receipt);
    expect(seen).toEqual(["first"]);
  });

  it("waits for native readiness when a pending attachment is reused", async () => {
    const native = deferred();
    const attach = attachNativeTerminalLifecycle("pending", () => native.promise);
    const detach = detachNativeTerminalLifecycle("pending", async () => undefined);
    const duplicate = vi.fn(async () => undefined);
    let ready = false;
    const reused = attachNativeTerminalLifecycle("pending", duplicate).then(() => { ready = true; });

    // Deliver the reaction of an incorrectly already-resolved reuse promise.
    await Promise.resolve();
    const premature = ready;
    native.resolve();
    await Promise.all([attach, reused]);

    expect(premature).toBe(false);
    expect(ready).toBe(true);
    expect(duplicate).not.toHaveBeenCalled();
    expect(await detach).toBe(false);
  });

  it("propagates the original attachment failure to its replacement owner", async () => {
    const native = deferred();
    const error = new Error("native attach failed");
    const attach = attachNativeTerminalLifecycle("failed", () => native.promise);
    const reused = attachNativeTerminalLifecycle("failed", async () => undefined);
    const results = Promise.allSettled([attach, reused]);

    native.reject(error);

    expect(await results).toEqual([
      { status: "rejected", reason: error },
      { status: "rejected", reason: error },
    ]);
    const retry = vi.fn(async () => undefined);
    await attachNativeTerminalLifecycle("failed", retry);
    expect(retry).toHaveBeenCalledOnce();
  });

  it("reattaches after a detach that has already started", async () => {
    await attachNativeTerminalLifecycle("detaching", async () => undefined);
    const started = deferred();
    const release = deferred();
    const detach = detachNativeTerminalLifecycle("detaching", async () => {
      started.resolve();
      await release.promise;
    });
    await started.promise;
    const operation = vi.fn(async () => undefined);

    const attach = attachNativeTerminalLifecycle("detaching", operation);
    release.resolve();
    await Promise.all([detach, attach]);

    expect(operation).toHaveBeenCalledOnce();
  });

  it("keeps a sibling split pane attached when both panes remount in one turn", async () => {
    // The recorded blank-right-pane failure: React replays both panes'
    // effects in a single commit, so each queues a detach and re-attaches.
    // The left pane's re-attach must not adopt the right pane's pending
    // detachment as an outgoing surface it replaces, or presenting the left
    // pane tears the right pane's live surface down.
    const detached: string[] = [];
    await attachNativeTerminalLifecycle("pane-left", async () => undefined);
    presentNativeTerminalLifecycle("pane-left");
    await attachNativeTerminalLifecycle("pane-right", async () => undefined);
    presentNativeTerminalLifecycle("pane-right");

    const leftDetach = detachNativeTerminalLifecycle("pane-left", async () => {
      detached.push("pane-left");
    });
    const rightDetach = detachNativeTerminalLifecycle("pane-right", async () => {
      detached.push("pane-right");
    });
    void attachNativeTerminalLifecycle("pane-left", async () => undefined);
    void attachNativeTerminalLifecycle("pane-right", async () => undefined);

    presentNativeTerminalLifecycle("pane-left");
    presentNativeTerminalLifecycle("pane-right");
    await Promise.all([leftDetach, rightDetach]);

    expect(detached).toEqual([]);
  });

  it("cancels a detachment already parked under a replacement when its pane returns", async () => {
    // A genuine replacement parks the outgoing surface's detachment until the
    // incoming one presents. If that outgoing pane comes back before the
    // release, the parked teardown must be cancelled -- it is no longer
    // outgoing, and firing it would blank the pane that just re-attached.
    const detached: string[] = [];
    await attachNativeTerminalLifecycle("pane-outgoing", async () => undefined);
    presentNativeTerminalLifecycle("pane-outgoing");

    const outgoingDetach = detachNativeTerminalLifecycle("pane-outgoing", async () => {
      detached.push("pane-outgoing");
    });
    // Incoming surface takes over the compositor, parking the detachment.
    void attachNativeTerminalLifecycle("pane-incoming", async () => undefined);
    // The outgoing pane returns before the incoming one presents.
    void attachNativeTerminalLifecycle("pane-outgoing", async () => undefined);
    presentNativeTerminalLifecycle("pane-incoming");
    await outgoingDetach;

    expect(detached).toEqual([]);
  });

  it("still detaches a surface that unmounts without returning", async () => {
    // The guards above must not strand real teardowns: a pane that unmounts
    // and does not re-attach has to release its compositor surface.
    const detached: string[] = [];
    await attachNativeTerminalLifecycle("pane-gone", async () => undefined);
    presentNativeTerminalLifecycle("pane-gone");

    await detachNativeTerminalLifecycle("pane-gone", async () => {
      detached.push("pane-gone");
    });
    expect(detached).toEqual(["pane-gone"]);
  });

  it("releases detachments parked under an attach that bails out without presenting", async () => {
    const detached: string[] = [];
    await attachNativeTerminalLifecycle("pane-outgoing", async () => undefined);
    presentNativeTerminalLifecycle("pane-outgoing");
    const outgoingDetach = detachNativeTerminalLifecycle("pane-outgoing", async () => {
      detached.push("pane-outgoing");
    });
    // The incoming attach parks the outgoing detach, then finds its owner gone.
    await attachNativeTerminalLifecycle("pane-incoming", async () => false);
    await expect(outgoingDetach).resolves.toBe(true);
    expect(detached).toEqual(["pane-outgoing"]);
  });

  it("runs a real attach after a reused pending operation completes as a no-op", async () => {
    const held = deferred();
    const noop = attachNativeTerminalLifecycle("noop", async () => { await held.promise; return false; });
    const reused = attachNativeTerminalLifecycle("noop", async () => undefined);
    expect(reused).toBe(noop);

    held.resolve();
    await reused;
    const real = vi.fn(async () => undefined);
    await attachNativeTerminalLifecycle("noop", real);

    expect(real).toHaveBeenCalledOnce();
  });

  it("preserves replacement readiness and presentation waiters after a stale no-op", async () => {
    await attachNativeTerminalLifecycle("outgoing", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("outgoing", detached);
    const oldHeld = deferred();
    const old = attachNativeTerminalLifecycle("replacement", async () => { await oldHeld.promise; return false; });
    const replacementStarted = deferred();
    const replacementHeld = deferred();
    const replacement = reattachNativeTerminalLifecycle("replacement", async () => {
      replacementStarted.resolve();
      await replacementHeld.promise;
    });

    oldHeld.resolve();
    await old;
    await replacementStarted.promise;
    const duplicate = vi.fn(async () => undefined);
    expect(attachNativeTerminalLifecycle("replacement", duplicate)).toBe(replacement);
    expect(detached).not.toHaveBeenCalled();
    replacementHeld.resolve();
    await replacement;
    expect(detached).not.toHaveBeenCalled();
    presentNativeTerminalLifecycle("replacement");
    expect(await detachment).toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(duplicate).not.toHaveBeenCalled();
    await attachNativeTerminalLifecycle("replacement", duplicate);
    expect(duplicate).not.toHaveBeenCalled();
  });

  it("settles a pending detach that a newer detach of the same session replaces", async () => {
    await attachNativeTerminalLifecycle("pane-twice", async () => undefined);
    presentNativeTerminalLifecycle("pane-twice");
    const first = detachNativeTerminalLifecycle("pane-twice", async () => undefined);
    const second = detachNativeTerminalLifecycle("pane-twice", async () => undefined);
    await expect(first).resolves.toBe(false);
    await expect(second).resolves.toBe(true);
  });

  it("skips slow detach queued in lifecycle queue when session re-attaches before detach runs", async () => {
    const detached: string[] = [];
    let resolveSlowAttach: (() => void) | undefined;
    const slowAttach = new Promise<void>((resolve) => {
      resolveSlowAttach = resolve;
    });

    // Fresh attach in flight
    const initialAttach = attachNativeTerminalLifecycle("pane-slow", async () => {
      await slowAttach;
    });

    // Pane unmounts: queues detach
    const queuedDetach = detachNativeTerminalLifecycle("pane-slow", async () => {
      detached.push("pane-slow");
    });

    // Let microtask queue execute detachment into lifecycle tail
    await Promise.resolve();

    // Pane remounts: attaches again (reused / bumped generation)
    void attachNativeTerminalLifecycle("pane-slow", async () => undefined);

    // Initial attach now finishes
    resolveSlowAttach?.();
    await Promise.all([initialAttach, queuedDetach]);

    // Detach operation must have been skipped because generation changed
    expect(detached).toEqual([]);
  });

  it("delivers matched presentation receipts and respects reset", () => {
    const received: NativeTerminalPresentationReceipt[] = [];
    subscribeNativeTerminalPresentation(
      { paneIdentity: "pane-1", attemptGeneration: 2 },
      (receipt) => { received.push(receipt); },
    );

    const nonMatching: NativeTerminalPresentationReceipt = {
      frontendSessionId: "fs-1",
      paneIdentity: "pane-2",
      backendSessionId: "bs-1",
      bindingKey: "bk-1",
      attemptGeneration: 2,
    };
    expect(emitNativeTerminalPresentation(nonMatching)).toBe(0);
    expect(received).toHaveLength(0);

    const matching: NativeTerminalPresentationReceipt = {
      frontendSessionId: "fs-1",
      paneIdentity: "pane-1",
      backendSessionId: "bs-1",
      bindingKey: "bk-1",
      attemptGeneration: 2,
    };
    expect(emitNativeTerminalPresentation(matching)).toBe(1);
    expect(received).toEqual([matching]);

    resetNativeTerminalLifecycleForTest();
    expect(emitNativeTerminalPresentation(matching)).toBe(0);
    expect(received).toHaveLength(1);
  });
});

describe("nativeTerminalLifecycle held detachment safety", () => {
  const replacementTuple: PaneAttachTuple = {
    backendSessionId: "session-b", incarnation: "life-b", daemonEpoch: "8",
    frontendSessionId: "front-b", paneIdentity: "pane-b", bindingKey: "bind-1", attemptGeneration: 1,
  };

  beforeEach(() => {
    resetNativeTerminalLifecycleForTest();
    vi.useFakeTimers();
  });

  afterEach(() => {
    resetNativeTerminalLifecycleForTest();
    vi.useRealTimers();
  });

  it("releases an unbound replacement waiter when the replacement presents its registered binding", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-a", detached);
    await attachNativeTerminalLifecycle("session-b", async () => undefined, null);
    expect(detached).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(1);

    expect(registerDurableNativeBinding(replacementTuple)).toBe(true);
    presentNativeTerminalLifecycle("session-b", "bind-1");

    await expect(detachment).resolves.toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("keeps a bound waiter parked until its matching binding presents", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-a", detached);
    await attachNativeTerminalLifecycle("session-b", async () => undefined, "bind-1");

    presentNativeTerminalLifecycle("session-b", "stale-binding");
    expect(detached).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(1);
    presentNativeTerminalLifecycle("session-b", "bind-1");

    await expect(detachment).resolves.toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("detaches after the safety deadline when the replacement never presents", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-a", detached);
    await attachNativeTerminalLifecycle("session-b", async () => undefined);

    await vi.advanceTimersByTimeAsync(1_999);
    expect(detached).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);

    await expect(detachment).resolves.toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
    presentNativeTerminalLifecycle("session-b");
    expect(detached).toHaveBeenCalledOnce();
  });

  it("keeps inherited waiters bounded by their original safety deadline", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detachedA = vi.fn(async () => undefined);
    const detachmentA = detachNativeTerminalLifecycle("session-a", detachedA);
    await attachNativeTerminalLifecycle("session-b", async () => undefined);
    await vi.advanceTimersByTimeAsync(1_000);
    const detachedB = vi.fn(async () => undefined);
    const detachmentB = detachNativeTerminalLifecycle("session-b", detachedB);
    await attachNativeTerminalLifecycle("session-c", async () => undefined, "bind-c");

    await vi.advanceTimersByTimeAsync(1_000);
    await expect(detachmentA).resolves.toBe(true);
    expect(detachedA).toHaveBeenCalledOnce();
    expect(detachedB).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(1);
    presentNativeTerminalLifecycle("session-c", "bind-c");
    await expect(detachmentB).resolves.toBe(true);
    expect(detachedB).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("releases the outgoing surface immediately when its replacement exits", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-a", detached);
    expect(registerDurableNativeBinding(replacementTuple)).toBe(true);
    await attachNativeTerminalLifecycle("session-b", async () => undefined, "bind-1");
    expect(detached).not.toHaveBeenCalled();

    expect(settleNativeTerminalExit("front-b", { ...replacementTuple, incarnation: "stale" })).toBe(false);
    expect(detached).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(1);
    expect(settleNativeTerminalExit("front-b", replacementTuple)).toBe(true);

    await expect(detachment).resolves.toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(getDurableNativeBinding("session-b")).toBeUndefined();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("keeps a repeated exit for the settled incarnation idempotent and releases its waiters once", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-a", detached);
    expect(registerDurableNativeBinding(replacementTuple)).toBe(true);
    await attachNativeTerminalLifecycle("session-b", async () => undefined, "bind-1");
    expect(detached).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(1);

    // The exit receipt can arrive twice (lifecycle event plus a recovery probe).
    // Both must report settled so neither caller retries a dead session.
    expect(settleNativeTerminalExit("front-b", replacementTuple)).toBe(true);
    await expect(detachment).resolves.toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
    expect(settleNativeTerminalExit("front-b", replacementTuple)).toBe(true);
    expect(detached).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);

    // A stale tuple is still refused after the exit settled.
    expect(settleNativeTerminalExit("front-b", { ...replacementTuple, incarnation: "stale" })).toBe(false);
    expect(settleNativeTerminalExit("front-b", { ...replacementTuple, attemptGeneration: 2 })).toBe(false);
    expect(settleNativeTerminalExit("front-other", replacementTuple)).toBe(false);

    // A new binding for the backend is a fresh incarnation to settle again.
    expect(registerDurableNativeBinding({ ...replacementTuple, attemptGeneration: 2 })).toBe(true);
    expect(settleNativeTerminalExit("front-b", replacementTuple)).toBe(false);
    expect(settleNativeTerminalExit("front-b", { ...replacementTuple, attemptGeneration: 2 })).toBe(true);
  });

  it("clears the safety timer when the outgoing pane returns", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-a", detached);
    await attachNativeTerminalLifecycle("session-b", async () => undefined);

    await attachNativeTerminalLifecycle("session-a", async () => undefined);

    await expect(detachment).resolves.toBe(false);
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(detached).not.toHaveBeenCalled();
  });

  it("clears the safety timer when the held outgoing session exits", async () => {
    expect(registerDurableNativeBinding(replacementTuple)).toBe(true);
    await attachNativeTerminalLifecycle("session-b", async () => undefined);
    const detached = vi.fn(async () => undefined);
    const detachment = detachNativeTerminalLifecycle("session-b", detached);
    await attachNativeTerminalLifecycle("session-c", async () => undefined);

    expect(settleNativeTerminalExit("front-b", replacementTuple)).toBe(true);

    await expect(detachment).resolves.toBe(false);
    expect(detached).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("clears held safety timers on test reset", async () => {
    await attachNativeTerminalLifecycle("session-a", async () => undefined);
    const detached = vi.fn(async () => undefined);
    void detachNativeTerminalLifecycle("session-a", detached);
    await attachNativeTerminalLifecycle("session-b", async () => undefined);
    expect(vi.getTimerCount()).toBe(1);

    resetNativeTerminalLifecycleForTest();

    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(detached).not.toHaveBeenCalled();
  });
});

describe("nativeTerminalLifecycle positive presentation subscriptions", () => {
  const receipt: NativeTerminalPresentationReceipt = {
    frontendSessionId: "fs-1",
    paneIdentity: "pane-1",
    backendSessionId: "backend-1",
    bindingKey: "backend-1::0:",
    attemptGeneration: 2,
  };

  beforeEach(() => {
    resetNativeTerminalLifecycleForTest();
  });

  afterEach(resetNativeTerminalLifecycleForTest);

  it("delivers only to a full exact subscription, rejecting one-field mismatches", () => {
    const fullSubscription: NativeTerminalPresentationSubscription = {
      frontendSessionId: "fs-1",
      paneIdentity: "pane-1",
      backendSessionId: "backend-1",
      bindingKey: "backend-1::0:",
      attemptGeneration: 2,
    };
    // One table-driven probe per payload field: each differs from `receipt`
    // in exactly that field, so the full subscription must reject all of them.
    const mismatches: NativeTerminalPresentationSubscription[] = [
      { frontendSessionId: "fs-other" },
      { paneIdentity: "pane-other" },
      { backendSessionId: "backend-other" },
      { bindingKey: "backend-1::1:" },
      { attemptGeneration: 3 },
    ];
    const received: NativeTerminalPresentationReceipt[] = [];
    const unsubscribe = subscribeNativeTerminalPresentation(
      fullSubscription,
      (r) => received.push(r),
    );

    expect(emitNativeTerminalPresentation(receipt)).toBe(1);
    expect(received).toEqual([receipt]);

    for (const mismatch of mismatches) {
      const probe: NativeTerminalPresentationReceipt = {
        frontendSessionId: mismatch.frontendSessionId ?? receipt.frontendSessionId,
        paneIdentity: mismatch.paneIdentity ?? receipt.paneIdentity,
        backendSessionId: mismatch.backendSessionId ?? receipt.backendSessionId,
        bindingKey: mismatch.bindingKey !== undefined ? mismatch.bindingKey : receipt.bindingKey,
        attemptGeneration: mismatch.attemptGeneration ?? receipt.attemptGeneration,
      };
      expect(probe).not.toEqual(receipt);
      expect(emitNativeTerminalPresentation(probe)).toBe(0);
    }
    expect(received).toHaveLength(1);
    unsubscribe();
  });

  it("treats omitted fields as unconstrained and explicit null bindingKey as a literal match", () => {
    const anyFilter: NativeTerminalPresentationReceipt[] = [];
    const nullBinding: NativeTerminalPresentationReceipt[] = [];
    subscribeNativeTerminalPresentation({}, (r) => anyFilter.push(r));
    subscribeNativeTerminalPresentation({ bindingKey: null }, (r) => nullBinding.push(r));

    expect(emitNativeTerminalPresentation(receipt)).toBe(1);
    expect(emitNativeTerminalPresentation({ ...receipt, bindingKey: null })).toBe(2);
    expect(anyFilter).toHaveLength(2);
    expect(nullBinding).toHaveLength(1);
    expect(nullBinding[0]?.bindingKey).toBeNull();
  });

  it("stops delivering after unsubscribe", () => {
    const received: NativeTerminalPresentationReceipt[] = [];
    const unsubscribe = subscribeNativeTerminalPresentation({}, (r) => received.push(r));

    expect(emitNativeTerminalPresentation(receipt)).toBe(1);
    unsubscribe();
    expect(emitNativeTerminalPresentation(receipt)).toBe(0);
    expect(received).toHaveLength(1);
  });

  it("isolates a throwing subscriber from the remaining subscribers", () => {
    const received: NativeTerminalPresentationReceipt[] = [];
    subscribeNativeTerminalPresentation({}, () => {
      throw new Error("boom");
    });
    subscribeNativeTerminalPresentation({}, (r) => received.push(r));

    expect(emitNativeTerminalPresentation(receipt)).toBe(2);
    expect(received).toEqual([receipt]);
  });

  it("keeps generic lifecycle present independent of typed subscribers", async () => {
    const received: NativeTerminalPresentationReceipt[] = [];
    const unsubscribe = subscribeNativeTerminalPresentation({}, (r) => received.push(r));

    await attachNativeTerminalLifecycle("session-a", async () => {});
    const detachA = detachNativeTerminalLifecycle("session-a", async () => {});
    // A fresh attach takes over the outgoing surface's pending detachment and
    // parks it behind the replacement's presentation.
    await attachNativeTerminalLifecycle("session-b", async () => {});
    presentNativeTerminalLifecycle("session-b");

    // The generic present releases the held detach exactly as before...
    await expect(detachA).resolves.toBe(true);
    // ...without ever notifying typed presentation subscribers.
    expect(received).toEqual([]);
    unsubscribe();
  });
});

describe("nativeTerminalLifecycle Tier-2 hibernation", () => {
  const tuple: PaneAttachTuple = {
    backendSessionId: "hib", incarnation: "life-h", daemonEpoch: "8",
    frontendSessionId: "front-h", paneIdentity: "pane-h", bindingKey: "bind-h", attemptGeneration: 2,
  };

  beforeEach(() => {
    resetNativeTerminalLifecycleForTest();
    eventMock.unlisten.mockReset();
    eventMock.listen.mockReset();
    eventMock.handler = undefined;
    eventMock.listen.mockImplementation(async (_event: string, handler: (event: { payload: unknown }) => void) => {
      eventMock.handler = handler;
      return eventMock.unlisten;
    });
  });
  afterEach(() => { resetNativeTerminalLifecycleForTest(); });

  it("invalidates a detached session so the next attach runs, keeping its binding and exit settlement", async () => {
    registerDurableNativeBinding(tuple);
    const notified: NativeTerminalHibernatedPayload[] = [];
    const unsubscribe = subscribeNativeTerminalHibernation("hib", (payload) => notified.push(payload));
    expect(eventMock.listen).toHaveBeenCalledTimes(1);
    expect(eventMock.listen.mock.calls[0]?.[0]).toBe("native_terminal_hibernated");
    expect(eventMock.listen.mock.calls[0]?.[2]).toEqual({ target: "main" });

    const firstAttach = vi.fn(async () => {});
    await attachNativeTerminalLifecycle("hib", firstAttach);
    await expect(detachNativeTerminalLifecycle("hib", async () => {})).resolves.toBe(true);

    const payload = { sessionId: "hib", backendSessionId: "hib" };
    eventMock.handler?.({ payload });
    expect(notified).toEqual([payload]);

    const coldAttach = vi.fn(async () => {});
    await attachNativeTerminalLifecycle("hib", coldAttach);
    expect(firstAttach).toHaveBeenCalledTimes(1);
    expect(coldAttach).toHaveBeenCalledTimes(1);
    expect(getDurableNativeBinding("hib")).toEqual(tuple);
    // Hibernation is not an exit: the binding still settles once, then stays idempotent.
    expect(settleNativeTerminalExit(tuple.frontendSessionId, tuple)).toBe(true);
    expect(settleNativeTerminalExit(tuple.frontendSessionId, tuple)).toBe(true);
    unsubscribe();
  });

  it("ignores a stale hibernation while the session is attached or attaching again", async () => {
    registerDurableNativeBinding(tuple);
    const notified = vi.fn();
    subscribeNativeTerminalHibernation("hib", notified);
    const payload = { sessionId: "hib", backendSessionId: "hib" };

    await attachNativeTerminalLifecycle("hib", async () => {});
    expect(handleNativeTerminalHibernated(payload)).toBe(false);
    // The visible attachment is still the one reused: nothing was torn down.
    const reused = vi.fn(async () => {});
    await attachNativeTerminalLifecycle("hib", reused);
    expect(reused).not.toHaveBeenCalled();

    // Hidden, then shown again before a late event from the hidden period arrives.
    await expect(detachNativeTerminalLifecycle("hib", async () => {})).resolves.toBe(true);
    const reattach = deferred();
    const reattachOp = vi.fn(() => reattach.promise);
    const pending = attachNativeTerminalLifecycle("hib", reattachOp);
    expect(handleNativeTerminalHibernated(payload)).toBe(false);
    reattach.resolve();
    await pending;
    expect(reattachOp).toHaveBeenCalledTimes(1);
    const reusedAgain = vi.fn(async () => {});
    await attachNativeTerminalLifecycle("hib", reusedAgain);
    expect(reusedAgain).not.toHaveBeenCalled();
    expect(notified).not.toHaveBeenCalled();
    expect(getDurableNativeBinding("hib")).toEqual(tuple);
  });

  it("ignores payloads that do not carry both camelCase session IDs", () => {
    const notified = vi.fn();
    subscribeNativeTerminalHibernation("odd", notified);
    for (const payload of [
      null, "odd", { sessionId: "odd" }, { sessionId: "", backendSessionId: "odd" },
      { session_id: "odd", backend_session_id: "odd" },
    ]) {
      expect(handleNativeTerminalHibernated(payload)).toBe(false);
    }
    expect(notified).not.toHaveBeenCalled();
  });

  it("isolates a throwing hibernation subscriber and notifies only the hibernated session", () => {
    const other = vi.fn();
    const received = vi.fn();
    subscribeNativeTerminalHibernation("hib", () => { throw new Error("boom"); });
    subscribeNativeTerminalHibernation("hib", received);
    subscribeNativeTerminalHibernation("other", other);
    expect(handleNativeTerminalHibernated({ sessionId: "hib", backendSessionId: "hib" })).toBe(true);
    expect(received).toHaveBeenCalledTimes(1);
    expect(other).not.toHaveBeenCalled();
  });

  it("shares one event listener and releases it once the last subscriber leaves", async () => {
    const released = deferred();
    eventMock.unlisten.mockImplementation(() => released.resolve());
    const listener = vi.fn();
    const unsubscribeA = subscribeNativeTerminalHibernation("a", listener);
    const unsubscribeASecond = subscribeNativeTerminalHibernation("a", listener);
    const unsubscribeB = subscribeNativeTerminalHibernation("b", () => {});
    expect(eventMock.listen).toHaveBeenCalledTimes(1);

    unsubscribeA();
    unsubscribeA();
    expect(handleNativeTerminalHibernated({ sessionId: "a", backendSessionId: "a" })).toBe(true);
    expect(listener).toHaveBeenCalledTimes(1);
    unsubscribeASecond();
    expect(eventMock.unlisten).not.toHaveBeenCalled();
    unsubscribeB();
    await released.promise;
    expect(eventMock.unlisten).toHaveBeenCalledTimes(1);

    subscribeNativeTerminalHibernation("c", () => {});
    expect(eventMock.listen).toHaveBeenCalledTimes(2);
  });

  it("disposes a registration that resolves after its last subscriber left, and releases on reset", async () => {
    let resolveListen: (unlisten: () => void) => void = () => {};
    eventMock.listen.mockImplementationOnce(() => new Promise<() => void>((resolve) => { resolveListen = resolve; }));
    const late = deferred();
    const lateUnlisten = vi.fn(() => late.resolve());
    subscribeNativeTerminalHibernation("late", () => {})();
    resolveListen(lateUnlisten);
    await late.promise;
    expect(lateUnlisten).toHaveBeenCalledTimes(1);

    const released = deferred();
    eventMock.unlisten.mockImplementation(() => released.resolve());
    const notified = vi.fn();
    subscribeNativeTerminalHibernation("reset", notified);
    resetNativeTerminalLifecycleForTest();
    await released.promise;
    expect(eventMock.unlisten).toHaveBeenCalledTimes(1);
    expect(handleNativeTerminalHibernated({ sessionId: "reset", backendSessionId: "reset" })).toBe(true);
    expect(notified).not.toHaveBeenCalled();
  });
});
