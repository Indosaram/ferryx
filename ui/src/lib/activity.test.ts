import { describe, expect, it } from "vitest";

import {
  combineActivitySummaries,
  resolveActivityIndicator,
  summarizeActivities,
  type ActivitySummary,
  type TerminalActivity,
} from "./activity";

describe("activity summaries", () => {
  it("accepts optional action, summary and held draft metadata without changing attention", () => {
    const legacy: TerminalActivity = { state: "done", title: "Finished", isAgent: true };
    const extended: TerminalActivity = {
      ...legacy, lastAction: "answered", summaryText: "Ready", summaryUpdatedAtMs: 30, draftHeld: true,
    };
    expect(summarizeActivities([extended])).toEqual(summarizeActivities([legacy]));
    expect(JSON.parse(JSON.stringify(extended))).toEqual(extended);
  });

  it("deduplicates display semantics into working/waiting/done counts", () => {
    const summary = summarizeActivities([
      { state: "working", title: "omo working", isAgent: true },
      { state: "working", title: "codex working", isAgent: true },
      { state: "waiting", title: "claude needs input", isAgent: true },
      { state: "done", title: "aider done", isAgent: true },
    ]);

    expect(summary).toEqual({
      workingCount: 2,
      waitingCount: 1,
      doneCount: 1,
      failedCount: 0,
      runningCount: 2,
      hasWorking: true,
      hasWaiting: true,
      hasDone: true,
      hasUnread: false,
      hasFailed: false,
    });
  });

  it("uses waiting > working > failed > completion > bell precedence", () => {
    const base: ActivitySummary = {
      workingCount: 1,
      waitingCount: 1,
      doneCount: 1,
      runningCount: 1,
      hasWorking: true,
      hasWaiting: true,
      hasDone: true,
      hasUnread: true,
    };
    expect(resolveActivityIndicator(base)).toBe("waiting");
    expect(resolveActivityIndicator({ ...base, waitingCount: 0, hasWaiting: false })).toBe("working");
    expect(resolveActivityIndicator({ ...base, hasWaiting: false, hasWorking: false, hasFailed: true })).toBe("failed");
    expect(resolveActivityIndicator({ ...base, hasWaiting: false, hasWorking: false })).toBe("done");
    // Live work with no unseen completion: spinner.
    expect(
      resolveActivityIndicator({
        ...base,
        waitingCount: 0,
        hasWaiting: false,
        doneCount: 0,
        hasDone: false,
        hasUnread: false,
      }),
    ).toBe("working");
    // Completion-only, already acknowledged: quiet done dot.
    expect(
      resolveActivityIndicator({
        ...base,
        waitingCount: 0,
        hasWaiting: false,
        workingCount: 0,
        runningCount: 0,
        hasWorking: false,
        hasUnread: false,
      }),
    ).toBe("done");
  });

  it("keeps a seen completion below live work", () => {
    expect(
      resolveActivityIndicator({
        workingCount: 1,
        waitingCount: 0,
        doneCount: 0,
        runningCount: 1,
        hasWorking: true,
        hasWaiting: false,
        hasDone: false,
        hasUnread: false,
      }),
    ).toBe("working");
  });

  it("combines child summaries without losing unread attention", () => {
    const combined = combineActivitySummaries([
      summarizeActivities([{ state: "working", title: "one", isAgent: true }]),
      summarizeActivities([{ state: "done", title: "two", isAgent: true }], true),
    ]);
    expect(combined.workingCount).toBe(1);
    expect(combined.doneCount).toBe(1);
    expect(combined.runningCount).toBe(1);
    expect(combined.hasUnread).toBe(true);
    expect(resolveActivityIndicator(combined)).toBe("working");
  });

  it("counts failure separately from input prompts and preserves it when combining", () => {
    const failed = summarizeActivities([{ state: "done", title: "failed", isAgent: true, failed: true, outcome: "error" }]);
    expect(failed).toMatchObject({ failedCount: 1, hasFailed: true, waitingCount: 0 });
    expect(resolveActivityIndicator(failed)).toBe("failed");
    expect(combineActivitySummaries([failed])).toMatchObject({ failedCount: 1, hasFailed: true });
    const prompt = summarizeActivities([{ state: "waiting", title: "retry?", isAgent: true, failed: true, outcome: "error", kind: "question" }]);
    expect(prompt).toMatchObject({ failedCount: 1, waitingCount: 1 });
    expect(resolveActivityIndicator(prompt)).toBe("waiting");
    const error = summarizeActivities([{ state: "done", title: "error", isAgent: true, outcome: "error", attention: { group: "needsYou" } }]);
    expect(error).toMatchObject({ failedCount: 1, waitingCount: 0 });
    expect(resolveActivityIndicator(error)).toBe("failed");
    expect(summarizeActivities([])).toMatchObject({ failedCount: 0, hasFailed: false });
    expect(combineActivitySummaries([])).toMatchObject({ failedCount: 0, hasFailed: false });
  });

  it("picks the highest precedence agentType (waiting > working > done) and returns undefined when none carry one", () => {
    const mixed = summarizeActivities([
      { state: "done", title: "done agent", isAgent: true, agentType: "aider" },
      { state: "working", title: "working agent", isAgent: true, agentType: "codex" },
      { state: "waiting", title: "waiting agent", isAgent: true, agentType: "omo" },
    ]);
    expect(mixed.agentType).toBe("omo");

    const tiesFirstWins = summarizeActivities([
      { state: "working", title: "first working", isAgent: true, agentType: "first" },
      { state: "working", title: "second working", isAgent: true, agentType: "second" },
    ]);
    expect(tiesFirstWins.agentType).toBe("first");

    const none = summarizeActivities([
      { state: "working", title: "make test", isAgent: false },
    ]);
    expect(none.agentType).toBeUndefined();

    const combined = combineActivitySummaries([
      summarizeActivities([{ state: "working", title: "working", isAgent: true, agentType: "worker" }]),
      summarizeActivities([{ state: "waiting", title: "waiting", isAgent: true, agentType: "waiter" }]),
    ]);
    expect(combined.agentType).toBe("waiter");
  });
});
