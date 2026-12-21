// Drives the desktop attention path (sessionStatusStore apply + derive -> workspaceStore
// attentionBySessionIdFor -> withAttention -> groupOf -> summarizeActivities) through a local and a
// paired session's life on fake timers, and checks every judgment. With FERRYX_TRACE_OUT_DIR set it
// writes the steps for specs/AttentionGroupTrace.tla plus one mutated copy per invariant, named
// after the invariant the trace spec must report.
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { attentionBySessionIdFor } from "../state/workspaceStore";
import { summarizeActivities, type TerminalActivity } from "./activity";
import { effectiveAttentionGroup, groupOf, withAttention, type AttentionGroup } from "./attentionGroup";
import {
  applySessionStatusEvent,
  configureSessionStatusStoreSourceForTests,
  getSessionStatusSnapshot,
  isEpisodeOptimisticallyAcked,
  recordOptimisticAck,
  resetSessionStatusStoreForTests,
} from "./sessionStatusStore";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { applyPanelEvent } from "./supervisorPanel/model";
import type { AttentionAxes, FleetSession } from "./supervisorPanel/contract";

const T0 = Date.UTC(2026, 11, 21, 9, 0, 0);
const LEASE_MS = 5_000;
const BACKEND = "backend-1";
const at = (second: number) => T0 + second * 1_000;

type Frame = {
  readonly stamp: number;
  readonly axes: AttentionAxes;
  readonly episode: number;
  readonly completedAtMs?: number;
  readonly lastSeenAtMs?: number;
  readonly leaseExpiresAtMs?: number;
  readonly stale?: boolean;
  readonly outcome?: "error";
  readonly settled?: boolean;
};

type Step =
  | { readonly reset: true }
  | {
      readonly atMs: number;
      readonly truthEpisode: number;
      readonly truthRead: boolean;
      readonly frame?: Frame;
      readonly ack?: true;
      readonly local?: TerminalActivity;
      readonly shown: AttentionGroup;
    };

const axes = (
  demand: AttentionAxes["demand"],
  activity: AttentionAxes["activity"],
  completion: AttentionAxes["completion"],
  read: AttentionAxes["read"],
  ownership: AttentionAxes["ownership"] = "owner",
): AttentionAxes => ({ demand, activity, completion, read, ownership });

const local = (state: TerminalActivity["state"], extra: Partial<TerminalActivity> = {}): TerminalActivity => ({
  state, title: "task", isAgent: true, source: "screen", ...extra,
});

const done2 = { axes: axes("none", "stopped", "reported", "unread"), episode: 2, completedAtMs: at(9) };
const asks3 = { axes: axes("question", "stopped", "none", "unread"), episode: 3, completedAtMs: at(9), lastSeenAtMs: at(11) };

