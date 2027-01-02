import { describe, expect, it } from "vitest";

import { normalizeGoal, type GoalBlock } from "../unifiedSupervisor";
import { describeGoalBlock } from "./goalBlocks";

function sampleGoalPayload(extra: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    goalId: "g-1",
    supervisorId: "sv-1",
    projectId: "p-1",
    laneKey: "sv-1",
    title: "Ship release",
    runState: "awaiting_owner",
    stateDetail: "Needs decision",
    revision: 3,
    pendingWaits: [],
    nextTrigger: null,
    updatedAt: "2026-12-31T00:00:00Z",
    mode: null,
    turnLimit: null,
    turnsUsed: null,
    grant: ["edit", "test"],
    ...extra,
  };
}

describe("goalBlocks", () => {
  it("decodes a goal receipt without blocks as undefined", () => {
    const goal = normalizeGoal(sampleGoalPayload());
    expect(goal).not.toBeNull();
    expect(goal?.blocks).toBeUndefined();
    expect(describeGoalBlock(goal?.blocks)).toBeNull();
  });

  it("decodes a goal receipt with an unknown block kind and returns null from describeGoalBlock", () => {
    const goal = normalizeGoal(
      sampleGoalPayload({
        blocks: [
          {
            kind: "future_unknown_kind",
            releaser: "owner",
            sinceMs: 1700000000000,
            actions: ["approve"],
          },
        ],
      }),
    );
    expect(goal?.blocks).toHaveLength(1);
    expect(goal?.blocks?.[0]?.kind).toBe("future_unknown_kind");
    expect(describeGoalBlock(goal?.blocks)).toBeNull();
  });

  it("picks the first block, formats the stop line, and filters to known actions", () => {
    const blocks: GoalBlock[] = [
      {
        kind: "worker_question",
        releaser: "owner",
        sinceMs: 1700000000000,
        limitMs: 900000,
        actions: ["answer", "unknown_op", "cancel", "answer"],
      },
      {
        kind: "host_unreachable",
        releaser: "host",
        sinceMs: 1700000001000,
        actions: ["map_host"],
      },
    ];
    const summary = describeGoalBlock(blocks);
    expect(summary).not.toBeNull();
    expect(summary?.kind).toBe("worker_question");
    expect(summary?.line).toBe("stopped because the worker asked a question, waiting for you");
    expect(summary?.actions).toEqual(["answer", "cancel"]);
    expect(summary?.limitMs).toBe(900000);
  });

  it("returns null for an empty block list", () => {
    expect(describeGoalBlock([])).toBeNull();
    expect(describeGoalBlock(null)).toBeNull();
  });
});
