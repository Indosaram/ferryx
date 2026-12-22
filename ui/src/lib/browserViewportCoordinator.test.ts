import { describe, expect, it, vi } from "vitest";

import { createBrowserViewportCoordinator, type BrowserViewportIpc } from "./browserViewportCoordinator";
import type { LogicalRect } from "./types";

type Pending<T> = { resolve: (value: T) => void; reject: (error: unknown) => void };

/** Every IPC call stays pending until the test resolves it, so acknowledgements can arrive in
 * any order the host could produce. */
function createControlledIpc() {
  const bounds: Array<Pending<unknown> & { browserId: string; bounds: LogicalRect }> = [];
  const visible: Array<Pending<unknown> & { browserId: string; visible: boolean }> = [];
  const ipc: BrowserViewportIpc = {
    setBounds: (browserId, next) =>
      new Promise((resolve, reject) => {
        bounds.push({ browserId, bounds: next, resolve, reject });
      }),
    setVisible: (browserId, next) =>
      new Promise((resolve, reject) => {
        visible.push({ browserId, visible: next, resolve, reject });
      }),
  };
  return { ipc, bounds, visible };
}

function createImmediateIpc() {
  const setBounds = vi.fn(async (_browserId: string, _bounds: LogicalRect) => undefined);
  const setVisible = vi.fn(async (_browserId: string, _visible: boolean) => undefined);
  return { ipc: { setBounds, setVisible }, setBounds, setVisible };
}

const rect = (x: number): LogicalRect => ({ x, y: 0, width: 100, height: 50 });

/** Drains the microtask queue so a resolved fake IPC acknowledgement reaches its handler without
 * introducing a timer the assertions would have to race. */
async function flush(): Promise<void> {
  for (let tick = 0; tick < 10; tick += 1) await Promise.resolve();
}

/** Hides are `setVisible(id, false)`; the handoff contract is about exactly these calls. */
function hideCount(calls: Array<[string, boolean]>): number {
  return calls.filter(([, visible]) => visible === false).length;
}

function visibilityValues(calls: Array<[string, boolean]>): boolean[] {
  return calls.map(([, visible]) => visible);
}

/** The reveal/hide flags of the controlled IPC's recorded calls, in issue order. */
function pendingVisibilityValues(calls: Array<{ visible: boolean }>): boolean[] {
  return calls.map((call) => call.visible);
}

describe("browser viewport coordinator ownership", () => {
  it("hands a browser from one surface to the next without hiding it", async () => {
    const { ipc, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);

    const split = coordinator.claim("browser-1", "split", 0);
    await expect(split.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true]);

    setVisible.mockClear();

    const fullscreen = coordinator.claim("browser-1", "fullscreen", 10);
    await expect(fullscreen.syncBoundsAndShow(rect(10))).resolves.toBe(true);
    split.release();

    // The old owner's release is a strict no-op: the successor's webview was never hidden.
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true]);
    expect(coordinator.getOwner("browser-1")).toEqual({ surfaceId: "fullscreen", priority: 10 });
  });

  it("stays race-free over 50 split -> fullscreen handoffs", async () => {
    const { ipc, setBounds, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const browserId = "browser-churn";

    for (let round = 0; round < 50; round += 1) {
      const split = coordinator.claim(browserId, `split-${round}`, 0);
      await expect(split.syncBoundsAndShow(rect(round))).resolves.toBe(true);

      const fullscreen = coordinator.claim(browserId, `fullscreen-${round}`, 10);
      await expect(fullscreen.syncBoundsAndShow(rect(round + 1))).resolves.toBe(true);

      // The handoff's old owner releases after the successor already claimed AND revealed.
      split.release();
      expect(hideCount(setVisible.mock.calls)).toBe(round);
      fullscreen.release();
      expect(hideCount(setVisible.mock.calls)).toBe(round + 1);
    }

    // Two shows per round (split, then fullscreen) and exactly one hide per round: the last
    // release. No hide ever lands between a claim and its own reveal.
    expect(visibilityValues(setVisible.mock.calls).filter(Boolean)).toHaveLength(100);
    expect(hideCount(setVisible.mock.calls)).toBe(50);
    expect(setBounds).toHaveBeenCalledTimes(100);
    expect(coordinator.getOwner(browserId)).toBeNull();
  });

  it("ignores a superseded handle instead of hiding the new owner's surface", async () => {
    const { ipc, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);

    const split = coordinator.claim("browser-1", "split");
    await split.syncBoundsAndShow(rect(0));
    const mini = coordinator.claim("browser-1", "mini");
    setVisible.mockClear();

    await split.hide();
    await expect(split.syncBoundsAndShow(rect(1))).resolves.toBe(false);
    split.release();

    expect(setVisible).not.toHaveBeenCalled();
    expect(split.isOwner()).toBe(false);
    expect(mini.isOwner()).toBe(true);
  });
});

