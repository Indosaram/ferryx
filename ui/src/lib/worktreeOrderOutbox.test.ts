import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { ProjectGroup } from "./projectGrouping";
import { LaneLifecycleError, type LaneOwnerOf } from "./sidebarPersistence";
import { worktreeOrderOutboxStorageKey } from "./storageKeys";
import { TimeoutError } from "./withTimeout";
import {
  classifyWorktreeOrderError,
  clearRejectedWorktreeOrderOutboxEntry,
  createOutboxEntry,
  loadWorktreeOrderOutbox,
  overlayOutboxOnLaneOrder,
  projectOutboxEntry,
  readWorktreeOrderOutboxEntry,
  removeWorktreeOrderOutboxEntryIfMatches,
  subscribeWorktreeOrderOutbox,
  updateWorktreeOrderOutboxEntryIfMatches,
  withWorktreeOrderFlushLock,
  worktreeOrderAlertText,
  writeWorktreeOrderOutboxEntry,
  type WorktreeReorderIntent,
} from "./worktreeOrderOutbox";

function sampleIntent(overrides: Partial<WorktreeReorderIntent> = {}): WorktreeReorderIntent {
  return {
    groupId: "alpha",
    sectionId: "alpha",
    rows: [
      { worktreePath: "/code/alpha/b", rowWorkspaceId: "alpha", branch: "ferryx/alpha/b", fallbackKey: "w:alpha/b" },
      { worktreePath: "/code/alpha/a", rowWorkspaceId: "alpha", branch: "main", fallbackKey: "p:alpha/code/alpha/a" },
    ],
    keys: ["w:alpha/b", "p:alpha/code/alpha/a"],
    sortableIds: ["sidebar-worktree:alpha:/code/alpha/b", "sidebar-worktree:alpha:/code/alpha/a"],
    ...overrides,
  };
}

beforeEach(() => {
  localStorage.clear();
});

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

