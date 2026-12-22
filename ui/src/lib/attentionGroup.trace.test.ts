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
import {
  completionUnseen,
  effectiveAttentionGroup,
  groupOf,
  isSessionLeaseStale,
  readPostdatesEpisode,
  sessionLeaseExpiresAtMs,
  withAttention,
  type AttentionGroup,
} from "./attentionGroup";
import {
  applySessionStatusEvent,
  configureSessionStatusStoreSourceForTests,
  getSessionStatusSnapshot,
  isEpisodeOptimisticallyAcked,
  recordOptimisticAck,
  refreshSessionStatusStore,
  resetSessionStatusStoreForTests,
} from "./sessionStatusStore";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { applyPanelEvent } from "./supervisorPanel/model";
import { mergeUnmountedDaemonWorktreeActivities } from "../state/workspaceStore";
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
      // The watcher announces the held row again, same stamp, when it loses and regains the host.
      { atMs: at(31), truthEpisode: 1, truthRead: false, frame: { ...working, stamp: at(30), stale: true }, shown: "working" },
      { atMs: at(32), truthEpisode: 2, truthRead: false, frame: { ...asks, stamp: at(32), stale: true }, shown: "needsYou" },
      { atMs: at(33), truthEpisode: 2, truthRead: false, frame: { ...asks, stamp: at(32) }, shown: "needsYou" },
      // The supervisor takes the open question over.
      {
        atMs: at(34), truthEpisode: 2, truthRead: false,
        frame: { ...asks, stamp: at(34), axes: axes("question", "stopped", "none", "unread", "supervisor") }, shown: "seen",
      },
      // The host's clock runs ahead: its read of an older episode never hides the pane's new question.
      {
        atMs: at(35), truthEpisode: 3, truthRead: false,
        frame: { axes: axes("none", "stopped", "none", "read"), episode: 2, stamp: at(35), lastSeenAtMs: at(635) },
        local: local("waiting", { seen: false, episodeAtMs: at(35) }), shown: "needsYou",
      },
      // A completion the supervisor handles never pings, pane or not.
      {
        atMs: at(36), truthEpisode: 4, truthRead: false,
        frame: { axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 4, stamp: at(36), completedAtMs: at(36) },
        local: local("done", { seen: false, episodeAtMs: at(36) }), shown: "seen",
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
    // A late frame still says unread and is dropped; a repeat of the held read is harmless.
    { atMs: at(11), truthEpisode: 2, truthRead: true, frame: { ...done2, stamp: at(9) + 500 }, local: local("done", { seen: false, episodeAtMs: at(9) }), shown: "seen" },
    { atMs: at(12), truthEpisode: 2, truthRead: true, frame: { ...done2, stamp: at(10), axes: axes("none", "stopped", "reported", "read"), lastSeenAtMs: at(10) }, local: local("done", { seen: false, episodeAtMs: at(9) }), shown: "seen" },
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
      // The store takes a frame at least as new as its own, so the latest of a stamp is the held one.
      if (step.frame.stamp >= held) sent.set(step.frame.stamp, step.frame);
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
    const lease = !session || sessionLeaseExpiresAtMs(session) == null
      ? "none" : isSessionLeaseStale(session) ? "expired" : "live";
    const covers = attention !== undefined && step.local !== undefined && readPostdatesEpisode(attention, step.local);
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
        : completionUnseen(raw.completedAtMs, raw.lastSeenAtMs) ? "unseen" : "seen",
      lease,
      acked: raw ? isEpisodeOptimisticallyAcked(ref, `ep-${raw.episode}`) : false,
      covers,
      stale: attention?.stale === true,
      frameStale: hostId !== "local" && raw?.stale === true,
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
    // Soft: one wrong step must not hide the verdict on the later ones.
    expect.soft(shown, `step ${index + 1}`).toBe(step.shown);
    expect.soft(heldStamp, `step ${index + 1} held stamp`).toBeGreaterThanOrEqual(held);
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
    // The late frame was dropped; the repeat of the held stamp changed nothing.
    expect.soft(ui[6]).toMatchObject({ stamp: 9_500, heldStamp: 10_000 });
    expect.soft(ui[7]).toMatchObject({ stamp: 10_000, heldStamp: 10_000 });
    for (const line of lines.filter((row) => row.stale === true)) {
      expect.soft(line).toMatchObject({ sumWorking: 0, sumWaiting: 0 });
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
      ["StaleFollowsHost", 15, (line) => ({ ...line, stale: false })],
      ["SupervisorSnapshotNeverPings", 20, (line) => withShown(line, "unread")],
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

  // The paired rules of the scenario, each from a fresh store so each can fail on its own.
  it.each<[string, Frame, TerminalActivity | undefined, AttentionGroup]>([
    [
      "a paired host's read of an older episode never hides the pane's new question",
      { axes: axes("none", "stopped", "none", "read"), episode: 2, stamp: at(35), lastSeenAtMs: at(635) },
      local("waiting", { seen: false, episodeAtMs: at(35) }), "needsYou",
    ],
    [
      "a completion the supervisor handles never pings a pane that has not looked",
      { axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 4, stamp: at(36), completedAtMs: at(36) },
      local("done", { seen: false, episodeAtMs: at(36) }), "seen",
    ],
  ])("%s", (_name, frame, pane, expected) => {
    const session = fleetSession("laptop", frame);
    applySessionStatusEvent({ type: "panel.session", sessionRef: session.sessionRef, session } as never);
    const merged = withAttention(pane, attentionBySessionIdFor(getSessionStatusSnapshot(), [])[BACKEND]);
    expect(merged ? groupOf(merged) : "seen").toBe(expected);
  });

  it("drops an older panel frame in applyPanelEvent", () => {
    const frame = { stamp: at(5), axes: axes("none", "working", "none", "unread"), episode: 2 };
    const put = (snapshot: ReturnType<typeof emptyPanelSnapshot>, session: FleetSession) =>
      applyPanelEvent(snapshot, { type: "panel.session", session } as never);
    const held = put(emptyPanelSnapshot(), fleetSession("laptop", frame));
    expect(put(held, fleetSession("laptop", { ...frame, stamp: at(4) }))).toBe(held);
  });

  it("takes the held stamp announced again in applyPanelEvent", () => {
    const frame = { stamp: at(5), axes: axes("none", "working", "none", "unread"), episode: 2 };
    const put = (snapshot: ReturnType<typeof emptyPanelSnapshot>, session: FleetSession) =>
      applyPanelEvent(snapshot, { type: "panel.session", session } as never);
    const held = put(emptyPanelSnapshot(), fleetSession("laptop", frame));
    expect(put(held, fleetSession("laptop", { ...frame, stale: true })).sessions[0]?.stale).toBe(true);
  });

  it("takes the held stamp announced again in sessionStatusStore", () => {
    const frame = { stamp: at(5), axes: axes("none", "working", "none", "unread"), episode: 2 };
    const ref = `laptop:${BACKEND}`;
    applySessionStatusEvent({ type: "panel.session", sessionRef: ref, session: fleetSession("laptop", frame) } as never);
    applySessionStatusEvent({ type: "panel.session", sessionRef: ref, session: fleetSession("laptop", { ...frame, stale: true }) } as never);
    expect(attentionBySessionIdFor(getSessionStatusSnapshot(), [])[BACKEND]?.stale).toBe(true);
  });

  it("gives a session back to the owner when the owner row arrives at the supervised row's stamp", () => {
    const owner = { stamp: at(5), axes: axes("error", "stopped", "none", "unread"), episode: 2 };
    const ref = `local:${BACKEND}`;
    for (const ownership of ["supervisor", "owner"] as const) {
      applySessionStatusEvent({ type: "panel.session", sessionRef: ref,
        session: fleetSession("local", { ...owner, axes: { ...owner.axes, ownership } }) } as never);
    }
    expect(attentionBySessionIdFor(getSessionStatusSnapshot(), [])[BACKEND]?.group).toBe("needsYou");
  });

  // Coverage, not a regression test: the code before equal stamps were taken kept the loaded row too.
  it("keeps the loaded row over a held one of the same stamp", async () => {
    const frame = { stamp: at(5), axes: axes("none", "working", "none", "unread"), episode: 2 };
    const ref = `laptop:${BACKEND}`;
    configureSessionStatusStoreSourceForTests({
      load: async () => ({ ...emptyPanelSnapshot(), sessions: [fleetSession("laptop", { ...frame, stale: true })] }),
      subscribe: async () => () => {}, subscribeReachability: () => () => {},
    });
    applySessionStatusEvent({ type: "panel.session", sessionRef: ref, session: fleetSession("laptop", frame) } as never);
    await refreshSessionStatusStore();
    expect(getSessionStatusSnapshot().sessionsByRef.get(ref)?.stale).toBe(true);
  });

  it.each<[string, (status: ReturnType<typeof getSessionStatusSnapshot>) => unknown, unknown]>([
    [
      "attentionBySessionIdFor",
      (status) => attentionBySessionIdFor(status, [])[BACKEND]?.group,
      "seen",
    ],
    [
      "groupOf(session)",
      (status) => groupOf(status.sessions[0]!),
      "seen",
    ],
    [
      "withAttention(local working, entry)",
      (status) => groupOf(withAttention(local("working"), attentionBySessionIdFor(status, [])[BACKEND])!),
      "working",
    ],
    [
      "mergeUnmountedDaemonWorktreeActivities",
      (status) =>
        mergeUnmountedDaemonWorktreeActivities({
          mountedSummaries: {}, scopedSummaries: {}, daemonSessions: status.sessions, boundBackendKeys: new Set(),
          registeredProjects: [{ workspaceId: "default", repoRoot: "/repo", name: "repo" } as never], inactiveProjectWorktrees: {},
        }).worktreeActivityByKey,
      {},
    ],
  ])("derives a row once on %s", (_surface, read, expected) => {
    const session = fleetSession("local", {
      stamp: at(2), axes: axes("none", "working", "reported", "unread"), episode: 2,
      completedAtMs: at(1), leaseExpiresAtMs: at(3),
    });
    vi.setSystemTime(at(5));
    applySessionStatusEvent({ type: "panel.session", sessionRef: session.sessionRef, session } as never);
    expect(read(getSessionStatusSnapshot())).toEqual(expected);
  });

  it("never compares a paired host's read time with a local waiting episode", () => {
    const session = fleetSession("laptop", {
      stamp: at(50), axes: axes("none", "stopped", "none", "read"), episode: 1, lastSeenAtMs: at(650),
    });
    applySessionStatusEvent({ type: "panel.session", sessionRef: session.sessionRef, session } as never);
    const entry = attentionBySessionIdFor(getSessionStatusSnapshot(), [])[BACKEND];
    const question = local("waiting", { seen: false, episodeAtMs: at(100) });
    expect(groupOf(withAttention(question, entry)!)).toBe("needsYou");
  });

  it("never lets a local seen time swallow a paired host's next completion", () => {
    // A pane seen here, on a clock ahead of the host, does not swallow the host's next completion.
    const completed = { group: "seen" as const, pairedClock: true, completedAtMs: at(60), lastSeenAtMs: null };
    const stalePane = local("done", { seen: false, source: undefined, lastSeenAtMs: at(700) });
    expect(withAttention(stalePane, completed)?.lastSeenAtMs).toBeNull();
  });

  it.each<[string, () => unknown, unknown]>([
    [
      "with undefined local activity",
      () => {
        const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 2, completedAtMs: at(4) };
        const entry = attentionBySessionIdFor({ ...getSessionStatusSnapshot(), sessions: [fleetSession("local", frame)] }, [])[BACKEND];
        return withAttention(undefined, entry);
      },
      undefined,
    ],
    [
      "in groupOf({ attention })",
      () => {
        const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 2, completedAtMs: at(4) };
        const entry = attentionBySessionIdFor({ ...getSessionStatusSnapshot(), sessions: [fleetSession("local", frame)] }, [])[BACKEND];
        return groupOf({ attention: entry });
      },
      "seen",
    ],
    [
      "with seen local done",
      () => {
        const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 2, completedAtMs: at(4) };
        const entry = attentionBySessionIdFor({ ...getSessionStatusSnapshot(), sessions: [fleetSession("local", frame)] }, [])[BACKEND];
        return groupOf({ ...local("done", { seen: true, source: undefined }), attention: entry });
      },
      "seen",
    ],
    [
      "with an optimistic ack over unseen local working",
      () => {
        const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 2, completedAtMs: at(4) };
        const ref = `local:${BACKEND}`;
        applySessionStatusEvent({ type: "panel.session", sessionRef: ref, session: fleetSession("local", frame) } as never);
        recordOptimisticAck(ref, "ep-2");
        const acked = attentionBySessionIdFor(getSessionStatusSnapshot(), [])[BACKEND];
        return groupOf({ ...local("working", { seen: false, source: undefined }), attention: acked });
      },
      "seen",
    ],
    [
      "with unseen local done over a supervisor completion",
      () => {
        const frame = { stamp: at(5), axes: axes("none", "stopped", "reported", "unread", "supervisor"), episode: 2, completedAtMs: at(4) };
        const judged = attentionBySessionIdFor({ ...getSessionStatusSnapshot(), sessions: [fleetSession("local", frame)] }, [])[BACKEND];
        return groupOf({ ...local("done", { seen: false, source: undefined }), attention: judged });
      },
      "seen",
    ],
    [
      "with unseen local done over a supervisor error",
      () => {
        const frame = {
          stamp: at(5), axes: axes("error", "stopped", "none", "unread", "supervisor"),
          episode: 2, completedAtMs: at(4), outcome: "error" as const,
        };
        const judged = attentionBySessionIdFor({ ...getSessionStatusSnapshot(), sessions: [fleetSession("local", frame)] }, [])[BACKEND];
        return groupOf({ ...local("done", { seen: false, source: undefined }), attention: judged });
      },
      "seen",
    ],
  ])("never draws a completion the supervisor handles as unread (%s)", (_label, evaluate, expected) => {
    expect(evaluate()).toBe(expected);
  });

  it("lets fresh local work beat a stale failure", () => {
    const failedSeen = { group: "seen" as const, read: true, outcome: "error" as const, failed: true };
    expect(groupOf({ ...local("working"), attention: failedSeen })).toBe("working");
  });

  it("lets a remote read clear earlier local waiting", () => {
    const answered = { group: "seen" as const, read: true, episodeId: "ep-3", lastSeenAtMs: at(16) };
    expect(groupOf({ ...local("waiting", { seen: false, episodeAtMs: at(14) }), attention: answered })).toBe("seen");
  });

  it("keeps newer local waiting over an earlier remote read", () => {
    const answered = { group: "seen" as const, read: true, episodeId: "ep-3", lastSeenAtMs: at(16) };
    expect(groupOf({ ...local("waiting", { seen: false, episodeAtMs: at(17) }), attention: answered })).toBe("needsYou");
  });
});
