import { beforeEach, describe, expect, it, vi } from "vitest";
import { createBrowserStore, type BrowserStore } from "../../../state/browserStore";
import { markBrowserSessionFailure } from "../../../state/browserSessionFailures";
import { sharedClosedTabStack } from "../../../lib/closedTabStack";
import { browserTabNavigation } from "../../../lib/browserTabNavigation";
import { activateMahoTab, closeMahoTab, closeMahoTabFromRow, rememberClosedMahoTab, suspendMahoTab } from "./mahoBrowserTabActions";

const ipc = vi.hoisted(() => ({ close: vi.fn(), create: vi.fn(), ensure: vi.fn() }));
vi.mock("../../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserTauri")>()),
  closeBrowser: ipc.close,
  createBrowser: ipc.create,
  ensureBrowser: ipc.ensure,
}));

beforeEach(() => { ipc.close.mockReset().mockResolvedValue(undefined); ipc.create.mockReset(); ipc.ensure.mockReset(); });

describe("closed Maho tabs", () => {
  beforeEach(() => {
    window.localStorage.clear();
    while (sharedClosedTabStack().pop()) { /* drain the process-wide stack */ }
  });

  it("records a closed tab with its profile and worktree for reopen-closed", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({
      browserId: "docs",
      url: "https://docs.test/a",
      title: "Docs",
      profileId: "work",
      worktreeTag: { workspaceId: "ws-1", worktreePath: "/repo/wt", label: "wt" },
    });

    await closeMahoTab(store, "docs");

    expect(store.getState().tabs.docs).toBeUndefined();
    expect(sharedClosedTabStack().pop()).toEqual({
      kind: "browser",
      url: "https://docs.test/a",
      profileId: "work",
      worktreePath: "/repo/wt",
    });
  });

  it("ends the session of a row-closed tab and tells the host, like Mod+W", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "docs", url: "https://docs.test/a", title: "Docs" });
    store.attachSplit("docs", { workspaceId: "ws-1", tabId: "tab-1", leafId: "leaf-1" });
    ipc.close.mockResolvedValueOnce(undefined);
    const onSessionClosed = vi.fn();

    closeMahoTabFromRow(store, "docs", onSessionClosed);

    expect(ipc.close).toHaveBeenCalledWith("docs");
    expect(onSessionClosed).toHaveBeenCalledWith("docs");
    expect(store.getState().tabs.docs).toBeUndefined();
    expect(store.getState().splitAttachments.docs).toBeUndefined();

    // A row that is already gone closes nothing.
    closeMahoTabFromRow(store, "docs", onSessionClosed);
    expect(ipc.close).toHaveBeenCalledTimes(1);
    expect(onSessionClosed).toHaveBeenCalledTimes(1);
  });

  it("brings a tab back when the host refuses to close it, so it can be closed again", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "docs", url: "https://docs.test/a", title: "Docs" });
    store.touch("docs");
    ipc.close.mockRejectedValueOnce({ code: "BROWSER_CLOSE_FAILED", message: "busy" });

    await expect(closeMahoTab(store, "docs")).rejects.toEqual({ code: "BROWSER_CLOSE_FAILED", message: "busy" });

    const state = store.getState();
    expect(state.tabs.docs).toMatchObject({ url: "https://docs.test/a", title: "Docs" });
    expect(state.archive).toHaveLength(0);
    expect(state.activeBrowserIdBySpace[state.activeSpaceId]).toBe("docs");
    // The tab was not closed, so "reopen closed tab" has nothing to bring back.
    expect(sharedClosedTabStack().size()).toBe(0);

    ipc.close.mockResolvedValueOnce(undefined);
    await closeMahoTab(store, "docs");
    expect(ipc.close).toHaveBeenCalledTimes(2);
    expect(store.getState().tabs.docs).toBeUndefined();
    expect(sharedClosedTabStack().size()).toBe(1);
  });

  it("does not let a tab be reopened while its close is still in flight", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "docs", url: "https://docs.test/a", title: "Docs" });
    let finishClose!: () => void;
    ipc.close.mockImplementationOnce(() => new Promise<void>((resolve) => { finishClose = resolve; }));

    const closing = closeMahoTab(store, "docs")!;

    // The session still exists, so reopening it now would duplicate it.
    expect(sharedClosedTabStack().size()).toBe(1);
    expect(sharedClosedTabStack().pop()).toBeNull();
    finishClose();
    await closing;
    expect(sharedClosedTabStack().pop()).toEqual({ kind: "browser", url: "https://docs.test/a" });
  });

  it("keeps a tab's back/forward stack when the host refuses to close it", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "hist", url: "https://hist.test/b", title: "B" });
    browserTabNavigation.record("hist", "https://hist.test/a", "A", undefined);
    browserTabNavigation.record("hist", "https://hist.test/b", "B", undefined);
    ipc.close.mockRejectedValueOnce({ code: "BROWSER_CLOSE_FAILED", message: "busy" });

    await expect(closeMahoTab(store, "hist")).rejects.toEqual({ code: "BROWSER_CLOSE_FAILED", message: "busy" });

    // The session was never destroyed: the same row comes back with its history, nothing is recreated.
    expect(store.getState().tabs.hist).toMatchObject({ url: "https://hist.test/b" });
    expect(browserTabNavigation.snapshot("hist")).toEqual({
      entries: [{ url: "https://hist.test/a", title: "A" }, { url: "https://hist.test/b", title: "B" }],
      index: 1,
    });
    expect(ipc.create).not.toHaveBeenCalled();
    expect(ipc.ensure).not.toHaveBeenCalled();

    await closeMahoTab(store, "hist");
    expect(browserTabNavigation.snapshot("hist")).toBeNull();
  });

  it("skips the transient mini session and keeps private tabs off disk", () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "mini", url: "https://mini.test/", title: "Mini" });
    store.setMini("mini");
    store.upsertTab({ browserId: "secret", url: "https://secret.test/", title: "Secret", private: true });

    rememberClosedMahoTab(store, "mini");
    rememberClosedMahoTab(store, "secret");

    expect(sharedClosedTabStack().size()).toBe(1);
    expect(window.localStorage.getItem("ferryx.browser.closed-tabs:v1") ?? "[]").not.toContain("secret.test");
  });
});