describe("browser viewport coordinator sequencing", () => {
  it("never reveals a surface for a bounds frame that a newer claim superseded", async () => {
    const { ipc, bounds, visible } = createControlledIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);

    const older = coordinator.claim("browser-1", "split");
    const olderReveal = older.syncBoundsAndShow(rect(0));
    const newer = coordinator.claim("browser-1", "fullscreen");
    const newerReveal = newer.syncBoundsAndShow(rect(10));
    expect(bounds).toHaveLength(2);

    // The newest owner acknowledges first and reveals.
    bounds[1].resolve(undefined);
    await flush();
    expect(visible).toHaveLength(1);
    visible[0].resolve(undefined);
    await expect(newerReveal).resolves.toBe(true);

    // The superseded owner acknowledges its obsolete frame last.
    bounds[0].resolve(undefined);
    await expect(olderReveal).resolves.toBe(false);

    expect(pendingVisibilityValues(visible)).toEqual([true]);
    expect(bounds[0].browserId).toBe("browser-1");
    expect(coordinator.getOwner("browser-1")).toEqual({ surfaceId: "fullscreen", priority: 0 });
  });

  it("drops an out-of-order acknowledgement from the same owner", async () => {
    const { ipc, bounds, visible } = createControlledIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const handle = coordinator.claim("browser-1", "split");

    const staleFrame = handle.syncBoundsAndShow(rect(0));
    const latestFrame = handle.syncBoundsAndShow(rect(40));
    expect(bounds).toHaveLength(2);

    bounds[1].resolve(undefined);
    await flush();
    expect(visible).toHaveLength(1);
    visible[0].resolve(undefined);
    await expect(latestFrame).resolves.toBe(true);

    // The older frame now lands: its sequence is superseded, so it cannot reveal again.
    bounds[0].resolve(undefined);
    await expect(staleFrame).resolves.toBe(false);

    expect(pendingVisibilityValues(visible)).toEqual([true]);
    expect(handle.isOwner()).toBe(true);
  });

  it("keeps the newest bounds when an obsolete frame resolves late and then hides", async () => {
    const { ipc, bounds, visible } = createControlledIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const handle = coordinator.claim("browser-1", "split");

    const staleFrame = handle.syncBoundsAndShow(rect(0));
    const latestFrame = handle.syncBoundsAndShow(rect(40));
    bounds[1].resolve(undefined);
    await flush();
    expect(visible).toHaveLength(1);
    visible[0].resolve(undefined);
    await expect(latestFrame).resolves.toBe(true);

    // An occlusion arrives before the stale frame is acknowledged; the late frame must not
    // undo the hide by issuing its own reveal afterwards.
    const hidden = handle.hide();
    expect(pendingVisibilityValues(visible)).toEqual([true, false]);
    visible[1].resolve(undefined);
    await hidden;

    bounds[0].resolve(undefined);
    await expect(staleFrame).resolves.toBe(false);

    expect(pendingVisibilityValues(visible)).toEqual([true, false]);
  });
});

