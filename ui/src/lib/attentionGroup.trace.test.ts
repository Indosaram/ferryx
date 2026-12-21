// Drives the real attention fusion (attentionBySessionIdOf -> withAttention -> groupOf ->
// summarizeActivities) and effectiveAttentionGroup through one local and one paired session's life
// on a fake clock, and checks every judgment. With FERRYX_TRACE_OUT_DIR set it writes the steps
// for specs/AttentionGroupTrace.tla, plus a copy whose read completion comes back unread, which
// the trace spec must reject.
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { summarizeActivities, type TerminalActivity } from "./activity";
import {
  attentionBySessionIdOf,
  effectiveAttentionGroup,
  groupOf,
  withAttention,
  type AttentionGroup,
} from "./attentionGroup";
import type { AttentionAxes, FleetSession } from "./supervisorPanel/contract";

const T0 = Date.UTC(2026, 11, 21, 9, 0, 0);
const LEASE_MS = 5_000;
const BACKEND = "backend-1";
const at = (second: number) => T0 + second * 1_000;

type Snapshot = {
  readonly axes: AttentionAxes;
  /** The group the daemon published with the axes (Rust `attention_group`). */
  readonly group: AttentionGroup;
  readonly episode: number;
  readonly completedAtMs?: number;
  readonly lastSeenAtMs?: number;
  readonly leaseExpiresAtMs?: number;
  readonly stale?: boolean;
  readonly settled?: boolean;
  readonly snoozed?: boolean;
};

