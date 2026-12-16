import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";
import { useMemo } from "react";

const tauri = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => true, invoke: tauri.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: tauri.listen }));
vi.mock("./sshHosts", async (importOriginal) => ({
  ...await importOriginal<typeof import("./sshHosts")>(),
  useSshHosts: () => ({ hosts: [] }),
}));

import { buildSidebarModel, type SidebarModel } from "../components/sidebar/sidebarModel";
import { useAccountCollapse } from "../components/sidebar/useAccountCollapse";
import type { AccountSidebarDocument } from "../remote/accountSession";
import type { RemoteHostState } from "../state/remoteHostStore";
import { createDesktopSidebarSync, useDesktopSidebarPublisher, type DesktopSidebarInput } from "./desktopSidebarSync";
import type { AccountSidebarSnapshot } from "./accountSidebarSync";
import { setAccountSidebarView, type AccountSidebarView } from "./accountSidebarView";
import { groupProjects } from "./projectGrouping";
import { SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, SIDEBAR_SHOW_WORKTREES_STORAGE_KEY } from "./storageKeys";
import type { RegisteredProject } from "./tauri";

const remoteState: RemoteHostState = {
  hosts: {}, activeHostId: null, discovering: false, nativeStatus: "ready", machineFeaturesEnabled: true,
};

function model(projects: RegisteredProject[], generatedAt = "2026-10-24T00:00:00.000Z"): SidebarModel {
  return buildSidebarModel({
    source: "desktop", generatedAt, projects, activeProjectId: projects[0]?.workspaceId, worktrees: [],
    hosts: [], remoteState, reachability: () => ({ supported: false, entry: null }),
    worktreeOrder: {}, collapsedGroupIds: new Set(), advancedFeatures: false, listingFailures: {},
  });
}

const project = (id: string): RegisteredProject => ({ workspaceId: id, repoRoot: `/repo/${id}`, gitRoot: `/repo/${id}` });
const sentGroupIds = () => tauri.invoke.mock.calls.map(([command, args]) => {
  expect(command).toBe("cmd_sync_desktop_sidebar");
  return (args as { model: SidebarModel }).model.projects.map((node) => node.groupId);
});

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function deferredInvoke() {
  const started = deferred<void>();
  const response = deferred<number>();
  tauri.invoke.mockImplementationOnce(() => {
    started.resolve();
    return response.promise;
  });
  return { started: started.promise, ...response };
}