describe("pinned native-session lifecycle", () => {
  it("waits for close before recreation, preserves identity, and activates only after creation", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "pin", section: "pinned", url: "https://example.test", title: "Saved", profileId: "default" });
    let finishClose!: () => void;
    ipc.close.mockImplementation(() => new Promise<void>((resolve) => { finishClose = resolve; }));
    let finishCreate!: () => void;
    const createStarted = new Promise<void>((resolve) => {
      ipc.ensure.mockImplementation(() => { resolve(); return new Promise<void>((done) => { finishCreate = done; }); });
    });
    const onActivate = vi.fn();
    const unloading = suspendMahoTab(store, "pin");
    expect(store.getState().tabs.pin.suspended).toBe(true);
    const activating = activateMahoTab(store, "pin", onActivate);
    expect(ipc.ensure).not.toHaveBeenCalled();
    finishClose();
    await unloading;
    await createStarted;
    expect(ipc.ensure).toHaveBeenCalledWith({ browserId: "pin", url: "https://example.test", profile: "default", visible: false });
    expect(onActivate).not.toHaveBeenCalled();
    finishCreate();
    await activating;
    expect(store.getState().tabs.pin.suspended).toBe(false);
    expect(onActivate).toHaveBeenCalledWith("pin");
    expect(store.getState().archive).toHaveLength(0);
  });

  it("retains the suspended tab when creation fails and rolls back a failed close", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "pin", section: "pinned", url: "https://example.test" });
    ipc.close.mockRejectedValueOnce(new Error("close failed"));
    await expect(suspendMahoTab(store, "pin")).rejects.toThrow("close failed");
    expect(store.getState().tabs.pin.suspended).toBe(false);
    store.setSuspended("pin", true);
    ipc.ensure.mockRejectedValueOnce(new Error("create failed"));
    await expect(activateMahoTab(store, "pin")).rejects.toThrow("create failed");
    expect(store.getState().tabs.pin.suspended).toBe(true);
  });
});

