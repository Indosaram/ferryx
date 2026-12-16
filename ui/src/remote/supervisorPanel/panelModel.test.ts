import { describe, expect, it } from "vitest";

import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { applyPanelEvent as canonicalApplyPanelEvent } from "../../lib/supervisorPanel/model";
import { clockTime } from "../../lib/supervisorPanel/timeFormat";
import { applyLaneLifecycleModel, applyPanelEvent, orderedOptions, panelSections, parsePanelFrame, sessionTriageChips, statusLine } from "./panelModel";
import { sidebarModelFixture } from "../remoteSidebarTestUtils";
import type { LaneLifecycleModel, LaneLifecycleView } from "../../lib/sidebarPersistence";
import type { SidebarWorktreeNode } from "../../components/sidebar/sidebarModel";

describe("panelModel", () => {
  it("folds frames with the one canonical reducer", () => {
    expect(applyPanelEvent).toBe(canonicalApplyPanelEvent);
  });

  it("puts the recommended option first and keeps the others in order", () => {
    const prompt = panelSnapshotFixture.decisions[1].prompt;
    expect(orderedOptions(prompt, 2).map((option) => option.index)).toEqual([2, 0, 1]);
  });

  it("places each session in one section only", () => {
    const sections = panelSections(panelSnapshotFixture);
    const listed = sections.sessions.map((session) => session.sessionRef);
    expect(listed).toEqual(["omarchy:notes", "mac:wtlist"]);
  });

  it("never reports an all-clear while a blocked lane is waiting, and says when it is judging", () => {
    const blocked: PanelSnapshot = {
      ...panelSnapshotFixture,
      decisions: [],
      handling: [],
      sessions: [
        {
          ...panelSnapshotFixture.sessions[0],
          sessionRef: "omarchy:blocked",
          state: "blocked",
          stale: false,
          pendingPrompt: null,
        },
      ],
    };
    expect(statusLine(blocked)).toBe("1 lane is waiting for you.");
    const judging: PanelSnapshot = {
      ...blocked,
      sessions: [
        {
          ...blocked.sessions[0],
          pendingPrompt: {
            promptId: "p-1",
            kind: "question",
            question: "Ship it?",
            command: null,
            options: ["Yes", "No"],
            screenRevision: "rev-1",
          },
        },
      ],
    };
    expect(statusLine(judging)).toBe("1 lane is waiting for you. The supervisor is still deciding.");
  });

  it("parses panel frames from text and ignores other frames", () => {
    expect(parsePanelFrame(JSON.stringify({ type: "panel.decision", sessionRef: "mac:relay", decision: null }))).toEqual({
      type: "panel.decision",
      sessionRef: "mac:relay",
      decision: null,
    });
    expect(parsePanelFrame(JSON.stringify({ type: "supervisorChanged" }))).toBeNull();
    expect(parsePanelFrame("not json")).toBeNull();
  });

  // Deleting this test leaves the sibling wire contract and old/unknown-frame safety unguarded;
  // a new frame could break the phone's fleet panel or accept an incomplete lifecycle model.
  it("accepts lifecycle models without changing the fleet snapshot and ignores unknown or older shapes", () => {
    const event: PanelEvent = { type: "panel.lanes", model: { sections: [], revision: 0 } };
    expect(parsePanelFrame(JSON.stringify(event))).toEqual(event);
    expect(applyPanelEvent(panelSnapshotFixture, event)).toBe(panelSnapshotFixture);
    expect(parsePanelFrame({ type: "panel.lanes", rows: [] })).toBeNull();
    expect(parsePanelFrame({ type: "panel.lanes", model: { sections: [null], revision: 0 } })).toBeNull();
    expect(parsePanelFrame({ type: "panel.future", model: {} })).toBeNull();
    expect(applyPanelEvent(panelSnapshotFixture, { type: "panel.future" } as unknown as PanelEvent)).toBe(panelSnapshotFixture);
    const prs: PanelEvent = { type: "panel.prs", lane: { prs: [], outage: null, refreshedAtMs: 1 } };
    expect(parsePanelFrame(prs)).toEqual(prs);
  });

  it("removes a resolved decision and moves a finished action from handling to the log", () => {
    const resolved = applyPanelEvent(panelSnapshotFixture, { type: "panel.decision", sessionRef: "mac:relay", decision: null });
    expect(resolved.decisions.map((decision) => decision.sessionRef)).toEqual(["win:roblox"]);
    const live = panelSnapshotFixture.handling[0];
    const action = { ...live, live: false, updatedAtMs: live.updatedAtMs + 1 };
    const done: PanelSnapshot = applyPanelEvent(panelSnapshotFixture, { type: "panel.action", action });
    expect(done.handling).toHaveLength(0);
    expect(done.log[0].id).toBe(action.id);
  });

  it("shows a session snooze, the canonical delivery state and a held unknown draft on a phone row", () => {
    const base = panelSnapshotFixture.sessions[0];
    const now = base.updatedAtMs;
    const snoozed = sessionTriageChips(
      {
        ...base,
        snoozeUntilMs: now + 60_000,
        draftHeld: true,
        deliveryState: JSON.stringify({ state: "queued", reason: "HUMAN_DRAFT_UNKNOWN", draftRequestId: "send-1" }),
      },
      now,
    );
    expect(snoozed).toEqual({
      snoozedLabel: `Snoozed until ${clockTime(now + 60_000)}`,
      delivery: { tone: "queued", label: "queued(draft held)", resendAllowed: false },
      heldDraft: { unknown: true, draftRequestId: "send-1" },
    });
    const offline = sessionTriageChips({ ...base, snoozeUntilMs: now - 1, deliveryState: "OFFLINE_OR_THROTTLED" }, now);
    expect(offline.snoozedLabel).toBeNull();
    expect(offline.delivery?.label).toBe("queued(offline)");
    expect(offline.heldDraft).toBeNull();
    const unknown = sessionTriageChips({ ...base, deliveryState: "OPERATION_OUTCOME_UNKNOWN" }, now);
    expect(unknown.delivery).toMatchObject({ tone: "unknown", resendAllowed: false });
  });
});

