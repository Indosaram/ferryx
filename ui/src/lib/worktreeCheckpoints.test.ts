import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const coreMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => true),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: coreMocks.invoke,
  isTauri: coreMocks.isTauri,
}));

import { WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY } from "./storageKeys";
import {
  createWorktreeCheckpoint,
  deleteWorktreeCheckpoint,
  listWorktreeCheckpoints,
  restoreWorktreeCheckpoint,
  type WorktreeCheckpoint,
  type WorktreeCheckpointRestoreResult,
} from "./tauri";
import {
  classifyWorktreeCheckpoint,
  formatCheckpointDisplayLabel,
  isLocalManagedWorktree,
  matchCheckpointsToTurns,
  readAutoTurnCheckpointsEnabled,
  writeAutoTurnCheckpointsEnabled,
} from "./worktreeCheckpoints";

function makeCheckpoint(overrides: Partial<WorktreeCheckpoint> = {}): WorktreeCheckpoint {
  const id = overrides.id ?? "1765000000000-abcdef12";
  return {
    id,
    refName: `refs/ferryx/checkpoints/${id}`,
    commitOid: "1111111111111111111111111111111111111111",
    treeOid: "2222222222222222222222222222222222222222",
    parentOid: "3333333333333333333333333333333333333333",
    label: "before refactor",
    createdMs: 1_765_000_000_000,
    worktreePath: "/repo/.ferryx-worktrees/ws-1/feat",
    ...overrides,
  };
}

describe("worktree checkpoint IPC wrappers", () => {
  beforeEach(() => {
    coreMocks.invoke.mockReset();
    coreMocks.isTauri.mockReturnValue(true);
  });

  afterEach(() => {
    window.localStorage.clear();
  });

  it("wires cmd_worktree_checkpoint_{create,list,restore,delete} with typed payloads", async () => {
    const worktree = { wsId: "ws-1", slug: "feat" };
    const created = makeCheckpoint({ label: "milestone" });
    const safety = makeCheckpoint({
      id: "1765000005000-9999aaaa",
      label: `auto-pre-restore:${created.id}`,
      createdMs: 1_765_000_005_000,
    });
    const restoreResult: WorktreeCheckpointRestoreResult = {
      ...created,
      safetyCheckpoint: safety,
    };

    coreMocks.invoke
      .mockResolvedValueOnce(created)
      .mockResolvedValueOnce([created])
      .mockResolvedValueOnce(restoreResult)
      .mockResolvedValueOnce(undefined);

    const c = await createWorktreeCheckpoint({ workspaceId: "proj-1", worktree, label: "milestone" });
    expect(c).toEqual(created);
    expect(coreMocks.invoke).toHaveBeenNthCalledWith(1, "cmd_worktree_checkpoint_create", {
      request: { workspaceId: "proj-1", worktree, label: "milestone" },
    });

    const list = await listWorktreeCheckpoints({ workspaceId: "proj-1", worktree });
    expect(list).toEqual([created]);
    expect(coreMocks.invoke).toHaveBeenNthCalledWith(2, "cmd_worktree_checkpoint_list", {
      request: { workspaceId: "proj-1", worktree },
    });

    const restored = await restoreWorktreeCheckpoint({
      workspaceId: "proj-1",
      worktree,
      refName: created.refName,
    });
    expect(restored.safetyCheckpoint.label).toBe(`auto-pre-restore:${created.id}`);
    expect(coreMocks.invoke).toHaveBeenNthCalledWith(3, "cmd_worktree_checkpoint_restore", {
      request: { workspaceId: "proj-1", worktree, refName: created.refName },
    });

    await deleteWorktreeCheckpoint({ workspaceId: "proj-1", worktree, refName: created.refName });
    expect(coreMocks.invoke).toHaveBeenNthCalledWith(4, "cmd_worktree_checkpoint_delete", {
      request: { workspaceId: "proj-1", worktree, refName: created.refName },
    });
  });

  it("returns empty checkpoint list cleanly outside Tauri", async () => {
    coreMocks.isTauri.mockReturnValue(false);
    const items = await listWorktreeCheckpoints({
      workspaceId: "proj-1",
      worktree: { wsId: "ws-1", slug: "feat" },
    });
    expect(items).toEqual([]);
    expect(coreMocks.invoke).not.toHaveBeenCalled();
  });
});