function scenario(hostId: string): readonly Step[] {
  if (hostId !== "local") {
    const working = { axes: axes("none", "working", "none", "unread"), episode: 1, leaseExpiresAtMs: at(20) };
    const asks = { axes: axes("question", "stopped", "none", "unread"), episode: 2 };
    return [
      // A paired session: its host's lease never counts here, its watcher's stale flag does.
      { atMs: at(30), truthEpisode: 1, truthRead: false, frame: { ...working, stamp: at(30) }, shown: "working" },
      { atMs: at(31), truthEpisode: 1, truthRead: false, frame: { ...working, stamp: at(31), stale: true }, shown: "working" },
      { atMs: at(32), truthEpisode: 2, truthRead: false, frame: { ...asks, stamp: at(32), stale: true }, shown: "needsYou" },
      { atMs: at(33), truthEpisode: 2, truthRead: false, frame: { ...asks, stamp: at(33) }, shown: "needsYou" },
      // The supervisor takes the open question over.
      {
        atMs: at(34), truthEpisode: 2, truthRead: false,
        frame: { ...asks, stamp: at(34), axes: axes("question", "stopped", "none", "unread", "supervisor") }, shown: "seen",
      },
    ];
  }
  const working1 = { axes: axes("none", "working", "none", "unread"), episode: 1, leaseExpiresAtMs: at(1) + LEASE_MS };
  return [
    { atMs: at(0), truthEpisode: 1, truthRead: false, local: local("working"), shown: "working" },
    { atMs: at(1), truthEpisode: 1, truthRead: false, frame: { ...working1, stamp: at(1) }, local: local("working"), shown: "working" },
    // The lease expired: only the pane's own working evidence still draws working.
    { atMs: at(7), truthEpisode: 1, truthRead: false, local: local("working"), shown: "working" },
    { atMs: at(8), truthEpisode: 1, truthRead: false, shown: "seen" },
    { atMs: at(9), truthEpisode: 2, truthRead: false, frame: { ...done2, stamp: at(9) }, local: local("done", { seen: false, episodeAtMs: at(9) }), shown: "unread" },
    // Read on another device.
    {
      atMs: at(10), truthEpisode: 2, truthRead: true,
      frame: { ...done2, stamp: at(10), axes: axes("none", "stopped", "reported", "read"), lastSeenAtMs: at(10) },
      local: local("done", { seen: false, episodeAtMs: at(9) }), shown: "seen",
    },
    // A late frame and a repeat of the held stamp both still say unread; the store keeps its frame.
    { atMs: at(11), truthEpisode: 2, truthRead: true, frame: { ...done2, stamp: at(9) + 500 }, local: local("done", { seen: false, episodeAtMs: at(9) }), shown: "seen" },
    { atMs: at(12), truthEpisode: 2, truthRead: true, frame: { ...done2, stamp: at(10) }, local: local("done", { seen: false, episodeAtMs: at(9) }), shown: "seen" },
    // The owner opens the tab here too.
    { atMs: at(13), truthEpisode: 2, truthRead: true, ack: true, local: local("done", { seen: true, episodeAtMs: at(9) }), shown: "seen" },
    // A new question beats the older seen frame.
    { atMs: at(14), truthEpisode: 3, truthRead: false, local: local("waiting", { seen: false, episodeAtMs: at(14) }), shown: "needsYou" },
    { atMs: at(15), truthEpisode: 3, truthRead: false, frame: { ...asks3, stamp: at(15), leaseExpiresAtMs: at(15) + LEASE_MS }, local: local("waiting", { seen: false, episodeAtMs: at(14) }), shown: "needsYou" },
    // Answered on the phone: the read covers the pane's waiting episode.
    {
      atMs: at(16), truthEpisode: 3, truthRead: true,
      frame: { ...asks3, stamp: at(16), axes: axes("question", "stopped", "none", "read"), lastSeenAtMs: at(16), settled: true },
      local: local("waiting", { seen: false, episodeAtMs: at(14) }), shown: "seen",
    },
    // A failure left on an older seen frame never hides fresh local work.
    {
      atMs: at(17), truthEpisode: 3, truthRead: true,
      frame: { ...asks3, stamp: at(17), axes: axes("none", "stopped", "none", "read"), lastSeenAtMs: at(16), outcome: "error" },
      local: local("working"), shown: "working",
    },
  ];
}

const STEPS: readonly Step[] = [...scenario("local"), { reset: true }, ...scenario("laptop")];

function fleetSession(hostId: string, frame: Frame): FleetSession {
  return {
    sessionRef: `${hostId}:${BACKEND}`,
    hostId, hostLabel: hostId, title: "task", cwd: "/repo", agent: "claude",
    state: frame.axes.activity === "working" ? "working" : "idle",
    stateSource: "provider", stateSinceMs: null, screenChangedAtMs: null,
    pendingPrompt: null, lastAssistantLine: null,
    updatedAtMs: frame.stamp,
    stale: frame.stale ?? false,
    attention: { axes: frame.axes, group: groupOfAxes(frame.axes) },
    episodeId: `ep-${frame.episode}`,
    completedAtMs: frame.completedAtMs,
    lastSeenAtMs: frame.lastSeenAtMs,
    leaseExpiresAtMs: frame.leaseExpiresAtMs,
    ...(frame.outcome ? { outcome: frame.outcome, health: { type: "failed" } as FleetSession["health"] } : {}),
    ...(frame.settled ? { settledAtMs: frame.stamp } : {}),
  };
}

// The group the daemon publishes with its axes, as Rust `attention_group` judges it.
function groupOfAxes(ax: AttentionAxes): AttentionGroup {
  if (ax.ownership === "supervisor") return ax.activity === "working" ? "working" : "seen";
  if (ax.demand !== "none") return ax.read === "unread" ? "needsYou" : "seen";
  if (ax.activity === "working") return "working";
  return ax.completion === "reported" && ax.read === "unread" ? "unread" : "seen";
}

