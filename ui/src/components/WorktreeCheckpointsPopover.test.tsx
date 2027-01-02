import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY } from "../lib/storageKeys";
import type { WorktreeCheckpoint, WorktreeCheckpointRestoreResult } from "../lib/tauri";
import type { TerminalSession } from "../lib/types";
import {
  desktopChatTransportFrom,
  type DesktopChatHandlers,
  type DesktopChatPromptRead,
  type DesktopChatResult,
} from "../lib/desktopChat";
import type { ReferenceHistoryPage } from "../remote/chat/referenceTypes";
import { DesktopChatPane } from "./DesktopChatPane";
import {
  TurnRewindButton,
  WorktreeCheckpointsPopover,
  type WorktreeCheckpointsApi,
} from "./WorktreeCheckpointsPopover";

window.HTMLElement.prototype.scrollIntoView = vi.fn();

afterEach(() => {
  cleanup();
  window.localStorage.clear();
});

function makeCheckpoint(overrides: Partial<WorktreeCheckpoint> = {}): WorktreeCheckpoint {
  const id = overrides.id ?? "1765000000000-abcdef12";
  return {
    id,
    refName: `refs/ferryx/checkpoints/${id}`,
    commitOid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    treeOid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    parentOid: "cccccccccccccccccccccccccccccccccccccccc",
    label: "before refactor",
    createdMs: 1_765_000_000_000,
    worktreePath: "/repo/.ferryx-worktrees/ws-1/feat",
    ...overrides,
  };
}