describe("panelModel lane keys", () => {
  const view = (worktreeKey: string, workspaceId: string): LaneLifecycleView => ({
    worktreeKey, workspaceId, worktreePath: "/fixture/ws/root", state: "pinned", effectiveState: "pinned",
    pinnedTabs: [], snoozedUntil: null, position: 0, revision: 1, updatedAt: "2026-12-16T00:00:00Z",
  });
  // An older snapshot row: no published key, but it names its machine.
  const sidebar = () => {
    const model = sidebarModelFixture([{ workspaceId: "ws", slug: null }]);
    const { lifecycleKey: _published, ...node } = model.projects[0]!.worktrees[0]!;
    model.projects[0]!.worktrees[0] = { ...node, machineKey: "machine:mach-pro" } as unknown as SidebarWorktreeNode;
    return model;
  };

  it("builds the qualified key for a frame from a key-format-2 holder", () => {
    const frame: LaneLifecycleModel = { sections: [{ workspaceId: "mach-pro~ws", rows: [view("p:mach-pro~ws/fixture/ws/root", "mach-pro~ws")] }], revision: 1, keyFormat: 2 };
    const row = applyLaneLifecycleModel(sidebar(), frame).projects[0]!.worktrees[0]!;
    expect(row).toMatchObject({ lifecycleKey: "p:mach-pro~ws/fixture/ws/root", lifecycle: "pinned" });
  });

  it("keeps the legacy key for a frame without keyFormat", () => {
    const frame: LaneLifecycleModel = { sections: [{ workspaceId: "ws", rows: [view("p:ws/fixture/ws/root", "ws")] }], revision: 1 };
    const row = applyLaneLifecycleModel(sidebar(), frame).projects[0]!.worktrees[0]!;
    expect(row).toMatchObject({ lifecycleKey: "p:ws/fixture/ws/root", lifecycle: "pinned" });
  });

  it("keeps a published qualified key as it is", () => {
    const model = sidebarModelFixture([{ workspaceId: "ws", slug: "lane", machineId: "mach-pro" }]);
    const frame: LaneLifecycleModel = { sections: [{ workspaceId: "mach-pro~ws", rows: [view("w:mach-pro~ws/lane", "mach-pro~ws")] }], revision: 1, keyFormat: 2 };
    expect(applyLaneLifecycleModel(model, frame).projects[0]!.worktrees[0]).toMatchObject({ lifecycleKey: "w:mach-pro~ws/lane", lifecycle: "pinned" });
  });
});