describe("classifyWorktreeOrderError", () => {
  it("classifies old-daemon HTTP 404 fallback and explicit upgrade codes as unsupported", () => {
    expect(classifyWorktreeOrderError(new LaneLifecycleError("not found", { status: 404, fromHttpFallback: true }))).toBe("unsupported");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("upgrade", { code: "DAEMON_UPGRADE_REQUIRED" }))).toBe("unsupported");
    expect(classifyWorktreeOrderError({ code: "HUB_FEATURE_NOT_COMPILED" })).toBe("unsupported");
    // Direct IPC 404 (not HTTP fallback) is rejected rather than silently downgraded to local fallback.
    expect(classifyWorktreeOrderError(new LaneLifecycleError("not found", { status: 404, fromHttpFallback: false }))).toBe("rejected");
  });

  it("classifies standby, unavailable, timeout, network, and 5xx errors as retrying", () => {
    expect(classifyWorktreeOrderError(new TimeoutError("timed out", 1000))).toBe("retrying");
    expect(classifyWorktreeOrderError(new TypeError("Failed to fetch"))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("standby", { code: "SUPERVISOR_STANDBY" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("down", { code: "SUPERVISOR_UNAVAILABLE" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("outdated", { code: "SUPERVISOR_HOLDER_OUTDATED" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("unreachable", { code: "SUPERVISOR_HOLDER_UNREACHABLE" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("not hosted", { code: "SUPERVISOR_NOT_HOSTED" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("busy", { code: "DAEMON_BUSY" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("retiring", { code: "DAEMON_RETIRING" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("limited", { code: "RATE_LIMITED" }))).toBe("retrying");
    expect(classifyWorktreeOrderError(new LaneLifecycleError("server", { status: 503 }))).toBe("retrying");
    expect(classifyWorktreeOrderError({ code: "SUPERVISOR_STANDBY" })).toBe("retrying");
  });

  it("classifies 4xx validation errors and untyped errors as rejected", () => {
    expect(classifyWorktreeOrderError(new LaneLifecycleError("bad key", { status: 400 }))).toBe("rejected");
    expect(classifyWorktreeOrderError(new Error("offline"))).toBe("rejected");
  });
});

describe("per-group durable outbox storage & CAS", () => {
  it("stores one independent key per group and persists/reloads cleanly", () => {
    const alpha = createOutboxEntry(sampleIntent({ groupId: "alpha", sectionId: "alpha" }));
    const beta = createOutboxEntry(sampleIntent({
      groupId: "beta",
      sectionId: "beta",
      keys: ["p:beta/code/beta"],
      sortableIds: ["sidebar-worktree:beta:/code/beta"],
    }));

    writeWorktreeOrderOutboxEntry(alpha);
    writeWorktreeOrderOutboxEntry(beta);

    expect(localStorage.getItem(worktreeOrderOutboxStorageKey("alpha"))).not.toBeNull();
    expect(localStorage.getItem(worktreeOrderOutboxStorageKey("beta"))).not.toBeNull();
    expect(readWorktreeOrderOutboxEntry("alpha")).toEqual(alpha);
    expect(loadWorktreeOrderOutbox()).toEqual({ alpha, beta });
  });

  it("uses UUID writeId CAS so a stale flush cannot delete or overwrite a newer drag from another window", () => {
    const drag1 = createOutboxEntry(sampleIntent());
    const drag2 = createOutboxEntry(sampleIntent({ keys: ["p:alpha/code/alpha/a", "w:alpha/b"] }));
    expect(drag1.writeId).not.toBe(drag2.writeId);

    writeWorktreeOrderOutboxEntry(drag1);
    // Window B overwrites alpha with drag2 before Window A's drag1 flush finishes.
    writeWorktreeOrderOutboxEntry(drag2);

    // Window A tries to remove or mark drag1 -> rejected by CAS.
    expect(removeWorktreeOrderOutboxEntryIfMatches("alpha", drag1.writeId)).toBe(false);
    expect(updateWorktreeOrderOutboxEntryIfMatches("alpha", drag1.writeId, { status: "retrying" })).toBeNull();
    expect(readWorktreeOrderOutboxEntry("alpha")).toEqual(drag2);

    // Matching writeId succeeds.
    const updated = updateWorktreeOrderOutboxEntryIfMatches("alpha", drag2.writeId, { status: "rejected", lastError: "bad" });
    expect(updated?.status).toBe("rejected");
    expect(clearRejectedWorktreeOrderOutboxEntry("alpha")).toBe(true);
    expect(readWorktreeOrderOutboxEntry("alpha")).toBeNull();
  });

  it("notifies listeners on local writes and cross-window storage events", () => {
    const listener = vi.fn();
    const unsubscribe = subscribeWorktreeOrderOutbox(listener);
    const entry = createOutboxEntry(sampleIntent());
    writeWorktreeOrderOutboxEntry(entry);
    expect(listener).toHaveBeenCalledTimes(1);

    window.dispatchEvent(new StorageEvent("storage", { key: worktreeOrderOutboxStorageKey("alpha") }));
    expect(listener).toHaveBeenCalledTimes(2);

    // Unrelated storage key does not trigger listener.
    window.dispatchEvent(new StorageEvent("storage", { key: "ferryx.unrelated" }));
    expect(listener).toHaveBeenCalledTimes(2);

    unsubscribe();
  });

  it("falls back to memory without throwing when storage throws, and does not poison normal localStorage tests", () => {
    const throwingStorage = {
      length: 0,
      clear: () => { throw new Error("quota"); },
      getItem: () => { throw new Error("quota"); },
      key: () => { throw new Error("quota"); },
      removeItem: () => { throw new Error("quota"); },
      setItem: () => { throw new Error("quota"); },
    } satisfies Storage;

    const entry = createOutboxEntry(sampleIntent());
    expect(() => writeWorktreeOrderOutboxEntry(entry, throwingStorage)).not.toThrow();
    expect(readWorktreeOrderOutboxEntry("alpha", throwingStorage)).toEqual(entry);
    expect(loadWorktreeOrderOutbox(throwingStorage)).toEqual({ alpha: entry });

    // Clean up memory fallback via CAS delete so other tests stay isolated, and verify normal
    // localStorage never reads from memoryFallback when localStorage itself works.
    expect(loadWorktreeOrderOutbox()).toEqual({});
    expect(removeWorktreeOrderOutboxEntryIfMatches("alpha", entry.writeId, throwingStorage)).toBe(true);
    expect(readWorktreeOrderOutboxEntry("alpha", throwingStorage)).toBeNull();
  });
});

describe("dynamic re-projection onto keyFormat 2 & overlay", () => {
  const groups: Pick<ProjectGroup, "groupId" | "primaryProject" | "memberProjects">[] = [{
    groupId: "alpha",
    primaryProject: { workspaceId: "alpha", repoRoot: "/code/alpha", gitRoot: "/code/alpha" },
    memberProjects: [
      { workspaceId: "alpha", repoRoot: "/code/alpha", gitRoot: "/code/alpha" },
      { workspaceId: "daemon:pro", repoRoot: "/pro/alpha", gitRoot: "/pro/alpha" },
    ],
  }];

  it("re-projects legacy offline rows onto qualified keyFormat 2 keys and filters archived rows", () => {
    const offlineEntry = createOutboxEntry({
      groupId: "alpha",
      sectionId: "alpha",
      rows: [
        { worktreePath: "/pro/alpha/feat", rowWorkspaceId: "daemon:pro", branch: "ferryx/alpha-pro/feat", fallbackKey: "w:alpha-pro/feat" },
        { worktreePath: "/code/alpha", rowWorkspaceId: "alpha", branch: "main", fallbackKey: "p:alpha/code/alpha" },
        { worktreePath: "/code/alpha/old", rowWorkspaceId: "alpha", branch: "ferryx/alpha/old", fallbackKey: "w:alpha/old" },
      ],
      keys: ["w:alpha/feat", "p:alpha/code/alpha", "w:alpha/old"],
      sortableIds: [],
    });

    const ownerOf: LaneOwnerOf = (workspaceId) =>
      workspaceId === "daemon:pro"
        ? { machineId: "mach-pro", workspaceId: "alpha-pro" }
        : workspaceId === "alpha"
          ? { machineId: "mach-air", workspaceId: "alpha" }
          : null;

    const projected = projectOutboxEntry(offlineEntry, groups, ownerOf, {
      "w:mach-air~alpha/old": "archived",
    });

    expect(projected.sectionId).toBe("mach-air~alpha");
    expect(projected.keys).toEqual([
      "w:mach-pro~alpha-pro/feat",
      "p:mach-air~alpha/code/alpha",
    ]);

    const overlay = overlayOutboxOnLaneOrder(
      { "mach-air~alpha": ["p:mach-air~alpha/code/alpha", "w:mach-pro~alpha-pro/feat"] },
      { alpha: offlineEntry },
      groups,
      ownerOf,
      { "w:mach-air~alpha/old": "archived" },
    );
    expect(overlay?.["mach-air~alpha"]).toEqual([
      "w:mach-pro~alpha-pro/feat",
      "p:mach-air~alpha/code/alpha",
    ]);
  });

  it("preserves custom-prefix managed worktreeSlug during re-projection", () => {
    const entry = createOutboxEntry({
      groupId: "alpha",
      sectionId: "alpha",
      rows: [
        { worktreePath: "/code/alpha/.ferryx-worktrees/alpha/custom", rowWorkspaceId: "alpha", worktreeSlug: "custom", branch: "team/alpha/custom", fallbackKey: "w:alpha/custom" },
      ],
      keys: ["w:alpha/custom"],
      sortableIds: [],
    });
    const ownerOf: LaneOwnerOf = () => ({ machineId: "mach-air", workspaceId: "alpha" });
    expect(projectOutboxEntry(entry, groups, ownerOf)).toEqual({
      sectionId: "mach-air~alpha",
      keys: ["w:mach-air~alpha/custom"],
    });
  });

  it("surfaces distinct alert copy for rejected vs retrying entries and executes flush lock cleanly", async () => {
    const pending = createOutboxEntry(sampleIntent(), "pending");
    const retrying = createOutboxEntry(sampleIntent(), "retrying");
    const rejected = createOutboxEntry(sampleIntent(), "rejected");
    expect(worktreeOrderAlertText({ alpha: pending })).toBeNull();
    expect(worktreeOrderAlertText({ alpha: retrying })).toContain("saved locally");
    expect(worktreeOrderAlertText({ alpha: rejected })).toContain("temporary");

    const request = vi.fn(async (_name: string, fn: () => Promise<string>) => fn());
    const locks = { request: request as unknown as LockManager["request"] };
    expect(await withWorktreeOrderFlushLock(async () => "ok", locks)).toBe("ok");
    expect(request).toHaveBeenCalledTimes(1);
    expect(await withWorktreeOrderFlushLock(async () => "fallback", null)).toBe("fallback");

    // A rejection thrown by `work()` itself must rethrow and NEVER re-run `work()` without the lock.
    const failingWork = vi.fn(async () => { throw new Error("boom"); });
    await expect(withWorktreeOrderFlushLock(failingWork, locks)).rejects.toThrow("boom");
    expect(failingWork).toHaveBeenCalledTimes(1);
  });

  it("returns laneOrder reference unchanged when outbox is empty and orders merged entries by updatedAtMs", () => {
    const confirmed = { "mach-air~alpha": ["a", "b"] };
    expect(overlayOutboxOnLaneOrder(confirmed, {}, groups)).toBe(confirmed);

    const older = createOutboxEntry(
      sampleIntent({ groupId: "daemon:pro", sectionId: "daemon:pro", rows: [], keys: ["old-1", "old-2"] }),
      "retrying",
      1_000,
    );
    const newer = createOutboxEntry(
      sampleIntent({ groupId: "alpha", sectionId: "alpha", rows: [], keys: ["new-1", "new-2"] }),
      "retrying",
      2_000,
    );
    const ownerOf: LaneOwnerOf = (ws) =>
      ws === "alpha" ? { machineId: "mach-air", workspaceId: "alpha" } : { machineId: "mach-pro", workspaceId: "alpha" };

    // Put `newer` before `older` in the object map to prove updatedAtMs (not key order) wins.
    const overlaid = overlayOutboxOnLaneOrder(confirmed, { alpha: newer, "daemon:pro": older }, groups, ownerOf);
    expect(overlaid?.["mach-air~alpha"]).toEqual(["new-1", "new-2"]);
  });
});