const episodeNumber = (episodeId: string | null | undefined) => (episodeId ? Number(episodeId.replace("ep-", "")) : 0);

function runScenario(): Record<string, unknown>[] {
  const sent = new Map<number, Frame>();
  let hostId = "local";
  let held = 0;
  return STEPS.map((step, index) => {
    if ("reset" in step) {
      configureSessionStatusStoreSourceForTests({ load: async () => emptyPanelSnapshot(), subscribe: async () => () => {}, subscribeReachability: () => () => {} });
      hostId = "laptop";
      held = 0;
      return { step: index + 1, kind: "reset" };
    }
    vi.advanceTimersByTime(step.atMs - Date.now());
    const ref = `${hostId}:${BACKEND}`;
    if (step.frame) {
      // The store keeps the first frame of a stamp and drops a later repeat of it.
      if (!sent.has(step.frame.stamp)) sent.set(step.frame.stamp, step.frame);
      applySessionStatusEvent({ type: "panel.session", sessionRef: ref, session: fleetSession(hostId, step.frame) } as never);
    }
    if (step.ack) recordOptimisticAck(ref, `ep-${step.truthEpisode}`);
    const status = getSessionStatusSnapshot();
    const session = status.sessions.find((row) => row.sessionRef === ref);
    const heldStamp = session?.updatedAtMs ?? 0;
    const raw = sent.get(heldStamp);
    const attention = attentionBySessionIdFor(status, [])[BACKEND];
    const merged = withAttention(step.local, attention);
    const shown = merged ? groupOf(merged) : "seen";
    const summary = summarizeActivities(merged ? [merged] : []);
    const ax = raw?.axes ?? axes("none", "stopped", "none", "read");
    const settled = raw?.settled ?? false;
    const lease = !raw || raw.leaseExpiresAtMs == null || hostId !== "local"
      ? "none" : raw.leaseExpiresAtMs > Date.now() ? "live" : "expired";
    const covers = attention?.lastSeenAtMs != null && step.local?.episodeAtMs != null
      && attention.lastSeenAtMs >= step.local.episodeAtMs;
    const seen = step.local?.seen;
    const line = {
      step: index + 1, kind: "ui",
      truthEp: step.truthEpisode, truthRead: step.truthRead ? "read" : "unread",
      ackedTruth: isEpisodeOptimisticallyAcked(ref, `ep-${step.truthEpisode}`),
      // TLC integers are 32-bit: stamps travel as offsets from T0.
      stamp: step.frame ? step.frame.stamp - T0 : 0, heldStamp: heldStamp ? heldStamp - T0 : 0,
      snapPresent: raw !== undefined,
      ...ax,
      group: groupOfAxes(ax),
      effective: effectiveAttentionGroup(ax, settled, false),
      settled, snoozed: false,
      episode: raw ? raw.episode : 0,
      compl: raw?.completedAtMs == null ? "none"
        : raw.lastSeenAtMs == null || raw.completedAtMs > raw.lastSeenAtMs ? "unseen" : "seen",
      lease,
      acked: raw ? isEpisodeOptimisticallyAcked(ref, `ep-${raw.episode}`) : false,
      covers,
      stale: attention?.stale === true,
      localPresent: step.local !== undefined,
      localSource: step.local?.source === undefined ? "agent" : "screen",
      localState: step.local?.state ?? "done",
      localSeen: seen === undefined ? "undef" : seen ? "yes" : "no",
      localEp: episodeNumber(step.local?.episodeId),
      shown,
      sumWorking: summary.workingCount,
      sumWaiting: summary.waitingCount,
      sumDone: summary.doneCount,
    };
    expect(shown, `step ${index + 1}`).toBe(step.shown);
    expect(heldStamp, `step ${index + 1} held stamp`).toBeGreaterThanOrEqual(held);
    held = heldStamp;
    return line;
  });
}