describe("browser viewport coordinator lifetime and occlusion", () => {
  it("hides exactly once when the owner goes away with no successor", async () => {
    const { ipc, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);

    const handle = coordinator.claim("browser-1", "split");
    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    setVisible.mockClear();

    handle.release();

    expect(visibilityValues(setVisible.mock.calls)).toEqual([false]);
    expect(coordinator.getOwner("browser-1")).toBeNull();
  });

  it("hides and restores the surface around an occlusion", async () => {
    const { ipc, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const handle = coordinator.claim("browser-1", "split");

    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    await handle.hide();
    expect(handle.isOwner()).toBe(true);
    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);

    expect(visibilityValues(setVisible.mock.calls)).toEqual([true, false, true]);
  });

  it("sends nothing for a repeated reveal at the acknowledged frame", async () => {
    const { ipc, setBounds, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const handle = coordinator.claim("browser-1", "split");

    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    expect(setBounds).toHaveBeenCalledTimes(1);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true]);

    // A moved frame sends only the bounds; the surface is already on screen.
    await expect(handle.syncBoundsAndShow(rect(10))).resolves.toBe(true);
    expect(setBounds).toHaveBeenCalledTimes(2);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true]);
  });

  it("forgets the acknowledged frame after a hide, a failure or a new claim", async () => {
    const { ipc, setBounds, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const first = coordinator.claim("browser-1", "split");
    await first.syncBoundsAndShow(rect(0));

    await first.hide();
    await first.syncBoundsAndShow(rect(0));
    expect(setBounds).toHaveBeenCalledTimes(2);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true, false, true]);

    setBounds.mockRejectedValueOnce({ code: "WEBVIEW_NOT_FOUND" });
    await expect(first.syncBoundsAndShow(rect(5))).resolves.toBe(false);
    await expect(first.syncBoundsAndShow(rect(5))).resolves.toBe(true);
    expect(setBounds).toHaveBeenCalledTimes(4);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true, false, true, true]);

    const second = coordinator.claim("browser-1", "fullscreen");
    await second.syncBoundsAndShow(rect(5));
    expect(setBounds).toHaveBeenCalledTimes(5);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true, false, true, true, true]);
  });

  it("pushes the frame and reveals again once the host replaced the surface", async () => {
    const { ipc, setBounds, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const handle = coordinator.claim("browser-1", "split");
    await handle.syncBoundsAndShow(rect(0));

    // An engine switch reopened the tab as a new hidden webview; the pane's frame is unchanged.
    handle.surfaceReplaced();
    await expect(handle.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    expect(setBounds).toHaveBeenCalledTimes(2);
    expect(visibilityValues(setVisible.mock.calls)).toEqual([true, true]);

    // A superseded handle cannot reset the live owner's acknowledged frame.
    const fullscreen = coordinator.claim("browser-1", "fullscreen");
    await fullscreen.syncBoundsAndShow(rect(0));
    handle.surfaceReplaced();
    await fullscreen.syncBoundsAndShow(rect(0));
    expect(setBounds).toHaveBeenCalledTimes(3);
  });

  it("reports which operation failed and never reveals after a bounds failure", async () => {
    const { ipc, bounds, visible } = createControlledIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const handle = coordinator.claim("browser-1", "split");
    const onError = vi.fn();

    const reveal = handle.syncBoundsAndShow(rect(0), onError);
    bounds[0].reject({ code: "WEBVIEW_NOT_FOUND" });
    await expect(reveal).resolves.toBe(false);
    expect(onError).toHaveBeenCalledWith({ code: "WEBVIEW_NOT_FOUND" }, "bounds");
    expect(visible).toHaveLength(0);

    const retry = handle.syncBoundsAndShow(rect(0), onError);
    bounds[1].resolve(undefined);
    await flush();
    expect(visible).toHaveLength(1);
    visible[0].reject({ code: "SURFACE_LOST" });
    await expect(retry).resolves.toBe(false);
    expect(onError).toHaveBeenLastCalledWith({ code: "SURFACE_LOST" }, "visibility");
  });

  it("keeps browsers independent and forgets every owner on reset", async () => {
    const { ipc, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);

    const first = coordinator.claim("browser-1", "split");
    const second = coordinator.claim("browser-2", "split");
    await first.syncBoundsAndShow(rect(0));
    await second.syncBoundsAndShow(rect(0));

    expect(setVisible.mock.calls).toEqual([
      ["browser-1", true],
      ["browser-2", true],
    ]);

    coordinator.reset();

    expect(coordinator.getOwner("browser-1")).toBeNull();
    expect(coordinator.getOwner("browser-2")).toBeNull();
    // A handle from before the reset no longer owns anything.
    await expect(first.syncBoundsAndShow(rect(1))).resolves.toBe(false);
  });
});