describe("worktreeCheckpoints helpers", () => {
  afterEach(() => {
    window.localStorage.clear();
  });

  it("distinguishes manual, turn, and pre-restore safety checkpoints", () => {
    const manual = makeCheckpoint({ label: "before refactor" });
    const turn = makeCheckpoint({ label: "turn:claude" });
    const safety = makeCheckpoint({ label: "auto-pre-restore:100-abcdef12" });

    expect(classifyWorktreeCheckpoint(manual)).toBe("manual");
    expect(classifyWorktreeCheckpoint(turn)).toBe("turn");
    expect(classifyWorktreeCheckpoint(safety)).toBe("safety");

    expect(formatCheckpointDisplayLabel(manual)).toBe("before refactor");
    expect(formatCheckpointDisplayLabel(turn)).toBe("claude");
    expect(formatCheckpointDisplayLabel(safety)).toBe("Before restoring 100-abcdef12");
  });

  it("matches automatic turn checkpoints to chat turns without duplicating assignments", () => {
    const turn1 = makeCheckpoint({
      id: "1765000010000-aaaaaaaa",
      label: "turn:claude",
      createdMs: 1_765_000_010_500,
    });
    const turn2 = makeCheckpoint({
      id: "1765000090000-bbbbbbbb",
      label: "turn:t-exact",
      createdMs: 1_765_000_090_000,
    });
    const manual = makeCheckpoint({
      id: "1765000010100-cccccccc",
      label: "manual snapshot",
      createdMs: 1_765_000_010_100,
    });
    const safety = makeCheckpoint({
      id: "1765000010200-dddddddd",
      label: "auto-pre-restore:1765000010000-aaaaaaaa",
      createdMs: 1_765_000_010_200,
    });

    const messages = [
      { id: "m-user-1", role: "user" as const, timestamp: 1_765_000_010_000 },
      { id: "m-asst-1", role: "assistant" as const, timestamp: 1_765_000_011_000 },
      { id: "t-exact", role: "assistant" as const, timestamp: 1_765_000_050_000 },
      { id: "m-unrelated", role: "user" as const, timestamp: 1_765_000_500_000 },
    ];

    const matched = matchCheckpointsToTurns(messages, [turn1, turn2, manual, safety]);
    expect(matched.get("m-user-1")).toEqual(turn1);
    expect(matched.has("m-asst-1")).toBe(false);
    expect(matched.get("t-exact")).toEqual(turn2);
    expect(matched.has("m-unrelated")).toBe(false);
    expect(matched.size).toBe(2);
  });

  it("persists ferryx.worktree.autoTurnCheckpoints defaulting to true", () => {
    expect(WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY).toBe("ferryx.worktree.autoTurnCheckpoints");
    expect(readAutoTurnCheckpointsEnabled()).toBe(true);
    writeAutoTurnCheckpointsEnabled(false);
    expect(window.localStorage.getItem(WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY)).toBe("false");
    expect(readAutoTurnCheckpointsEnabled()).toBe(false);
    writeAutoTurnCheckpointsEnabled(true);
    expect(readAutoTurnCheckpointsEnabled()).toBe(true);
  });

  it("checks local managed worktree eligibility", () => {
    expect(isLocalManagedWorktree("ws-local", { wsId: "ws-1", slug: "feat" })).toBe(true);
    expect(isLocalManagedWorktree("ssh:box:ws", { wsId: "ws-1", slug: "feat" })).toBe(false);
    expect(isLocalManagedWorktree("daemon:peer:ws", { wsId: "ws-1", slug: "feat" })).toBe(false);
    expect(isLocalManagedWorktree("ws-local", null)).toBe(false);
  });
});