describe("attention group trace", () => {
  beforeEach(() => {
    vi.useFakeTimers({ now: T0 });
    configureSessionStatusStoreSourceForTests({ load: async () => emptyPanelSnapshot(), subscribe: async () => () => {}, subscribeReachability: () => () => {} });
  });

  afterEach(() => {
    resetSessionStatusStoreForTests();
    vi.useRealTimers();
  });

  it("fuses daemon frames with local evidence over time and exports the trace", () => {
    const lines = runScenario();
    const ui = lines.filter((line) => line.kind === "ui");
    // The late frame and the repeated stamp were both dropped.
    expect(ui[6]).toMatchObject({ stamp: 9_500, heldStamp: 10_000 });
    expect(ui[7]).toMatchObject({ stamp: 10_000, heldStamp: 10_000 });
    for (const line of lines.filter((row) => row.stale === true)) {
      expect(line).toMatchObject({ sumWorking: 0, sumWaiting: 0 });
    }

    const dir = process.env.FERRYX_TRACE_OUT_DIR;
    if (!dir) return;
    mkdirSync(dir, { recursive: true });
    const write = (name: string, rows: readonly object[]) =>
      writeFileSync(join(dir, name), rows.map((row) => `${JSON.stringify(row)}\n`).join(""));
    write("attention_group.ui.valid.ndjson", lines);
    // Mutating `shown` keeps the summary consistent with it, so only the named invariant breaks.
    const withShown = (line: Record<string, unknown>, shown: AttentionGroup) => ({
      ...line, shown,
      ...(line.stale ? {} : { sumWorking: shown === "working" ? 1 : 0, sumWaiting: shown === "needsYou" ? 1 : 0, sumDone: shown === "unread" ? 1 : 0 }),
    });
    const mutants: [string, number, (line: Record<string, unknown>) => Record<string, unknown>][] = [
      ["NoResurrectedSeen", 8, (line) => withShown(line, "unread")],
      ["StaleNeverLive", 15, (line) => ({ ...line, sumWorking: 1 })],
      ["SummaryMatchesModel", 1, (line) => ({ ...line, sumWorking: 0 })],
      ["ExpiredLeaseNotWorking", 3, (line) => withShown(line, "working")],
      ["LocalWorkBeatsOldSeen", 9, (line) => withShown(line, "seen")],
      ["NoStaleFrameAccepted", 6, (line) => ({ ...line, heldStamp: line.stamp })],
      ["JudgmentsMatchModel", 14, (line) => withShown(line, "seen")],
    ];
    for (const [invariant, index, mutate] of mutants) {
      write(`attention_group.ui.negative.${invariant}.ndjson`, lines.map((line, at) => (at === index ? mutate(line) : line)));
    }
  });

  it("drops a panel frame whose stamp is not newer than the held one", () => {
    const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread"), episode: 2, completedAtMs: at(4) };
    const held = applyPanelEvent(emptyPanelSnapshot(), { type: "panel.session", session: fleetSession("local", frame) } as never);
    const repeat = fleetSession("local", { ...frame, axes: axes("none", "stopped", "reported", "read") });
    expect(applyPanelEvent(held, { type: "panel.session", session: repeat } as never)).toBe(held);
  });

  it("never draws a completion the supervisor handles as unread", () => {
    const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 2, completedAtMs: at(4) };
    const entry = attentionBySessionIdFor({ ...getSessionStatusSnapshot(), sessions: [fleetSession("local", frame)] }, [])[BACKEND];
    expect(withAttention(undefined, entry)).toBeUndefined();
    expect(groupOf({ attention: entry })).toBe("seen");
    expect(groupOf({ ...local("done", { seen: true, source: undefined }), attention: entry })).toBe("seen");

    const ref = `local:${BACKEND}`;
    applySessionStatusEvent({ type: "panel.session", sessionRef: ref, session: fleetSession("local", frame) } as never);
    recordOptimisticAck(ref, "ep-2");
    const acked = attentionBySessionIdFor(getSessionStatusSnapshot(), [])[BACKEND];
    expect(groupOf({ ...local("working", { seen: false, source: undefined }), attention: acked })).toBe("seen");
  });

  it("lets fresh local work beat a stale failure and a remote read clear local waiting", () => {
    const failedSeen = { group: "seen" as const, read: true, outcome: "error" as const, failed: true };
    expect(groupOf({ ...local("working"), attention: failedSeen })).toBe("working");
    const answered = { group: "seen" as const, read: true, episodeId: "ep-3", lastSeenAtMs: at(16) };
    expect(groupOf({ ...local("waiting", { seen: false, episodeAtMs: at(14) }), attention: answered })).toBe("seen");
    expect(groupOf({ ...local("waiting", { seen: false, episodeAtMs: at(17) }), attention: answered })).toBe("needsYou");
  });
});