type Step =
  | { readonly reset: true }
  | {
      readonly hostId: string;
      readonly atMs: number;
      /** The daemon's newest episode, which the snapshot may lag behind. */
      readonly truthEpisode: number;
      readonly snapshot?: Snapshot;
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

const working1 = { axes: axes("none", "working", "none", "unread"), group: "working", episode: 1, leaseExpiresAtMs: at(1) + LEASE_MS } as const;
const done2 = { axes: axes("none", "stopped", "reported", "unread"), group: "unread", episode: 2, completedAtMs: at(5) } as const;
const read2 = { ...done2, axes: axes("none", "stopped", "reported", "read"), group: "seen", lastSeenAtMs: at(7) } as const;
const asks3 = { axes: axes("question", "stopped", "none", "unread"), group: "needsYou", episode: 3, completedAtMs: at(5), lastSeenAtMs: at(7) } as const;
const pairedWorking = { axes: axes("none", "working", "none", "unread"), group: "working", episode: 1, leaseExpiresAtMs: T0 } as const;
const pairedAsks = { axes: axes("question", "stopped", "none", "unread"), group: "needsYou", episode: 2 } as const;

const STEPS: readonly Step[] = [
  // A local pane starts work before any snapshot arrives.
  { hostId: "local", atMs: at(0), truthEpisode: 1, local: local("working"), shown: "working" },
  { hostId: "local", atMs: at(1), truthEpisode: 1, snapshot: working1, local: local("working"), shown: "working" },
  // The lease expired: only the pane's own working evidence still draws working.
  { hostId: "local", atMs: at(7), truthEpisode: 1, snapshot: working1, local: local("working"), shown: "working" },
  { hostId: "local", atMs: at(8), truthEpisode: 1, snapshot: working1, shown: "seen" },
  // A completion opens episode 2.
  { hostId: "local", atMs: at(9), truthEpisode: 2, snapshot: done2, local: local("done", { seen: false, episodeId: "ep-2" }), shown: "unread" },
  // The owner opened the tab; the daemon has not published the read yet.
  { hostId: "local", atMs: at(10), truthEpisode: 2, snapshot: done2, local: local("done", { seen: true, episodeId: "ep-2" }), shown: "unread" },
  { hostId: "local", atMs: at(11), truthEpisode: 2, snapshot: read2, local: local("done", { seen: true, episodeId: "ep-2" }), shown: "seen" },
  // New local work and a new question beat the older seen snapshot.
  { hostId: "local", atMs: at(12), truthEpisode: 2, snapshot: read2, local: local("working"), shown: "working" },
  { hostId: "local", atMs: at(13), truthEpisode: 3, snapshot: read2, local: local("waiting"), shown: "needsYou" },
  { hostId: "local", atMs: at(14), truthEpisode: 3, snapshot: asks3, local: local("waiting"), shown: "needsYou" },
  // Triage never hides a demand.
  { hostId: "local", atMs: at(15), truthEpisode: 3, snapshot: { ...asks3, settled: true, snoozed: true }, local: local("waiting"), shown: "needsYou" },
  // Answered: the agent works again under a fresh lease.
  {
    hostId: "local", atMs: at(16), truthEpisode: 3,
    snapshot: { ...asks3, axes: axes("none", "working", "none", "unread"), group: "working", leaseExpiresAtMs: at(16) + LEASE_MS },
    local: local("working"), shown: "working",
  },
  { reset: true },
  // A paired session: its host's lease does not count here, its watcher's stale flag does.
  { hostId: "laptop", atMs: at(20), truthEpisode: 1, snapshot: pairedWorking, shown: "working" },
  { hostId: "laptop", atMs: at(21), truthEpisode: 1, snapshot: { ...pairedWorking, stale: true }, shown: "working" },
  { hostId: "laptop", atMs: at(22), truthEpisode: 2, snapshot: { ...pairedAsks, stale: true }, shown: "needsYou" },
  { hostId: "laptop", atMs: at(23), truthEpisode: 2, snapshot: pairedAsks, shown: "needsYou" },
  // The supervisor takes the open question over.
  {
    hostId: "laptop", atMs: at(24), truthEpisode: 2,
    snapshot: { ...pairedAsks, axes: axes("question", "stopped", "none", "unread", "supervisor"), group: "seen" },
    shown: "seen",
  },
];

function fleetSession(hostId: string, snapshot: Snapshot): FleetSession {
  return {
    sessionRef: `${hostId}:${BACKEND}`,
    hostId,
    hostLabel: hostId,
    title: "task",
    cwd: "/repo",
    agent: "claude",
    state: snapshot.axes.activity === "working" ? "working" : "idle",
    stateSource: "provider",
    stateSinceMs: null,
    screenChangedAtMs: null,
    pendingPrompt: null,
    lastAssistantLine: null,
    updatedAtMs: Date.now(),
    stale: snapshot.stale ?? false,
    attention: { axes: snapshot.axes, group: snapshot.group },
    episodeId: `ep-${snapshot.episode}`,
    completedAtMs: snapshot.completedAtMs,
    lastSeenAtMs: snapshot.lastSeenAtMs,
    leaseExpiresAtMs: snapshot.leaseExpiresAtMs,
    ...(snapshot.settled ? { settledAtMs: Date.now() } : {}),
    ...(snapshot.snoozed ? { snoozeUntilMs: Date.now() + 60_000 } : {}),
  };
}

const episodeNumber = (episodeId: string | null | undefined) => (episodeId ? Number(episodeId.replace("ep-", "")) : 0);

function judge(step: Exclude<Step, { reset: true }>, index: number): Record<string, unknown> {
  vi.setSystemTime(step.atMs);
  const snapshot = step.snapshot;
  const session = snapshot ? fleetSession(step.hostId, snapshot) : undefined;
  const attention = session ? attentionBySessionIdOf([session])[BACKEND] : undefined;
  const merged = withAttention(step.local, attention);
  const shown = merged ? groupOf(merged) : "seen";
  const summary = summarizeActivities(merged ? [merged] : []);
  const ax = snapshot?.axes ?? axes("none", "stopped", "none", "read");
  const settled = snapshot?.settled ?? false;
  const snoozed = snapshot?.snoozed ?? false;
  // groupOf's own fallbacks: the daemon's timestamps first, then the pane's.
  const completedAtMs = attention?.completedAtMs ?? step.local?.completedAtMs;
  const lastSeenAtMs = attention?.lastSeenAtMs ?? step.local?.lastSeenAtMs;
  const leaseExpiresAtMs = attention?.leaseExpiresAtMs;
  const seen = step.local?.seen;
  return {
    step: index + 1,
    kind: "ui",
    truthEp: step.truthEpisode,
    snapPresent: attention !== undefined,
    ...ax,
    group: snapshot?.group ?? "seen",
    effective: effectiveAttentionGroup(ax, settled, snoozed),
    settled,
    snoozed,
    episode: snapshot ? episodeNumber(attention?.episodeId) : 0,
    compl: completedAtMs == null ? "none" : lastSeenAtMs == null || completedAtMs > lastSeenAtMs ? "unseen" : "seen",
    leaseLive: attention !== undefined && (leaseExpiresAtMs == null || leaseExpiresAtMs > Date.now()),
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
    sumStale: summary.hasStale === true,
  };
}

describe("attention group trace", () => {
  beforeEach(() => {
    vi.useFakeTimers({ now: T0 });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("fuses daemon snapshots with local evidence over time and exports the trace", () => {
    const lines: Record<string, unknown>[] = STEPS.map((step, index) => {
      if ("reset" in step) return { step: index + 1, kind: "reset" };
      const line = judge(step, index);
      expect(line.shown, `step ${index + 1}`).toBe(step.shown);
      return line;
    });

    const stale = lines.filter((line) => line.stale === true);
    expect(stale.length).toBeGreaterThan(0);
    for (const line of stale) {
      expect(line).toMatchObject({ sumWorking: 0, sumWaiting: 0, sumStale: true });
    }

    const dir = process.env.FERRYX_TRACE_OUT_DIR;
    if (!dir) return;
    mkdirSync(dir, { recursive: true });
    const write = (name: string, rows: readonly object[]) =>
      writeFileSync(join(dir, name), rows.map((row) => `${JSON.stringify(row)}\n`).join(""));
    write("attention_group.ui.valid.ndjson", lines);
    // The read completion of episode 2 comes back unread.
    write("attention_group.ui.negative.ndjson", lines.map((line, index) => (index === 6 ? { ...line, shown: "unread" } : line)));
  });
});