/** What `markTabHydrationFailure` leaves on a row: the error, with no suspended flag. */
function markFailed(store: BrowserStore, browserId: string, code: string): void {
  store.setState((prev) => ({ ...prev, tabs: { ...prev.tabs, [browserId]: { ...prev.tabs[browserId], hydrationError: code } } }));
}

describe("errored native-session recovery", () => {
  it("reopens a tab whose session failed through ensureBrowser and clears its error once the session exists", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "broken", url: "https://broken.test", title: "Broken", profileId: "work" });
    markFailed(store, "broken", "BROWSER_CREATE_FAILED");
    ipc.ensure.mockResolvedValueOnce({});
    const onActivate = vi.fn();

    await activateMahoTab(store, "broken", onActivate);

    // The errored session may still be alive in the host, which refuses a create for that id.
    expect(ipc.create).not.toHaveBeenCalled();
    expect(ipc.ensure).toHaveBeenCalledWith({ browserId: "broken", url: "https://broken.test", profile: "work", visible: false });
    expect(store.getState().tabs.broken.hydrationError).toBeUndefined();
    expect(store.getState().tabs.broken.suspended).toBe(false);
    expect(onActivate).toHaveBeenCalledWith("broken");
  });

  it("recreates a worktree tab in its workspace and worktree", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({
      browserId: "wt-tab",
      url: "https://wt.test",
      worktreeTag: { workspaceId: "ws-1", worktreePath: "/repo/wt" },
    });
    markFailed(store, "wt-tab", "BROWSER_CREATE_FAILED");
    ipc.ensure.mockResolvedValueOnce({});

    await activateMahoTab(store, "wt-tab");

    expect(ipc.ensure).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "wt-tab", workspaceId: "ws-1", worktreePath: "/repo/wt",
    }));
  });

  it("keeps the error when the recreate fails, and serializes concurrent activations into one create", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "broken", url: "https://broken.test" });
    markFailed(store, "broken", "BROWSER_HOST_UNAVAILABLE");
    let failCreate!: (error: unknown) => void;
    ipc.ensure.mockImplementation(() => new Promise((_, reject) => { failCreate = reject; }));
    const onActivate = vi.fn();

    const first = activateMahoTab(store, "broken", onActivate);
    const second = activateMahoTab(store, "broken", onActivate);
    failCreate({ code: "BROWSER_HOST_UNAVAILABLE" });

    await expect(first).rejects.toEqual({ code: "BROWSER_HOST_UNAVAILABLE" });
    await expect(second).rejects.toEqual({ code: "BROWSER_HOST_UNAVAILABLE" });
    expect(ipc.ensure).toHaveBeenCalledTimes(1);
    expect(store.getState().tabs.broken.hydrationError).toBe("BROWSER_HOST_UNAVAILABLE");
    expect(onActivate).not.toHaveBeenCalled();
  });

  it("keeps a failure the host reported for the new session while its open was still answering", async () => {
    const store = createBrowserStore({ storage: null });
    store.upsertTab({ browserId: "flaky", url: "https://flaky.test" });
    markFailed(store, "flaky", "BROWSER_HOST_UNAVAILABLE");
    let finishOpen!: (state: unknown) => void;
    ipc.ensure.mockImplementation(() => new Promise((resolve) => { finishOpen = resolve; }));

    const activating = activateMahoTab(store, "flaky");
    expect(ipc.ensure).toHaveBeenCalled();
    // The engine's `closed <id> create-failed` lands before the create's own answer does.
    markBrowserSessionFailure(store, "flaky", "BROWSER_CREATE_FAILED");
    finishOpen({ browserId: "flaky" });
    await activating;

    expect(store.getState().tabs.flaky.hydrationError).toBe("BROWSER_CREATE_FAILED");
  });
});