describe("WorktreeCheckpointsPopover", () => {
  const worktree = { wsId: "ws-1", slug: "feat" };

  it("distinguishes manual, turn, and safety snapshots and supports filtering, creating, restoring with safety notice, and deleting", async () => {
    const manual = makeCheckpoint({ id: "100-aaaa1111", label: "stable baseline", createdMs: 1_765_000_010_000 });
    const turn = makeCheckpoint({ id: "200-bbbb2222", label: "turn:claude", createdMs: 1_765_000_020_000 });
    const createdCp = makeCheckpoint({ id: "300-cccc3333", label: "before db migration", createdMs: 1_765_000_030_000 });
    const safetyCp = makeCheckpoint({
      id: "400-dddd4444",
      label: `auto-pre-restore:${manual.id}`,
      createdMs: 1_765_000_040_000,
    });

    let backingList: WorktreeCheckpoint[] = [turn, manual];
    const api: WorktreeCheckpointsApi = {
      list: vi.fn(async () => [...backingList]),
      create: vi.fn(async (req) => {
        expect(req.label).toBe("before db migration");
        backingList = [createdCp, ...backingList];
        return createdCp;
      }),
      restore: vi.fn(async (req): Promise<WorktreeCheckpointRestoreResult> => {
        expect(req.refName).toBe(manual.refName);
        backingList = [safetyCp, ...backingList];
        return { ...manual, safetyCheckpoint: safetyCp };
      }),
      remove: vi.fn(async (req) => {
        backingList = backingList.filter((cp) => cp.refName !== req.refName);
      }),
      setAutoTurnEnabled: vi.fn(async () => undefined),
    };

    const onClose = vi.fn();
    const onRestored = vi.fn();

    render(
      <WorktreeCheckpointsPopover
        workspaceId="proj-1"
        worktree={worktree}
        worktreeLabel="ferryx/ws-1/feat"
        onClose={onClose}
        onRestored={onRestored}
        api={api}
      />,
    );

    const rows = await screen.findAllByTestId("checkpoint-row");
    expect(rows).toHaveLength(2);
    expect(rows[0].getAttribute("data-checkpoint-kind")).toBe("turn");
    expect(within(rows[0]).getByTestId("checkpoint-kind-badge").textContent).toBe("Turn");
    expect(rows[1].getAttribute("data-checkpoint-kind")).toBe("manual");
    expect(within(rows[1]).getByTestId("checkpoint-kind-badge").textContent).toBe("Manual");

    // Filter to Turn snapshots only.
    fireEvent.click(screen.getByTestId("checkpoint-filter-turn"));
    expect(screen.getAllByTestId("checkpoint-row")).toHaveLength(1);
    expect(screen.getByTestId("checkpoint-row").getAttribute("data-checkpoint-kind")).toBe("turn");

    // Back to All, create a labeled manual snapshot.
    fireEvent.click(screen.getByTestId("checkpoint-filter-all"));
    fireEvent.change(screen.getByTestId("checkpoint-label-input"), {
      target: { value: "before db migration" },
    });
    fireEvent.click(screen.getByTestId("checkpoint-create-button"));

    await waitFor(() => expect(screen.getAllByTestId("checkpoint-row")).toHaveLength(3));
    expect(api.create).toHaveBeenCalledTimes(1);

    // Click Restore on the manual baseline row -> confirmation explicitly mentions pre-restore safety snapshot.
    const manualRow = screen
      .getAllByTestId("checkpoint-row")
      .find((el) => el.getAttribute("data-checkpoint-id") === manual.id)!;
    fireEvent.click(within(manualRow).getByTestId("checkpoint-restore-button"));

    const confirmBox = screen.getByTestId("checkpoint-restore-confirm");
    expect(confirmBox.textContent).toContain(`auto-pre-restore:${manual.id}`);
    expect(confirmBox.textContent).toContain("safety snapshot");

    fireEvent.click(screen.getByTestId("checkpoint-restore-confirm-button"));
    await waitFor(() => expect(onRestored).toHaveBeenCalledTimes(1));
    expect(onRestored).toHaveBeenCalledWith(expect.objectContaining({
      id: manual.id,
      safetyCheckpoint: expect.objectContaining({ label: `auto-pre-restore:${manual.id}` }),
    }));

    // List reloads and displays the newly created Safety snapshot badge.
    await waitFor(() => {
      const safetyRow = screen
        .getAllByTestId("checkpoint-row")
        .find((el) => el.getAttribute("data-checkpoint-kind") === "safety");
      expect(safetyRow).toBeTruthy();
      expect(within(safetyRow!).getByTestId("checkpoint-kind-badge").textContent).toBe("Safety");
    });

    // Delete the newly created manual checkpoint.
    const createdRow = screen
      .getAllByTestId("checkpoint-row")
      .find((el) => el.getAttribute("data-checkpoint-id") === createdCp.id)!;
    fireEvent.click(within(createdRow).getByTestId("checkpoint-delete-button"));
    await waitFor(() => expect(api.remove).toHaveBeenCalledWith({
      workspaceId: "proj-1",
      worktree,
      refName: createdCp.refName,
    }));

    // Toggle auto-turn checkpoints switch.
    const toggle = screen.getByTestId("checkpoint-auto-turn-toggle");
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    expect(window.localStorage.getItem(WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY)).toBe("false");
    expect(api.setAutoTurnEnabled).toHaveBeenCalledWith("proj-1", false);
  });

  it("renders TurnRewindButton with pre-restore safety confirmation", async () => {
    const turnCp = makeCheckpoint({ id: "500-eeee5555", label: "turn:claude" });
    const safetyCp = makeCheckpoint({ id: "501-ffff6666", label: `auto-pre-restore:${turnCp.id}` });
    const restoreFn = vi.fn(async (): Promise<WorktreeCheckpointRestoreResult> => ({
      ...turnCp,
      safetyCheckpoint: safetyCp,
    }));
    const onRestored = vi.fn();

    render(
      <TurnRewindButton
        workspaceId="proj-1"
        worktree={worktree}
        checkpoint={turnCp}
        restoreCheckpoint={restoreFn}
        onRestored={onRestored}
      />,
    );

    fireEvent.click(screen.getByTestId("turn-rewind-files-button"));
    const confirm = screen.getByTestId("turn-rewind-confirm");
    expect(confirm.textContent).toContain("safety snapshot");

    fireEvent.click(screen.getByTestId("turn-rewind-confirm-button"));
    await waitFor(() => expect(restoreFn).toHaveBeenCalledWith({
      workspaceId: "proj-1",
      worktree,
      refName: turnCp.refName,
    }));
    expect(onRestored).toHaveBeenCalledTimes(1);
  });

  it("shows Checkpoints button and Rewind files button on matching turn header in DesktopChatPane", async () => {
    const turnTs = 1_765_000_050_000;
    const turnCp = makeCheckpoint({
      id: "600-1234abcd",
      label: "turn:claude",
      createdMs: turnTs + 200,
    });
    const safetyCp = makeCheckpoint({
      id: "601-5678ef90",
      label: `auto-pre-restore:${turnCp.id}`,
      createdMs: turnTs + 5_000,
    });

    const api: WorktreeCheckpointsApi = {
      list: vi.fn(async () => [turnCp]),
      create: vi.fn(async () => turnCp),
      restore: vi.fn(async () => ({ ...turnCp, safetyCheckpoint: safetyCp })),
      remove: vi.fn(async () => undefined),
    };

    const historyPage: ReferenceHistoryPage = {
      source: "claude-transcript",
      availability: "native",
      turns: [
        {
          role: "user",
          id: "turn-1",
          startedAt: new Date(turnTs).toISOString(),
          parts: [{ kind: "text", text: "Refactor auth.rs" }],
        },
        {
          role: "assistant",
          id: "turn-1-reply",
          startedAt: new Date(turnTs + 2_000).toISOString(),
          parts: [{ kind: "text", text: "Done refactoring auth.rs." }],
        },
      ],
      hasMore: false,
      generation: "g1",
    };

    const ok = <T,>(data: T): DesktopChatResult<T> => ({ ok: true, data });
    const noPrompt: DesktopChatPromptRead = { prompt: null, screenRevision: null };
    const handlers: DesktopChatHandlers = {
      history: vi.fn(async () => ok(historyPage)),
      prompt: vi.fn(async () => ok(noPrompt)),
      submit: vi.fn(async () => ok(null)),
      stop: vi.fn(async () => ok(null)),
      answer: vi.fn(async () => ok(null)),
      resolvePrompt: vi.fn(async () => ok(null)),
    };

    const chatSession: TerminalSession = {
      id: "pane-wt-1",
      cwd: "/repo/.ferryx-worktrees/ws-1/feat",
      workspaceId: "proj-1",
      worktree,
      backendSessionId: "be-wt-1",
      lifecycle: "running",
      ownerId: "owner",
      daemonEpoch: "1",
      agentType: "claude",
    };

    render(
      <DesktopChatPane
        session={chatSession}
        visible
        transport={desktopChatTransportFrom(handlers)}
        identity={{ hostId: "local" }}
        pollMs={0}
        checkpointsApi={api}
      />,
    );

    expect(screen.getByTestId("worktree-checkpoints-trigger")).toBeTruthy();

    const rewindBtn = await screen.findByTestId("turn-rewind-files-button");
    expect(rewindBtn.getAttribute("data-checkpoint-id")).toBe(turnCp.id);

    fireEvent.click(rewindBtn);
    fireEvent.click(screen.getByTestId("turn-rewind-confirm-button"));
    await waitFor(() =>
      expect(api.restore).toHaveBeenCalledWith({
        workspaceId: "proj-1",
        worktree,
        refName: turnCp.refName,
      }),
    );
  });
});