// Todo 49: a tab restored at launch is still being created while its pane already drives it (the
// translate bar or the startup tip masking it), so the host answers BROWSER_NOT_FOUND for a session
// that is about to exist. That is not a surface failure to show as "Couldn't show the page".
describe("browser viewport coordinator while the session is still being created", () => {
  function openingSession() {
    let land: () => void = () => undefined;
    let fail: (error: unknown) => void = () => undefined;
    const opening = new Promise<unknown>((resolve, reject) => {
      land = () => resolve(undefined);
      fail = reject;
    });
    // The hydration forgets a create once it settled, as `browserSessionOpening` does.
    let pending = true;
    void opening.then(() => { pending = false; }, () => { pending = false; });
    return { sessionOpening: (browserId: string) => (browserId === "browser-1" && pending ? opening : undefined), land: () => land(), fail: (error: unknown) => fail(error) };
  }
  const notFound = { code: "BROWSER_NOT_FOUND", message: "browser session not found" };

  it("applies a hide again once the create landed instead of reporting it", async () => {
    const { ipc, visible } = createControlledIpc();
    const session = openingSession();
    const coordinator = createBrowserViewportCoordinator({ ...ipc, sessionOpening: session.sessionOpening });
    const handle = coordinator.claim("browser-1", "split");
    const onError = vi.fn();

    const hidden = handle.hide(onError);
    visible[0].reject(notFound);
    await flush();
    expect(visible).toHaveLength(1);

    session.land();
    await flush();
    expect(pendingVisibilityValues(visible)).toEqual([false, false]);
    visible[1].resolve(undefined);
    await hidden;
    expect(onError).not.toHaveBeenCalled();
  });

  it("reveals once the create landed instead of reporting the bounds or the reveal", async () => {
    const { ipc, bounds, visible } = createControlledIpc();
    const session = openingSession();
    const coordinator = createBrowserViewportCoordinator({ ...ipc, sessionOpening: session.sessionOpening });
    const handle = coordinator.claim("browser-1", "split");
    const onError = vi.fn();

    const reveal = handle.syncBoundsAndShow(rect(0), onError);
    bounds[0].reject(notFound);
    await flush();
    session.land();
    await flush();
    expect(bounds).toHaveLength(2);
    bounds[1].resolve(undefined);
    await flush();
    visible[0].resolve(undefined);

    await expect(reveal).resolves.toBe(true);
    expect(onError).not.toHaveBeenCalled();
  });

  it("drops a waiting hide that a newer reveal superseded", async () => {
    const { ipc, bounds, visible } = createControlledIpc();
    const session = openingSession();
    const coordinator = createBrowserViewportCoordinator({ ...ipc, sessionOpening: session.sessionOpening });
    const handle = coordinator.claim("browser-1", "split");

    const hidden = handle.hide();
    visible[0].reject(notFound);
    await flush();
    const reveal = handle.syncBoundsAndShow(rect(0));
    session.land();
    await flush();
    bounds[0].resolve(undefined);
    await flush();
    visible[1].resolve(undefined);
    await hidden;

    await expect(reveal).resolves.toBe(true);
    expect(pendingVisibilityValues(visible)).toEqual([false, true]);
  });

  it("still reports BROWSER_NOT_FOUND when no create is running or the create failed", async () => {
    const { ipc, visible } = createControlledIpc();
    const session = openingSession();
    const coordinator = createBrowserViewportCoordinator({ ...ipc, sessionOpening: session.sessionOpening });
    const onError = vi.fn();

    const other = coordinator.claim("browser-2", "split");
    const otherHidden = other.hide(onError);
    visible[0].reject(notFound);
    await otherHidden;
    expect(onError).toHaveBeenLastCalledWith(notFound, "visibility");

    const handle = coordinator.claim("browser-1", "split");
    const hidden = handle.hide(onError);
    visible[1].reject(notFound);
    await flush();
    session.fail({ code: "BROWSER_CREATE_FAILED" });
    await hidden;
    expect(onError).toHaveBeenCalledTimes(2);
    expect(onError).toHaveBeenLastCalledWith(notFound, "visibility");
    expect(visible).toHaveLength(2);
  });
});

