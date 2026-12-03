// Older desktops publish `signals.attentionRows`; a current desktop has no Inbox and sends none.
// The remote loader still validates them. Nothing renders them any more: this guards only the wire.
import { describe, expect, it } from "vitest";

import { PUBLISHED_ATTENTION_ROWS_CAP, sidebarSessionSignals } from "../components/sidebar/sidebarSessionSignals";
import type { AttentionRow } from "../features/ferryx/attention/attentionModel";
import { loadRemoteSidebar } from "./remoteSidebarSource";
import { sidebarModelFixture } from "./remoteSidebarTestUtils";

const ROWS = [{ workspaceId: "ws-ferryx", slug: "main", label: "main", projectLabel: "ferryx" }];
const row = (id: string): AttentionRow =>
  ({ id, revision: 1, workspaceId: "ws-ferryx", sessionId: `s-${id}`, state: "done", who: `Agent ${id}`, location: "ws-ferryx", at: 1 });

async function load(wireModel: unknown) {
  const body = new TextEncoder().encode(JSON.stringify({ model: wireModel }));
  return loadRemoteSidebar(async () => ({ status: 200, body }) as never);
}

describe("published attention rows on the wire", () => {
  it("publishes the desktop's first 50 rows, which the remote's validator accepts", async () => {
    const many = Array.from({ length: 60 }, (_, i) => row(`r${i}`));
    const built = sidebarModelFixture(ROWS);
    const res = await load({ ...built, signals: sidebarSessionSignals(built, { attentionRows: many }) });

    expect(res.kind === "ok" && res.model.source).toBe("desktop");
    const rows = res.kind === "ok" ? res.model.signals?.attentionRows : undefined;
    expect(rows).toEqual(many.slice(0, PUBLISHED_ATTENTION_ROWS_CAP));
    expect(PUBLISHED_ATTENTION_ROWS_CAP).toBe(50);
  });

  it("does not trust a snapshot whose backendSessionId is not a string", async () => {
    const built = sidebarModelFixture(ROWS);
    const wire = { ...built, signals: { unreadWorktreePaths: {}, agentStateByPath: {}, attentionRows: [{ ...row("x"), backendSessionId: 7 }] } };
    const res = await load(wire);

    // A malformed published model is replaced by the machine's own inventory model.
    expect(res.kind === "ok" && res.model.source).not.toBe("desktop");
  });

  it("accepts the failure counts a current desktop publishes", async () => {
    const built = sidebarModelFixture(ROWS);
    const summary = { workingCount: 0, waitingCount: 0, doneCount: 0, runningCount: 0, hasWorking: false, hasWaiting: false, hasDone: false, hasUnread: false, failedCount: 1, hasFailed: true, outcome: "error" as const };
    const res = await load({ ...built, signals: { ...built.signals, activityByWorktreePath: { [built.projects[0]!.worktrees[0]!.path]: summary } } });

    expect(res.kind).toBe("ok");
    expect(res.kind === "ok" ? res.model.signals?.activityByWorktreePath : undefined).toEqual({ [built.projects[0]!.worktrees[0]!.path]: summary });
  });

  it.each([
    { label: "without either field", extra: {} },
    { label: "with only failedCount", extra: { failedCount: 0 } },
    { label: "with only hasFailed", extra: { hasFailed: false } },
  ])("accepts a legacy activity summary %s", async ({ extra }) => {
    const built = sidebarModelFixture(ROWS);
    const legacy = { workingCount: 0, waitingCount: 0, doneCount: 1, runningCount: 0, hasWorking: false, hasWaiting: false, hasDone: true, hasUnread: false, ...extra };
    const res = await load({ ...built, signals: { ...built.signals, activityByWorktreePath: { [built.projects[0]!.worktrees[0]!.path]: legacy } } });

    expect(res.kind).toBe("ok");
    expect(res.kind === "ok" && res.model.source).toBe("desktop");
  });

  it("still rejects a summary whose failure count is not a number", async () => {
    const built = sidebarModelFixture(ROWS);
    const broken = { workingCount: 0, waitingCount: 0, doneCount: 0, runningCount: 0, hasWorking: false, hasWaiting: false, hasDone: false, hasUnread: false, failedCount: "one" };
    const res = await load({ ...built, signals: { ...built.signals, activityByWorktreePath: { [built.projects[0]!.worktrees[0]!.path]: broken } } });

    expect(res.kind === "ok" && res.model.source).not.toBe("desktop");
  });
});
