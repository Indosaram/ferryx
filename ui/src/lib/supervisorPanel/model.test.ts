import { describe, expect, it } from "vitest";

import type { ActionEntry, Escalation, FleetSession, PanelEvent, PanelSnapshot, SessionHealth } from "./contract";
import { panelSnapshotFixture } from "./fixtures";
import { buildAllSessionsList } from "./allSessions";
import {
  applyPanelEvent,
  buildPanelView,
  clearUnknownDraftRequest,
  computeSnoozeUntilMs,
  deliveryPill,
  deliveryStateOfRefusal,
  dropTriageRequest,
  formatStatusLine,
  holdItemsOf,
  inboxAnswerRequest,
  isReplyUnverified,
  needsYouCount,
  nextSnoozeWakeMs,
  parseMentions,
  parseMutationFailedEvent,
  parseSessionTriageUndo,
  pruneSettledTriageOverlay,
  sessionTriageRequest,
  undoSessionTriageRequest,
  UNKNOWN_DELIVERY_LABEL,
  withTriageOverlay,
  type TriageOverlayEntry,
} from "./model";

const NOW = Date.UTC(2026, 10, 2, 14, 17, 0);
const START_OF_DAY = Date.UTC(2026, 10, 2);
const MIN = 60_000;
const options = { nowMs: NOW, startOfDayMs: START_OF_DAY };

function fleetSession(overrides: Partial<FleetSession>): FleetSession {
  return {
    sessionRef: "mac:one",
    hostId: "mac",
    hostLabel: "This Mac",
    title: "One",
    cwd: "/work",
    agent: "claude",
    state: "idle",
    stateSource: "provider",
    stateSinceMs: NOW - MIN,
    screenChangedAtMs: NOW - MIN,
    pendingPrompt: null,
    lastAssistantLine: null,
    updatedAtMs: NOW,
    stale: false,
    ...overrides,
  };
}

function withSessions(sessions: FleetSession[]): PanelSnapshot {
  return {
    ...panelSnapshotFixture,
    decisions: [],
    handling: [],
    sessions,
  };
}