beforeEach(() => {
  tauri.invoke.mockReset();
  tauri.invoke.mockResolvedValue(1);
  tauri.listen.mockReset();
  tauri.listen.mockResolvedValue(() => undefined);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("createDesktopSidebarSync", () => {
  it("sends a model once when only its timestamp changes", async () => {
    const send = createDesktopSidebarSync();

    await send(model([project("a")], "2026-10-24T00:00:00.000Z"));
    await send(model([project("a")], "2026-10-24T00:00:05.000Z"));

    expect(sentGroupIds()).toEqual([["a"]]);
  });

  it("sends every distinct model in order", async () => {
    const send = createDesktopSidebarSync();

    await send(model([project("a")]));
    await send(model([project("a"), project("b")]));

    expect(sentGroupIds()).toEqual([["a"], ["a", "b"]]);
  });

  it("keeps one call in flight and collapses queued models to the latest", async () => {
    const response = deferredInvoke();
    const send = createDesktopSidebarSync();

    const first = send(model([project("first")]));
    await response.started;
    void send(model([project("obsolete")]));
    const last = send(model([project("latest")]));
    expect(tauri.invoke).toHaveBeenCalledTimes(1);
    response.resolve(1);
    await Promise.all([first, last]);

    expect(sentGroupIds()).toEqual([["first"], ["latest"]]);
  });

  it("resends an unchanged model when asked to after a reconnect", async () => {
    const send = createDesktopSidebarSync();

    await send(model([project("a")]));
    await send(model([project("a")]), true);

    expect(sentGroupIds()).toEqual([["a"], ["a"]]);
  });

  it("resends an unchanged model when requested during an in-flight publish", async () => {
    const response = deferredInvoke();
    const send = createDesktopSidebarSync();
    const snapshot = model([project("a")]);
    const first = send(snapshot);
    await response.started;

    const resend = send(snapshot, true);
    expect(tauri.invoke).toHaveBeenCalledTimes(1);
    response.resolve(1);
    await Promise.all([first, resend]);

    expect(sentGroupIds()).toEqual([["a"], ["a"]]);
  });

  it("resends the latest model when it changes during an in-flight publish", async () => {
    const response = deferredInvoke();
    const send = createDesktopSidebarSync();
    const first = send(model([project("a")]));
    await response.started;

    void send(model([project("obsolete")]), true);
    const latest = send(model([project("b")]));
    expect(tauri.invoke).toHaveBeenCalledTimes(1);
    response.resolve(1);
    await Promise.all([first, latest]);

    expect(sentGroupIds()).toEqual([["a"], ["b"]]);
  });

  it("sends a pending resend when the in-flight publish rejects", async () => {
    const response = deferredInvoke();
    const send = createDesktopSidebarSync();
    const snapshot = model([project("a")]);
    const first = send(snapshot);
    await response.started;

    const resend = send(snapshot, true);
    expect(tauri.invoke).toHaveBeenCalledTimes(1);
    response.reject({ code: "STALE_EPOCH", message: "stale sidebar lifetime" });
    await Promise.all([first, resend]);

    expect(sentGroupIds()).toEqual([["a"], ["a"]]);
  });

  it("deduplicates an unchanged non-forced model after a deferred publish succeeds", async () => {
    const response = deferredInvoke();
    const send = createDesktopSidebarSync();
    const snapshot = model([project("a")]);
    const first = send(snapshot);
    await response.started;
    response.resolve(1);
    await first;

    await send(snapshot);

    expect(sentGroupIds()).toEqual([["a"]]);
  });

  it.each(["INTERNAL_ERROR", "STALE_EPOCH"])("retries a model rejected with %s instead of treating it as sent", async (code) => {
    vi.useFakeTimers();
    tauri.invoke.mockRejectedValueOnce({ code, message: "publish rejected" });
    const send = createDesktopSidebarSync();

    await expect(send(model([project("a")]))).rejects.toMatchObject({ code });
    await send(model([project("a")]));

    expect(sentGroupIds()).toEqual([["a"], ["a"]]);
  });

  it.each([false, true])("drains after idle dedupe with final forced=%s", async (forced) => {
    const send = createDesktopSidebarSync();
    const snapshot = model([project("a")]);
    await send(snapshot);
    await send(snapshot);
    await send(forced ? snapshot : model([project("b")]), forced);
    expect(sentGroupIds()).toEqual([["a"], [forced ? "a" : "b"]]);
  });

  it.each(["MACHINE_SERVICE_UNAVAILABLE", "STALE_EPOCH"])("retries failed forced publication autonomously for %s", async (code) => {
    vi.useFakeTimers();
    const send = createDesktopSidebarSync();
    const snapshot = model([project("a")]);
    await send(snapshot);
    tauri.invoke.mockRejectedValueOnce({ code, message: "transient" });
    await expect(send(snapshot, true)).rejects.toMatchObject({ code });
    await vi.advanceTimersByTimeAsync(999);
    expect(tauri.invoke).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(sentGroupIds()).toEqual([["a"], ["a"], ["a"]]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it.each(["INVALID_REQUEST", "PAYLOAD_TOO_LARGE", "CAPACITY_EXCEEDED"])("does not retry permanent %s", async (code) => {
    vi.useFakeTimers();
    tauri.invoke.mockRejectedValueOnce({ code, message: "STALE_EPOCH is only prose here" });
    const send = createDesktopSidebarSync();
    await expect(send(model([project("a")]), true)).rejects.toMatchObject({ code });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(tauri.invoke).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("supersedes a retry with the newest model", async () => {
    vi.useFakeTimers();
    tauri.invoke.mockRejectedValueOnce({ code: "INTERNAL_ERROR", message: "transient" });
    const send = createDesktopSidebarSync();
    await expect(send(model([project("a")]))).rejects.toMatchObject({ code: "INTERNAL_ERROR" });
    await send(model([project("b")]));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(sentGroupIds()).toEqual([["a"], ["b"]]);
  });

  it("caps retry backoff and cancels outstanding obligations", async () => {
    vi.useFakeTimers();
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    tauri.invoke.mockRejectedValue({ code: "INTERNAL_ERROR", message: "transient" });
    const send = createDesktopSidebarSync();
    await expect(send(model([project("a")]))).rejects.toMatchObject({ code: "INTERNAL_ERROR" });
    for (const delay of [1000, 2000, 4000, 8000, 16000, 30000, 30000]) {
      const count = tauri.invoke.mock.calls.length;
      await vi.advanceTimersByTimeAsync(delay - 1);
      expect(tauri.invoke).toHaveBeenCalledTimes(count);
      await vi.advanceTimersByTimeAsync(1);
      expect(tauri.invoke).toHaveBeenCalledTimes(count + 1);
    }
    send.cancel();
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("useDesktopSidebarPublisher", () => {
  const input: DesktopSidebarInput = {
    enabled: true, projects: [project("hook")], activeProjectId: "hook", worktrees: [],
    inactiveProjectWorktrees: {}, emptyWorkspaceIds: [], activityByWorktreePath: {},
    unreadWorktreePaths: {}, agents: [],
  };

  it("publishes failure counts with the activity the remote rows are drawn from", async () => {
    const worktree = { path: "/repo/hook", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null };
    await act(async () => {
      renderHook(() => useDesktopSidebarPublisher({
        ...input,
        worktrees: [worktree],
        activityByWorktreePath: {
          [worktree.path]: {
            workingCount: 0, waitingCount: 0, doneCount: 0, runningCount: 0, hasWorking: false, hasWaiting: false,
            hasDone: false, hasUnread: false, failedCount: 1, hasFailed: true, outcome: "error",
          },
        },
      }));
    });

    const sent = tauri.invoke.mock.calls.at(-1)?.[1] as { model: SidebarModel };
    const summary = sent.model.signals?.activityByWorktreePath?.[worktree.path];
    expect(summary).toMatchObject({ failedCount: 1, hasFailed: true, outcome: "error" });
    // The wire carries it unchanged through JSON.
    expect(JSON.parse(JSON.stringify(sent.model)).signals.activityByWorktreePath[worktree.path]).toMatchObject({ failedCount: 1, hasFailed: true });
  });

  it.each([null, "STALE_EPOCH"])("forces publication after a missed resync and initial result %s", async (code) => {
    const attached = deferred<() => void>();
    tauri.listen.mockReturnValue(attached.promise);
    if (code) tauri.invoke.mockRejectedValueOnce({ code, message: "old epoch" });
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    await act(async () => { renderHook(() => useDesktopSidebarPublisher(input)); });
    expect(tauri.invoke).toHaveBeenCalledTimes(1);
    await act(async () => { attached.resolve(() => undefined); await attached.promise; });
    expect(sentGroupIds()).toEqual([["hook"], ["hook"]]);
  });

  it("publishes syncStatus while the sidebar is not synced and drops it once synced", async () => {
    const { rerender } = renderHook(({ syncStatus }: { syncStatus?: { reason: "holderUnreachable" } }) =>
      useDesktopSidebarPublisher({ ...input, ...(syncStatus ? { syncStatus } : {}) }), {
      initialProps: { syncStatus: { reason: "holderUnreachable" } },
    });
    await act(async () => undefined);
    const sent = () => (tauri.invoke.mock.calls.at(-1)?.[1] as { model: SidebarModel }).model;
    expect(sent().syncStatus).toEqual({ reason: "holderUnreachable" });

    await act(async () => { rerender({}); });
    expect("syncStatus" in sent()).toBe(false);
  });

  it("forces unchanged publication on re-enable before listener readiness", async () => {
    const { rerender } = renderHook(({ enabled }) => useDesktopSidebarPublisher({ ...input, enabled }), {
      initialProps: { enabled: true },
    });
    await act(async () => undefined);
    const count = tauri.invoke.mock.calls.length;
    rerender({ enabled: false });
    const attached = deferred<() => void>();
    tauri.listen.mockReturnValue(attached.promise);
    await act(async () => { rerender({ enabled: true }); });
    expect(tauri.invoke).toHaveBeenCalledTimes(count + 1);
    await act(async () => { attached.resolve(() => undefined); await attached.promise; });
  });

  it("publishes the account's collapsed groups and Show worktrees while the document is the source", async () => {
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, "[]");
    localStorage.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, "false");
    const projects = [project("hook"), project("other")];
    const document: AccountSidebarDocument = {
      schemaVersion: 1,
      projects: projects.map((entry) => ({ key: `m/${entry.workspaceId}`, machineId: "m", workspaceId: entry.workspaceId, label: entry.workspaceId })),
      collapsedKeys: ["m/other"], showWorktrees: true, importedMachines: ["m"],
    };
    const view: AccountSidebarView = {
      accountId: "acct",
      sync: { subscribe: () => () => undefined, getSnapshot: () => ({ document }) as AccountSidebarSnapshot },
      keyOf: (entry) => `m/${entry.workspaceId}`,
      apply: () => true,
    };
    // The composition App's DesktopSidebarPublisher renders.
    const usePublisher = () => {
      const groups = useMemo(() => groupProjects(projects), []);
      const collapsed = useAccountCollapse(groups).collapsed;
      useDesktopSidebarPublisher({ ...input, projects, ...(collapsed ? { collapsedGroupIds: collapsed } : {}) });
    };
    const sent = () => (tauri.invoke.mock.calls.at(-1)?.[1] as { model: SidebarModel }).model;
    try {
      setAccountSidebarView(view);
      const { rerender } = renderHook(usePublisher);
      await act(async () => undefined);
      expect(sent().collapsedGroupIds).toEqual(["other"]);
      expect(sent().showWorktrees).toBe(true);

      // Without the account (signed out), this desktop's stored values are published again.
      await act(async () => {
        setAccountSidebarView(null);
        rerender();
      });
      expect(sent().collapsedGroupIds).toEqual([]);
      expect(sent().showWorktrees).toBe(false);
    } finally {
      setAccountSidebarView(null);
      localStorage.clear();
    }
  });
});