// Todo 53: the same tab is the active tab of the Worktrees layout and of Browser mode. Browser
// mode claimed the surface last; when it left, the layout pane was never made the owner again, so
// its surface stayed hidden and its chords dead until a relaunch.
describe("browser viewport coordinator when the owner leaves while another pane holds a claim", () => {
  it("makes the remaining claim the owner, tells it, and lets it show the surface again", async () => {
    const { ipc, setBounds, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const worktreeChanges = vi.fn();
    const worktree = coordinator.claim("browser-1", "worktree", 0, worktreeChanges);
    await worktree.syncBoundsAndShow(rect(0));
    const browserMode = coordinator.claim("browser-1", "browser-mode", 0);
    expect(worktreeChanges).toHaveBeenLastCalledWith(false);
    await browserMode.syncBoundsAndShow(rect(5));
    setBounds.mockClear();
    setVisible.mockClear();

    browserMode.release();

    expect(worktree.isOwner()).toBe(true);
    expect(coordinator.getOwner("browser-1")).toEqual({ surfaceId: "worktree", priority: 0 });
    expect(worktreeChanges).toHaveBeenLastCalledWith(true);
    // Hidden at the leaving pane's frame first; the new owner places and reveals it.
    expect(setVisible.mock.calls).toEqual([["browser-1", false]]);
    await expect(worktree.syncBoundsAndShow(rect(0))).resolves.toBe(true);
    expect(setBounds).toHaveBeenCalledWith("browser-1", rect(0));
    expect(setVisible.mock.calls).toEqual([["browser-1", false], ["browser-1", true]]);
  });

  it("promotes the highest priority claim, then the latest, and never a released one", () => {
    const { ipc } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const low = coordinator.claim("browser-1", "low", 0);
    const high = coordinator.claim("browser-1", "high", 1);
    const later = coordinator.claim("browser-1", "later", 0);
    const gone = coordinator.claim("browser-1", "gone", 5);
    const owner = coordinator.claim("browser-1", "owner", 0);
    gone.release();

    owner.release();
    expect(high.isOwner()).toBe(true);
    high.release();
    expect(later.isOwner()).toBe(true);
    later.release();
    expect(low.isOwner()).toBe(true);
    low.release();
    expect(coordinator.getOwner("browser-1")).toBeNull();
  });

  it("does not tell a superseded claim anything when it is released", () => {
    const { ipc, setVisible } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const ownerChanges = vi.fn();
    const older = coordinator.claim("browser-1", "older", 0);
    const owner = coordinator.claim("browser-1", "owner", 0, ownerChanges);
    setVisible.mockClear();

    older.release();

    expect(owner.isOwner()).toBe(true);
    expect(ownerChanges).not.toHaveBeenCalled();
    expect(setVisible).not.toHaveBeenCalled();
  });

  it("does not let a hidden or lower-priority claim steal ownership, and promotes on visibility change", () => {
    const { ipc } = createImmediateIpc();
    const coordinator = createBrowserViewportCoordinator(ipc);
    const ownerChanges = vi.fn();
    const miniChanges = vi.fn();

    const fullscreen = coordinator.claim("browser-1", "fullscreen", 10, ownerChanges);
    const hiddenSplit = coordinator.claim("browser-1", "hidden-split", 0, undefined, { visible: false });
    const visibleSplit = coordinator.claim("browser-1", "visible-split", 0, undefined, { visible: true });
    const hiddenMini = coordinator.claim("browser-1", "hidden-mini", 20, miniChanges, { visible: false });

    expect(fullscreen.isOwner()).toBe(true);
    expect(hiddenSplit.isOwner()).toBe(false);
    expect(visibleSplit.isOwner()).toBe(false);
    expect(hiddenMini.isOwner()).toBe(false);
    expect(coordinator.getOwner("browser-1")).toEqual({ surfaceId: "fullscreen", priority: 10 });

    hiddenMini.setClaimState({ visible: true });
    expect(hiddenMini.isOwner()).toBe(true);
    expect(fullscreen.isOwner()).toBe(false);
    expect(ownerChanges).toHaveBeenLastCalledWith(false);
    expect(miniChanges).toHaveBeenLastCalledWith(true);

    hiddenMini.setClaimState({ visible: false });
    expect(fullscreen.isOwner()).toBe(true);
    expect(hiddenMini.isOwner()).toBe(false);
    expect(ownerChanges).toHaveBeenLastCalledWith(true);
    expect(miniChanges).toHaveBeenLastCalledWith(false);
  });
});
