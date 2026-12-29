import { describe, expect, it } from "vitest";

import { buildWorktreeRowActions, laneActionForRowActionId } from "./worktreeRowActions";

describe("worktreeRowActions", () => {
  it("builds the shared action table with desktop reveal and lane undo actions", () => {
    const actions = buildWorktreeRowActions({
      isRemote: false,
      isPaired: false,
      isDisabled: false,
      hasBranch: true,
      canResetAgentState: true,
      canLaneAction: true,
      laneState: "snoozed",
      canDelete: true,
      deleteLabel: "Delete Worktree",
      includeReveal: true,
      revealLabel: "Reveal in Finder",
    });

    expect(actions.map((a) => a.id)).toEqual([
      "reveal",
      "copy-path",
      "copy-branch",
      "reset-agent-state",
      "lane-pin-toggle",
      "lane-activate",
      "lane-settle",
      "lane-snooze",
      "lane-archive",
      "delete",
    ]);
    expect(actions.find((a) => a.id === "lane-snooze")?.enabled).toBe(false);
    expect(actions.find((a) => a.id === "lane-activate")?.enabled).toBe(true);
    expect(actions.find((a) => a.id === "delete")?.destructive).toBe(true);
  });

  it("omits reveal on phone and maps lane action ids", () => {
    const actions = buildWorktreeRowActions({
      isRemote: true,
      isPaired: false,
      isDisabled: false,
      hasBranch: true,
      canResetAgentState: false,
      canLaneAction: true,
      laneState: "pinned",
      canDelete: false,
      deleteLabel: "Delete Worktree",
      includeOpen: true,
      includeReveal: false,
      omitDeleteWhenDisabled: true,
    });

    expect(actions.some((a) => a.id === "reveal")).toBe(false);
    expect(actions.some((a) => a.id === "delete")).toBe(false);
    expect(actions[0]?.id).toBe("open");
    expect(laneActionForRowActionId("lane-pin-toggle", "pinned")).toBe("activate");
    expect(laneActionForRowActionId("lane-pin-toggle", "active")).toBe("pin");
    expect(laneActionForRowActionId("lane-settle", "active")).toBe("settle");
    expect(laneActionForRowActionId("lane-snooze", "active")).toBe("snooze");
    expect(laneActionForRowActionId("lane-archive", "active")).toBe("archive");
  });
});