describe("supervisor panel view", () => {
  it("shows each session in exactly one section", () => {
    const view = buildPanelView(panelSnapshotFixture, options);
    const refs = [
      ...view.decisions.map((d) => d.sessionRef),
      ...view.handling.map((h) => h.sessionRef),
      ...view.sessions.map((s) => s.sessionRef),
    ];

    expect(refs.sort()).toEqual(
      panelSnapshotFixture.sessions.map((s) => s.sessionRef).sort(),
    );
    expect(new Set(refs).size).toBe(refs.length);
    expect(view.sessions.map((s) => s.sessionRef).sort()).toEqual([
      "mac:wtlist",
      "omarchy:notes",
    ]);
  });

  it("keeps a session single when the feed repeats it", () => {
    const dup = panelSnapshotFixture.sessions[3];
    const view = buildPanelView(
      {
        ...panelSnapshotFixture,
        sessions: [...panelSnapshotFixture.sessions, { ...dup, updatedAtMs: dup.updatedAtMs + 1 }],
      },
      options,
    );

    expect(view.sessions.filter((s) => s.sessionRef === dup.sessionRef)).toHaveLength(1);
  });

  it("keeps a session with a decision out of Handling (Needs you wins)", () => {
    const relayRetry = actionEntry({ id: 6, sessionRef: "mac:relay", updatedAtMs: NOW - MIN });
    const view = buildPanelView(
      { ...panelSnapshotFixture, handling: [...panelSnapshotFixture.handling, relayRetry] },
      options,
    );

    expect(view.decisions.map((d) => d.sessionRef)).toContain("mac:relay");
    expect(view.handling.map((h) => h.sessionRef)).toEqual(["win:wintests"]);
    expect(view.sessions.map((s) => s.sessionRef)).not.toContain("mac:relay");
  });

  it("collapses several live incidents on one session to the most recently updated", () => {
    const older = actionEntry({ id: 5, sessionRef: "win:wintests", createdAtMs: NOW - 9 * MIN, updatedAtMs: NOW - 4 * MIN });
    const newer = actionEntry({ id: 7, sessionRef: "win:wintests", createdAtMs: NOW - 2 * MIN, updatedAtMs: NOW - 2 * MIN, summary: "Restarting" });
    const fleetWide = actionEntry({ id: 8, sessionRef: null, summary: "Proxy errors" });
    for (const handling of [[older, newer, fleetWide], [newer, fleetWide, older]]) {
      const view = buildPanelView({ ...panelSnapshotFixture, decisions: [], handling }, options);
      expect(view.handling.map((h) => [h.id, h.sessionRef])).toEqual([
        [7, "win:wintests"],
        [8, null],
      ]);
      const refs = [...view.handling.map((h) => h.sessionRef), ...view.sessions.map((s) => s.sessionRef)].filter(Boolean);
      expect(new Set(refs).size).toBe(refs.length);
    }
  });

  it("keeps raw ids out of a decision reason", () => {
    for (const decision of panelSnapshotFixture.decisions) {
      expect(decision.reason).not.toMatch(/\b(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{4,40}\b/);
    }
    const reason = "Broke in a4c1 (3f9e2b7c0d) for run 123e4567-e89b-12d3-a456-426614174000. Took 1200 ms, retry at 14:20.";
    const view = buildPanelView(
      { ...panelSnapshotFixture, decisions: [{ ...panelSnapshotFixture.decisions[1], reason }] },
      options,
    );

    expect(view.decisions[0].reason).toBe("Broke in \u2026 (\u2026) for run \u2026. Took 1200 ms, retry at 14:20.");
  });

  it("lists the recommended option first and flagged", () => {
    const view = buildPanelView(panelSnapshotFixture, options);
    const relay = view.decisions.find((d) => d.sessionRef === "mac:relay");

    expect(relay?.options.map((o) => o.label)).toEqual(["Allow", "Deny"]);
    expect(relay?.options[0]).toMatchObject({ index: 0, recommended: true });

    const flipped: Escalation = {
      ...panelSnapshotFixture.decisions[1],
      recommendedIndex: 2,
    };
    const view2 = buildPanelView({ ...panelSnapshotFixture, decisions: [flipped] }, options);

    expect(view2.decisions[0].options.map((o) => [o.index, o.recommended])).toEqual([
      [2, true],
      [0, false],
      [1, false],
    ]);
  });

  it("shows an escalation without a recommendedIndex with no option recommended, and filters one out of range", () => {
    const unrecommended: Escalation = { ...panelSnapshotFixture.decisions[0], recommendedIndex: undefined };
    const outOfRange: Escalation = { ...panelSnapshotFixture.decisions[1], recommendedIndex: 9 };
    const view = buildPanelView(
      {
        ...panelSnapshotFixture,
        decisions: [unrecommended, outOfRange],
      },
      options,
    );

    expect(view.decisions.map((d) => d.sessionRef)).toEqual(["mac:relay"]);
    expect(view.decisions[0].options.some((o) => o.recommended)).toBe(false);
    expect(view.rejected.map((r) => r.sessionRef)).toEqual(["win:roblox"]);
  });

  it("maps unknown state to Idle with 'status unknown', never Working", () => {
    const view = buildPanelView(
      withSessions([
        fleetSession({ state: "unknown", lastAssistantLine: "Compiling..." }),
      ]),
      options,
    );

    expect(view.sessions[0]).toMatchObject({ glyph: "idle", why: "status unknown" });
    expect(view.runningCount).toBe(0);
  });

  it("builds the status line for 0, 1 and 2 decisions", () => {
    expect(formatStatusLine(0)).toBe("Nothing needs you.");
    expect(formatStatusLine(1)).toBe("1 decision for you. The rest is running.");
    expect(buildPanelView(panelSnapshotFixture, options).statusLine).toBe(
      "2 decisions for you. The rest is running.",
    );
    // Without cards the fixture's two blocked lanes are still work: name them, never all-clear.
    expect(buildPanelView({ ...panelSnapshotFixture, decisions: [] }, options).statusLine).toBe(
      "2 lanes are waiting for you. The supervisor is still deciding.",
    );
  });

  it("never reports an all-clear while a blocked lane has no decision card", () => {
    const view = buildPanelView(
      withSessions([fleetSession({ state: "blocked", lastAssistantLine: "Ship it?" })]),
      options,
    );

    expect(view.decisions).toEqual([]);
    expect(view.waitingCount).toBe(1);
    expect(view.statusLine).toBe("1 lane is waiting for you.");

    // A prompt the hub holds but has not escalated is a judging lane, and the row says so.
    const judging = buildPanelView(
      withSessions([
        fleetSession({
          state: "blocked",
          pendingPrompt: {
            promptId: "p-1",
            kind: "question",
            question: "Ship it?",
            command: null,
            options: ["Yes", "No"],
            screenRevision: "rev-1",
          },
        }),
      ]),
      options,
    );

    expect(judging.sessions[0]).toMatchObject({ judging: true });
    expect(judging.sessions[0]?.age).toBe("supervisor deciding · waiting 1 min");
    expect(judging.statusLine).toBe(
      "1 lane is waiting for you. The supervisor is still deciding.",
    );
  });

  it("derives the header counts", () => {
    const view = buildPanelView(panelSnapshotFixture, options);

    expect(view.headerLine).toBe("2 running · handled 4 things today");
  });

  it("ages stalled and blocked rows from telemetry", () => {
    const view = buildPanelView(
      withSessions([
        fleetSession({
          sessionRef: "win:stuck",
          title: "Stuck",
          state: "working",
          screenChangedAtMs: NOW - 7 * MIN,
        }),
        fleetSession({
          sessionRef: "win:fresh",
          title: "Fresh",
          state: "working",
          screenChangedAtMs: NOW - MIN,
        }),
        fleetSession({
          sessionRef: "win:screen",
          title: "Screen",
          state: "working",
          stateSource: "screen",
          screenChangedAtMs: NOW - 20 * MIN,
        }),
        fleetSession({
          sessionRef: "win:waiting",
          title: "Waiting",
          state: "blocked",
          stateSinceMs: NOW - 23 * MIN,
        }),
      ]),
      options,
    );
    const row = (ref: string) => view.sessions.find((s) => s.sessionRef === ref);

    expect(row("win:stuck")).toMatchObject({
      stalled: true,
      age: "screen unchanged for 7 min",
    });
    expect(row("win:fresh")).toMatchObject({ stalled: false, age: null });
    expect(row("win:screen")?.stalled).toBe(false);
    expect(row("win:waiting")).toMatchObject({
      glyph: "needsYou",
      age: "waiting 23 min",
      injectable: true,
    });
    expect(view.sessions[0].sessionRef).toBe("win:waiting");
  });

  it("collapses the log to the newest two with the total", () => {
    const view = buildPanelView(panelSnapshotFixture, options);

    expect(view.log.total).toBe(4);
    expect(view.log.visible.map((e) => e.id)).toEqual([4, 3]);
    expect(view.log.all.map((e) => e.id)).toEqual([4, 3, 2, 1]);
    expect(view.log.visible.every((e) => !e.live)).toBe(true);
  });

  it("marks a claim without evidence as unverified", () => {
    const entry = { ...panelSnapshotFixture.log[0], evidence: [] };
    const view = buildPanelView(
      { ...panelSnapshotFixture, log: [entry, panelSnapshotFixture.log[1]] },
      options,
    );

    expect(view.log.all.map((e) => [e.id, e.unverified])).toEqual([
      [4, true],
      [3, false],
    ]);
  });

  it("treats a subject ref as no proof: only a delivery event verifies a claim", () => {
    const claim = (evidence: ActionEntry["evidence"]) =>
      buildPanelView({ ...panelSnapshotFixture, log: [{ ...panelSnapshotFixture.log[0], evidence }] }, options).log.all[0].unverified;
    expect(claim([{ kind: "prompt", id: "p1" }])).toBe(true);
    expect(claim([{ kind: "session", id: "mac:one" }])).toBe(true);
    expect(claim([{ kind: "answerHistory", id: "hist-1" }])).toBe(true);
    expect(claim([{ kind: "receipt", id: "r1" }])).toBe(false);
    expect(claim([{ kind: "stateTransition", id: "seq-1" }])).toBe(false);
    expect(claim([{ kind: "commit", id: "abc" }])).toBe(false);
    expect(isReplyUnverified([])).toBe(true);
    expect(isReplyUnverified([{ kind: "rule", id: "5" }])).toBe(false);
    expect(isReplyUnverified([{ kind: "receipt", id: "r1" }])).toBe(false);
  });

  it("describes the rules in one sentence", () => {
    const view = buildPanelView(panelSnapshotFixture, options);

    expect(view.rulesLine).toBe(
      "Retries upstream errors on a backoff, restarts sessions silent for 5 min, resumes after usage limits reset, and asks before anything irreversible.",
    );
    expect(buildPanelView({ ...panelSnapshotFixture, rules: [] }, options).rulesLine).toBe(
      "No standing rules.",
    );
  });

  it("shows a fixed retry interval the owner set in plain language", () => {
    const rules = panelSnapshotFixture.rules.map((rule) =>
      rule.kind === "upstreamRetry" ? { ...rule, params: { backoffSecs: [300], thenEverySecs: 300 } } : rule,
    );
    expect(buildPanelView({ ...panelSnapshotFixture, rules }, options).rulesLine).toMatch(/^Retries upstream errors every 5 min, /);
  });
});

function actionEntry(overrides: Partial<ActionEntry>): ActionEntry {
  return {
    id: 9,
    incidentKey: "upstream:x",
    sessionRef: "mac:one",
    kind: "retried",
    summary: "Retried",
    basis: "Default rule",
    evidence: [{ kind: "receipt", id: "r1" }],
    undo: null,
    live: true,
    createdAtMs: NOW - 5 * MIN,
    updatedAtMs: NOW - 5 * MIN,
    ...overrides,
  };
}

function apply(snapshot: PanelSnapshot, ...events: PanelEvent[]): PanelSnapshot {
  return events.reduce(applyPanelEvent, snapshot);
}

const emptyPanel: PanelSnapshot = {
  decisions: [],
  handling: [],
  sessions: [],
  log: [],
  rules: [],
  paused: false,
  setupRequired: false,
};

describe("supervisor panel events", () => {
  it("removes a decision when the frame carries null", () => {
    const next = applyPanelEvent(panelSnapshotFixture, {
      type: "panel.decision",
      sessionRef: "mac:relay",
      decision: null,
    });

    expect(next.decisions.map((d) => d.sessionRef)).toEqual(["win:roblox"]);
  });

  it("replaces a decision in place and appends a new one", () => {
    const [relay, roblox] = panelSnapshotFixture.decisions;
    const newer = { ...relay, reason: "New reason", createdAtMs: relay.createdAtMs + 1 };
    const replaced = apply(panelSnapshotFixture, {
      type: "panel.decision",
      sessionRef: relay.sessionRef,
      decision: newer,
    });
    expect(replaced.decisions.map((d) => [d.sessionRef, d.reason])).toEqual([
      ["mac:relay", "New reason"],
      ["win:roblox", roblox.reason],
    ]);

    const appended = apply(emptyPanel, {
      type: "panel.decision",
      sessionRef: relay.sessionRef,
      decision: relay,
    });
    expect(appended.decisions).toEqual([relay]);
  });

  it("ignores a decision older than the one it would replace", () => {
    const [relay] = panelSnapshotFixture.decisions;
    const stale = { ...relay, reason: "Old", createdAtMs: relay.createdAtMs - 1 };
    const next = apply(panelSnapshotFixture, {
      type: "panel.decision",
      sessionRef: relay.sessionRef,
      decision: stale,
    });
    expect(next).toBe(panelSnapshotFixture);
  });

  it("rejects a decision with a blank reason, a bad index, or another session's ref", () => {
    const [relay] = panelSnapshotFixture.decisions;
    for (const decision of [
      { ...relay, reason: "   " },
      { ...relay, recommendedIndex: 7 },
      { ...relay, sessionRef: "win:other" },
    ]) {
      expect(
        apply(emptyPanel, { type: "panel.decision", sessionRef: "mac:relay", decision }).decisions,
      ).toEqual([]);
    }
  });

  it("rejects an empty reason in the built view too", () => {
    const [relay] = panelSnapshotFixture.decisions;
    const view = buildPanelView(
      { ...panelSnapshotFixture, decisions: [{ ...relay, reason: "" }] },
      options,
    );
    expect(view.decisions).toEqual([]);
    expect(view.rejected).toEqual([{ sessionRef: "mac:relay", reason: "missing reason" }]);
  });

  it("moves an action from handling to the log when it stops being live", () => {
    const live = panelSnapshotFixture.handling[0];
    const next = applyPanelEvent(panelSnapshotFixture, {
      type: "panel.action",
      action: {
        ...live,
        live: false,
        summary: "Resumed Windows installer tests",
        updatedAtMs: live.updatedAtMs + 1,
      },
    });

    expect(next.handling).toEqual([]);
    expect(next.log.map((e) => e.id)).toContain(live.id);
    expect(buildPanelView(next, options).sessions.map((s) => s.sessionRef)).toContain(
      "win:wintests",
    );
  });

  it("upserts a live action by id: one entry, updated in place", () => {
    const first = actionEntry({ id: 9, summary: "Tried once", updatedAtMs: NOW - 4 * MIN });
    const second = { ...first, summary: "Tried twice", updatedAtMs: NOW - 3 * MIN };
    const next = apply(
      emptyPanel,
      { type: "panel.action", action: first },
      { type: "panel.action", action: second },
    );

    expect(next.handling.map((e) => [e.id, e.summary])).toEqual([[9, "Tried twice"]]);
    expect(next.log).toEqual([]);
  });

  it("keeps handling and the log newest first, whatever the arrival order", () => {
    const a = actionEntry({ id: 1, createdAtMs: NOW - 3 * MIN, updatedAtMs: NOW - 3 * MIN });
    const b = actionEntry({ id: 2, createdAtMs: NOW - 1 * MIN, updatedAtMs: NOW - 1 * MIN });
    const c = actionEntry({ id: 3, createdAtMs: NOW - 2 * MIN, updatedAtMs: NOW - 2 * MIN });
    const live = apply(
      emptyPanel,
      ...[a, b, c].map((action): PanelEvent => ({ type: "panel.action", action })),
    );
    expect(live.handling.map((e) => e.id)).toEqual([2, 3, 1]);

    const done = apply(
      emptyPanel,
      ...[a, b, c].map((action): PanelEvent => ({ type: "panel.action", action: { ...action, live: false } })),
    );
    expect(done.log.map((e) => e.id)).toEqual([2, 3, 1]);
  });

  it("completes a live action into the log with no duplicate in either list", () => {
    const live = actionEntry({ id: 9 });
    const done = { ...live, live: false, summary: "Resumed", updatedAtMs: live.updatedAtMs + MIN };
    const next = apply(
      emptyPanel,
      { type: "panel.action", action: live },
      { type: "panel.action", action: done },
    );

    expect(next.handling).toEqual([]);
    expect(next.log.map((e) => [e.id, e.summary])).toEqual([[9, "Resumed"]]);
  });

  it("does not resurrect a completed action from a late or repeated live frame", () => {
    const live = actionEntry({ id: 9 });
    const done = { ...live, live: false, updatedAtMs: live.updatedAtMs + MIN };
    const completed = apply(emptyPanel, { type: "panel.action", action: done });

    // A late frame (older), and a repeat at the same instant: both are dropped.
    for (const late of [live, { ...live, updatedAtMs: done.updatedAtMs }]) {
      const next = apply(completed, { type: "panel.action", action: late });
      expect(next).toBe(completed);
      expect(next.handling).toEqual([]);
    }
  });

  it("reopens an action when a newer live frame says the incident came back", () => {
    const live = actionEntry({ id: 9 });
    const done = { ...live, live: false, updatedAtMs: live.updatedAtMs + MIN };
    const again = { ...live, summary: "Again", updatedAtMs: done.updatedAtMs + MIN };
    const next = apply(
      emptyPanel,
      { type: "panel.action", action: done },
      { type: "panel.action", action: again },
    );

    expect(next.handling.map((e) => e.summary)).toEqual(["Again"]);
    expect(next.log).toEqual([]);
  });

  it("ignores a stale completed frame for an action already completed later", () => {
    const early = actionEntry({ id: 9, live: false, summary: "Early", updatedAtMs: NOW - 2 * MIN });
    const late = { ...early, summary: "Late", updatedAtMs: NOW - MIN };
    const next = apply(
      emptyPanel,
      { type: "panel.action", action: late },
      { type: "panel.action", action: early },
    );
    expect(next.log.map((e) => e.summary)).toEqual(["Late"]);
  });

  it("upserts a session by ref", () => {
    const next = applyPanelEvent(panelSnapshotFixture, {
      type: "panel.session",
      session: fleetSession({
        sessionRef: "mac:wtlist",
        state: "working",
        updatedAtMs: panelSnapshotFixture.sessions.find((s) => s.sessionRef === "mac:wtlist")!.updatedAtMs + 1,
      }),
    });

    expect(next.sessions.filter((s) => s.sessionRef === "mac:wtlist")).toHaveLength(1);
    expect(next.sessions.find((s) => s.sessionRef === "mac:wtlist")?.state).toBe("working");
  });

  it("adds a row for a session the snapshot did not have", () => {
    const next = applyPanelEvent(panelSnapshotFixture, {
      type: "panel.session",
      session: fleetSession({ sessionRef: "mac:late-arrival", state: "working" }),
    });

    expect(next.sessions).toHaveLength(panelSnapshotFixture.sessions.length + 1);
    expect(next.sessions.find((s) => s.sessionRef === "mac:late-arrival")?.state).toBe("working");
  });

  it("keeps a session's place and ignores an older report of it", () => {
    const refs = panelSnapshotFixture.sessions.map((s) => s.sessionRef);
    const target = panelSnapshotFixture.sessions[2];
    const updated = apply(panelSnapshotFixture, {
      type: "panel.session",
      session: { ...target, state: "idle", updatedAtMs: target.updatedAtMs + 1 },
    });
    expect(updated.sessions.map((s) => s.sessionRef)).toEqual(refs);
    expect(updated.sessions[2].state).toBe("idle");

    const older = apply(updated, {
      type: "panel.session",
      session: { ...target, state: "working", updatedAtMs: target.updatedAtMs - 1 },
    });
    expect(older).toBe(updated);
  });

  it("replaces the rules wholesale", () => {
    const next = apply(panelSnapshotFixture, { type: "panel.rules", rules: [] });
    expect(next.rules).toEqual([]);
    expect(buildPanelView(next, options).rulesLine).toBe("No standing rules.");
  });

  it("ignores slim panel.session and malformed panel frames without throwing", () => {
    expect(applyPanelEvent(panelSnapshotFixture, { type: "panel.session" })).toBe(panelSnapshotFixture);
    expect(
      applyPanelEvent(panelSnapshotFixture, {
        type: "panel.decision",
        sessionRef: "mac:relay",
        decision: undefined,
      } as unknown as PanelEvent),
    ).toBe(panelSnapshotFixture);
    expect(
      applyPanelEvent(panelSnapshotFixture, {
        type: "panel.action",
        action: undefined,
      } as unknown as PanelEvent),
    ).toBe(panelSnapshotFixture);
    expect(
      applyPanelEvent(panelSnapshotFixture, {
        type: "panel.rules",
        rules: null,
      } as unknown as PanelEvent),
    ).toBe(panelSnapshotFixture);
  });
});

describe("sessions the supervisor cannot act on", () => {
  const reasonOf = (overrides: Partial<FleetSession>) =>
    buildPanelView(withSessions([fleetSession(overrides)]), options).sessions[0].reason;

  it("adds why to the session's own reason except when the host is only unreachable", () => {
    const supervised = reasonOf({ reason: "Build failed" });
    expect(supervised).toBe("Build failed");
    expect(reasonOf({ reason: "Build failed", unsupervised: "hostUnreachable" })).toBe("Build failed");
    expect(reasonOf({ reason: null, unsupervised: "hostUnreachable" })).toBeNull();
    const reasons = (["unknownAgent", "noAgentEvents", "promptNotReported"] as const).map(
      (unsupervised) => reasonOf({ reason: "Build failed", unsupervised }),
    );
    expect(new Set([supervised, ...reasons]).size).toBe(4);
    for (const reason of reasons) expect(reason).toContain("Build failed");
    expect(reasonOf({ reason: null })).toBeNull();
    expect(reasonOf({ reason: null, unsupervised: "unknownAgent" })).not.toBeNull();
  });

  it("names the paired computers it cannot see", () => {
    const snapshot = withSessions([]);
    expect(buildPanelView(snapshot, options).unsupervisedHosts).toBeNull();
    const named = buildPanelView({ ...snapshot, unsupervisedHosts: ["Studio", "Lab"] }, options).unsupervisedHosts;
    expect(named).toContain("Studio");
    expect(named).toContain("Lab");
  });
});

describe("session glyphs", () => {
  const health = (kind: SessionHealth["kind"], observedAtMs: number): ReadonlyMap<string, SessionHealth> =>
    new Map([["mac:one", { sessionRef: "mac:one", kind, observedAtMs }]]);
  const idle = withSessions([fleetSession({ state: "idle", stateSinceMs: NOW - 10 * MIN })]);

  it("shows Failed only for a fresh failed health report", () => {
    const failed = health({ type: "failed", reason: "exit 1" }, NOW - MIN);
    expect(buildPanelView(idle, { ...options, health: failed }).sessions[0].glyph).toBe("failed");
    expect(buildPanelView(idle, options).sessions[0].glyph).toBe("idle");
  });

  it("drops Failed once the session changed state after the report", () => {
    const old = health({ type: "failed", reason: "exit 1" }, NOW - 20 * MIN);
    expect(buildPanelView(idle, { ...options, health: old }).sessions[0].glyph).toBe("idle");
  });

  it("does not turn a non-failed health into Failed", () => {
    const quota = health({ type: "quota", resetAtMs: null }, NOW - MIN);
    expect(buildPanelView(idle, { ...options, health: quota }).sessions[0].glyph).toBe("idle");
  });

  it("ranks Failed right after Needs you", () => {
    const view = buildPanelView(
      withSessions([
        fleetSession({ sessionRef: "mac:one", title: "A", state: "working" }),
        fleetSession({ sessionRef: "mac:two", title: "B", state: "idle", stateSinceMs: NOW - 10 * MIN }),
      ]),
      {
        ...options,
        health: new Map([["mac:two", { sessionRef: "mac:two", kind: { type: "failed", reason: "x" }, observedAtMs: NOW }]]),
      },
    );
    expect(view.sessions.map((s) => s.glyph)).toEqual(["failed", "working"]);
  });
});

describe("session recency", () => {
  it("puts the most recent state change first within a glyph", () => {
    const view = buildPanelView(
      withSessions([
        fleetSession({ sessionRef: "mac:a", title: "A", state: "working", stateSinceMs: NOW - 30 * MIN }),
        fleetSession({ sessionRef: "mac:b", title: "B", state: "working", stateSinceMs: NOW - 2 * MIN }),
        fleetSession({ sessionRef: "mac:c", title: "C", state: "blocked", stateSinceMs: NOW - 40 * MIN }),
      ]),
      options,
    );
    expect(view.sessions.map((s) => s.sessionRef)).toEqual(["mac:c", "mac:b", "mac:a"]);
  });
});

describe("blocker summary", () => {
  it("lists failed, then waiting, then stalled sessions with what they are stuck on", () => {
    const view = buildPanelView(
      withSessions([
        fleetSession({ sessionRef: "mac:run", title: "Run", state: "working", screenChangedAtMs: NOW - MIN }),
        fleetSession({
          sessionRef: "mac:stall",
          title: "Stall",
          state: "working",
          screenChangedAtMs: NOW - 9 * MIN,
        }),
        fleetSession({
          sessionRef: "mac:old",
          title: "Old",
          state: "blocked",
          stateSinceMs: NOW - 30 * MIN,
          reason: "needs the API key",
        }),
        fleetSession({ sessionRef: "mac:new", title: "New", state: "blocked", stateSinceMs: NOW - 3 * MIN }),
        fleetSession({ sessionRef: "mac:dead", title: "Dead", state: "idle", health: { type: "failed", reason: "x" } }),
      ]),
      options,
    );
    expect(view.blockers.map((b) => [b.sessionRef, b.kind, b.text])).toEqual([
      ["mac:dead", "failed", "the agent stopped"],
      ["mac:new", "waiting", "waiting 3 min"],
      ["mac:old", "waiting", "needs the API key"],
      ["mac:stall", "stalled", "screen unchanged for 9 min"],
    ]);
  });

  it("names a decision by its question and is empty when nothing is stuck", () => {
    const view = buildPanelView(panelSnapshotFixture, options);
    const decisionLines = view.blockers.filter((b) => b.kind === "decision");
    expect(decisionLines.map((b) => b.text)).toEqual(view.decisions.map((d) => d.question));
    expect(buildPanelView(withSessions([fleetSession({ state: "working" })]), options).blockers).toEqual([]);
  });
});

describe("needs-you count agrees with the Dock, Inbox and rail", () => {
  const [card] = panelSnapshotFixture.decisions;
  const decisionFor = (sessionRef: string): Escalation => ({ ...card!, sessionRef });
  const blocked = (overrides: Partial<FleetSession>) =>
    fleetSession({ state: "blocked", sessionRef: "local:one", hostId: "local", ...overrides });
  const pairedStale = blocked({ sessionRef: "mac:one", hostId: "mac", stale: true });
  const leaseStale = blocked({ leaseExpiresAtMs: NOW - 1 });

  const counts = (snapshot: PanelSnapshot) => {
    const view = buildPanelView(snapshot, options);
    return {
      view,
      needsYou: needsYouCount(view),
    };
  };

  it.each([
    ["C3a paired-stale needsYou", pairedStale, false],
    ["C3b lease-stale local needsYou", leaseStale, false],
    ["C3c decision on a paired-stale session", pairedStale, true],
    ["C3c decision on a lease-stale session", leaseStale, true],
  ])("%s counts nowhere and stays visible as a row", (_name, session, decided) => {
    const snapshot = { ...withSessions([session]), decisions: decided ? [decisionFor(session.sessionRef)] : [] };
    const { view, needsYou } = counts(snapshot);

    expect(needsYou).toBe(0);
    expect(view.decisions).toEqual([]);
    expect(view.blockers).toEqual([]);
    expect(view.sessions).toMatchObject([{ sessionRef: session.sessionRef, waiting: false }]);
    expect(buildAllSessionsList(snapshot, view, NOW)).toMatchObject([{ sessionRef: session.sessionRef, bucket: "finished" }]);
  });

  it("C3d a decision whose session left the fleet counts nowhere", () => {
    const { view, needsYou } = counts({ ...withSessions([]), decisions: [decisionFor("local:gone")] });

    expect(needsYou).toBe(0);
    expect(view.decisions).toEqual([]);
  });

  it("counts a live decision once", () => {
    const session = blocked({});
    const { view, needsYou } = counts({ ...withSessions([session]), decisions: [decisionFor(session.sessionRef)] });

    expect(needsYou).toBe(1);
    expect(view.decisions).toHaveLength(1);
  });
});

describe("mention parsing", () => {
  const sessions = panelSnapshotFixture.sessions;

  it("resolves a unique mention by name or prefix", () => {
    expect(parseMentions("@roblox revert it", sessions)).toEqual({
      targets: ["win:roblox"],
      ambiguous: [],
    });
    expect(parseMentions("ask @Roblox build · maho-win to stop", sessions).targets).toEqual([
      "win:roblox",
    ]);
  });

  it("reports an ambiguous mention instead of guessing", () => {
    const twins = [
      fleetSession({ sessionRef: "mac:a", title: "Build", hostLabel: "This Mac" }),
      fleetSession({ sessionRef: "win:b", title: "Build", hostLabel: "maho-win" }),
    ];

    expect(parseMentions("@build go on", twins)).toEqual({
      targets: [],
      ambiguous: [{ mention: "@build", candidates: ["mac:a", "win:b"] }],
    });
    expect(parseMentions("@Build · maho-win go on", twins).targets).toEqual(["win:b"]);
  });

  it("ignores text that names no session", () => {
    expect(parseMentions("mail me@example.com", sessions)).toEqual({
      targets: [],
      ambiguous: [],
    });
  });
});

const COMPLETED_UNREAD = {
  axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
  group: "seen",
} as const;

describe("session triage", () => {
  it("snoozes for an hour, and until 09:00 today only while that is at least five minutes away", () => {
    const morning = new Date(2026, 2, 8, 7, 30);
    expect(computeSnoozeUntilMs("1h", morning)).toBe(morning.getTime() + 3_600_000);
    expect(computeSnoozeUntilMs("until_0900", morning)).toBe(new Date(2026, 2, 8, 9, 0).getTime());
    expect(computeSnoozeUntilMs("until_0900", new Date(2026, 2, 8, 8, 56))).toBe(new Date(2026, 2, 9, 9, 0).getTime());
    expect(computeSnoozeUntilMs("until_0900", new Date(2026, 2, 8, 8, 55))).toBe(new Date(2026, 2, 8, 9, 0).getTime());
    expect(computeSnoozeUntilMs("until_0900", new Date(2026, 2, 8, 21, 0))).toBe(new Date(2026, 2, 9, 9, 0).getTime());
  });

  it("lands on 09:00 local wall-clock time across a DST change", () => {
    // Spring-forward and fall-back nights in both hemispheres; whatever zone the test runs in,
    // the wake is 09:00 local on the next calendar day.
    for (const night of [new Date(2026, 2, 7, 23, 0), new Date(2026, 9, 31, 23, 0), new Date(2026, 3, 4, 23, 0)]) {
      const wake = new Date(computeSnoozeUntilMs("until_0900", night));
      expect([wake.getHours(), wake.getMinutes()]).toEqual([9, 0]);
      expect(wake.getDate()).toBe(new Date(night.getFullYear(), night.getMonth(), night.getDate() + 1).getDate());
    }
  });

  it("fences a mark on the episode and revision the owner saw", () => {
    const session = fleetSession({ sessionRef: "mac:s-1", episodeId: "ep-3", triageRevision: 4 });
    const request = sessionTriageRequest(session, "snooze1h", new Date(NOW), "req-1");
    expect(request.path).toBe("/api/v1/agent-control/sessions/s-1/triage");
    expect(request.op).toBe("triage");
    expect(request.body).toEqual({
      requestId: "req-1",
      sessionId: "s-1",
      state: "snoozed",
      snoozeUntilMs: NOW + 3_600_000,
      expectedEpisode: "ep-3",
      expectedRevision: 4,
    });
    expect(sessionTriageRequest(session, "done", new Date(NOW), "req-2").body).not.toHaveProperty("snoozeUntilMs");
  });

  it("routes a pane operation by its row's host beside the body, never in it", () => {
    const pro = "https://relay.ferryx.dev/host/mach-pro";
    const triage = sessionTriageRequest(fleetSession({ sessionRef: `${pro}:s-9`, episodeId: "ep-1" }), "done", new Date(NOW), "req-1");
    expect(triage.hostId).toBe(pro);
    expect(triage.body.sessionId).toBe("s-9");
    expect(triage.body).not.toHaveProperty("hostId");
    const clear = clearUnknownDraftRequest("omarchy:pane:7", "send-9", "req-2");
    expect(clear.hostId).toBe("omarchy");
    expect(clear.body).toEqual({ requestId: "req-2", sessionId: "pane:7", draftRequestId: "send-9" });
    expect(sessionTriageRequest(fleetSession({ sessionRef: "local:s-1" }), "done", new Date(NOW), "req-3").hostId).toBe("local");
    expect(clearUnknownDraftRequest("bare", "send-1", "req-4")).not.toHaveProperty("hostId");
    expect(inboxAnswerRequest("ask-1", "yes", "req-5")).not.toHaveProperty("hostId");
  });

  it("undoes with the daemon's handle as an open mark fenced on the revision it produced", () => {
    const undo = parseSessionTriageUndo(
      {
        kind: "sessionTriage",
        payload: { sessionId: "s-1", expectedEpisode: "ep-3", expectedRevision: 5, previousSettledAtMs: null, previousSnoozeUntilMs: 77 },
      },
      "mac:s-1",
    );
    expect(undo).toEqual({ sessionRef: "mac:s-1", expectedEpisode: "ep-3", expectedRevision: 5, previous: { settledAtMs: null, snoozeUntilMs: 77 } });
    expect(undoSessionTriageRequest(undo!, "req-u").body).toEqual({
      requestId: "req-u",
      sessionId: "s-1",
      state: "open",
      expectedEpisode: "ep-3",
      expectedRevision: 5,
    });
    expect(parseSessionTriageUndo({ kind: "laneTriage", payload: {} }, "mac:s-1")).toBeNull();
  });

  it("paints an optimistic mark only on its own episode, and rolls it back without touching a newer one", () => {
    const session = fleetSession({ episodeId: "ep-1", triageRevision: 1, attention: COMPLETED_UNREAD });
    const entry: TriageOverlayEntry = {
      requestId: "req-1",
      sessionRef: session.sessionRef,
      episodeId: "ep-1",
      baseRevision: 1,
      patch: { settledAtMs: NOW, snoozeUntilMs: null },
    };
    const overlay = new Map([[session.sessionRef, entry]]);
    expect(withTriageOverlay(withSessions([session]), overlay).sessions[0].settledAtMs).toBe(NOW);

    const newerEpisode = withSessions([{ ...session, episodeId: "ep-2" }]);
    expect(withTriageOverlay(newerEpisode, overlay)).toBe(newerEpisode);
    const confirmed = withSessions([{ ...session, triageRevision: 2, settledAtMs: NOW - 1 }]);
    expect(withTriageOverlay(confirmed, overlay).sessions[0].settledAtMs).toBe(NOW - 1);

    const failed = parseMutationFailedEvent({ kind: "mutation.failed", payload: { requestId: "req-1", kind: "triage", code: "REQUEST_CONFLICT", message: "moved" } });
    expect(failed).toMatchObject({ requestId: "req-1", kind: "triage", code: "REQUEST_CONFLICT" });
    const rolledBack = dropTriageRequest(overlay, failed!.requestId);
    expect(rolledBack.dropped).toBe(entry);
    expect(withTriageOverlay(withSessions([session]), rolledBack.overlay).sessions[0].settledAtMs).toBeUndefined();
    expect(dropTriageRequest(overlay, "other").overlay).toBe(overlay);
  });

  it("yields a mark made without a revision to any revision the daemon reports", () => {
    const session = fleetSession({ episodeId: "ep-1", attention: COMPLETED_UNREAD });
    delete session.triageRevision;
    const entry: TriageOverlayEntry = {
      requestId: "req-1",
      sessionRef: session.sessionRef,
      episodeId: "ep-1",
      baseRevision: null,
      patch: { settledAtMs: NOW, snoozeUntilMs: null },
    };
    const overlay = new Map([[session.sessionRef, entry]]);
    expect(withTriageOverlay(withSessions([session]), overlay).sessions[0].settledAtMs).toBe(NOW);
    const reopened = withSessions([{ ...session, triageRevision: 0 }]);
    expect(withTriageOverlay(reopened, overlay)).toBe(reopened);
  });

  it("prunes only settled marks the daemon has moved past", () => {
    const session = fleetSession({ episodeId: "ep-1", triageRevision: 2 });
    const entry: TriageOverlayEntry = {
      requestId: "req-1",
      sessionRef: session.sessionRef,
      episodeId: "ep-1",
      baseRevision: 1,
      patch: { settledAtMs: NOW, snoozeUntilMs: null },
    };
    const overlay = new Map([[session.sessionRef, entry]]);
    expect(pruneSettledTriageOverlay(overlay, [session], new Set(["req-1"]))).toBe(overlay);
    expect(pruneSettledTriageOverlay(overlay, [{ ...session, triageRevision: 1 }], new Set())).toBe(overlay);
    expect(pruneSettledTriageOverlay(overlay, [session], new Set()).size).toBe(0);
    expect(pruneSettledTriageOverlay(overlay, [{ ...session, episodeId: "ep-2", triageRevision: 1 }], new Set()).size).toBe(0);
  });

  it("shows a snoozed episode as seen and brings it back as unread once the snooze ends", () => {
    const session = fleetSession({ sessionRef: "mac:snoozed", attention: COMPLETED_UNREAD, snoozeUntilMs: NOW + MIN });
    const during = buildPanelView(withSessions([session]), options).sessions[0];
    expect(during.glyph).toBe("idle");
    expect(during.snoozeUntilMs).toBe(NOW + MIN);
    const after = buildPanelView(withSessions([session]), { ...options, nowMs: NOW + MIN }).sessions[0];
    expect(after.glyph).toBe("unread");
    expect(after.snoozeUntilMs).toBeUndefined();
    expect(nextSnoozeWakeMs([session, { snoozeUntilMs: NOW + 2 * MIN }, {}], NOW)).toBe(NOW + MIN);
    expect(nextSnoozeWakeMs([session], NOW + MIN)).toBeNull();
  });

  it("pins blocking inbox asks above other needs-you rows and maps rows to hold bands", () => {
    const ask = { promptId: "ask-1", kind: "question" as const, question: "Which DB?", command: null, options: ["pg"], screenRevision: null };
    const plain = fleetSession({ sessionRef: "mac:plain", state: "blocked", stateSinceMs: NOW - MIN, pendingPrompt: ask });
    const inbox = fleetSession({ sessionRef: "mac:inbox", state: "blocked", stateSinceMs: NOW - 9 * MIN, pendingPrompt: { ...ask, origin: "inboxAsk" } });
    const working = fleetSession({ sessionRef: "mac:busy", state: "working" });
    const view = buildPanelView(withSessions([plain, working, inbox]), options);
    expect(view.sessions.map((row) => row.sessionRef)).toEqual(["mac:inbox", "mac:plain", "mac:busy"]);
    expect(view.sessions[0].blocking).toBe(true);
    expect(holdItemsOf(view.sessions).map((item) => item.band)).toEqual(["blocking", "blocking", "working"]);
  });

  it("reads waits as queued, never failed, and holds an unknown outcome with resend blocked", () => {
    expect(deliveryPill(deliveryStateOfRefusal("OFFLINE", "host offline"))).toEqual({ tone: "queued", label: "queued(offline)", resendAllowed: false });
    expect(deliveryPill(deliveryStateOfRefusal("AGENT_BUSY", "")).label).toBe("queued(agent busy)");
    expect(deliveryPill(deliveryStateOfRefusal("HumanDraftUnknown", "")).label).toBe("queued(draft held)");
    // The daemon's own hold on an agent screen it does not recognise says what the owner can do.
    const unrecognised = deliveryPill({ state: "queued", reason: "SCREEN_UNRECOGNIZED" });
    expect(unrecognised.label).not.toMatch(/screen_unrecognized/i);
    expect(unrecognised.label).toContain("open the pane");
    expect(deliveryPill({ state: "queued", reason: "SCREEN_UNRECOGNIZED" }, "ko").label).toContain("터미널을 열어");
    expect(deliveryPill({ state: "queued", reason: "SOME_NEW_REASON" }).label).toBe("queued(waiting)");
    // A pane with no agent refuses outright; that is not a wait.
    expect(deliveryPill(deliveryStateOfRefusal("NO_AGENT", "start an agent first")).tone).toBe("failed");
    expect(deliveryPill(deliveryStateOfRefusal("PROMPT_OPEN", "")).tone).toBe("queued");
    expect(deliveryPill(deliveryStateOfRefusal("OPERATION_OUTCOME_UNKNOWN", "timeout"))).toEqual({
      tone: "unknown",
      label: UNKNOWN_DELIVERY_LABEL,
      resendAllowed: false,
    });
    expect(deliveryPill(deliveryStateOfRefusal("INVALID_TARGET", "pane gone"))).toEqual({ tone: "failed", label: "failed(pane gone)", resendAllowed: true });
  });

  it("puts the canonical delivery state and a held unknown draft on the session row", () => {
    const deliveryState = JSON.stringify({ state: "queued", reason: "HUMAN_DRAFT_UNKNOWN", draftRequestId: "send-9" });
    const row = buildPanelView(withSessions([fleetSession({ deliveryState, draftHeld: true })]), options).sessions[0];
    expect(row.delivery?.label).toBe("queued(draft held)");
    expect(row.heldDraft).toEqual({ unknown: true, draftRequestId: "send-9" });
    const unknown = buildPanelView(withSessions([fleetSession({ deliveryState: "OPERATION_OUTCOME_UNKNOWN" })]), options).sessions[0];
    expect(unknown.delivery).toMatchObject({ tone: "unknown", resendAllowed: false });
    const plain = buildPanelView(withSessions([fleetSession({})]), options).sessions[0];
    expect(plain).not.toHaveProperty("delivery");
    expect(plain).not.toHaveProperty("heldDraft");
  });
});
