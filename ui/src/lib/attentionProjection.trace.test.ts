// Drives the real Dock badge path - selectUnifiedInboxItems, selectUnifiedAttentionCounts and
// createBadgeWriteQueue - through sessions, stale hosts, closes, a leader handover and set-badge
// IPCs whose completions the test orders, and writes the run as an NDJSON trace that
// specs/BadgeConsistencyTrace.tla validates. A second trace replays the same changes through the
// write path App.tsx used before the queue (one IPC per change, completing newest first); TLC
// must reject it, as it must reject a third trace where a backend without the write-order fence
// lets the old leader's write, finishing after the new leader's, stay on the Dock.
import { mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import {
  createBadgeWriteQueue,
  selectUnifiedAttentionCounts,
  selectUnifiedInboxItems,
} from "./attentionProjection";
import type { Attention, AttentionGroup, FleetSession } from "./supervisorPanel/contract";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";

const NOW = Date.UTC(2026, 11, 21, 12, 0, 0);

type ModelSession = { group: AttentionGroup; stale: boolean; closed: boolean };
type TraceEvent = Record<string, unknown>;

/** A session ref per model session: s1 is local (stale = an expired working lease), s2 and s3 sit
 * on a paired host (stale = its watcher can't reach it). */
const REFS: Record<string, string> = { s1: "local:s1", s2: "mac:s2", s3: "mac:s3" };

function attentionOf(group: AttentionGroup): Attention {
  return {
    group,
    axes: {
      demand: group === "needsYou" ? "approval" : "none",
      activity: group === "working" ? "working" : "stopped",
      completion: group === "unread" ? "reported" : "none",
      read: group === "seen" ? "read" : "unread",
      ownership: "owner",
    },
  };
}

function fleetSession(id: string, session: ModelSession): FleetSession {
  const sessionRef = REFS[id]!;
  const hostId = sessionRef.slice(0, sessionRef.indexOf(":"));
  const local = hostId === "local";
  return {
    sessionRef, hostId, hostLabel: hostId, title: id, cwd: `/work/${id}`, agent: "claude",
    state: "idle", stateSource: "provider", stateSinceMs: NOW - 60_000, screenChangedAtMs: NOW - 30_000,
    pendingPrompt: null, lastAssistantLine: null, updatedAtMs: NOW,
    stale: !local && session.stale,
    ...(local && session.stale ? { leaseExpiresAtMs: NOW - 1 } : {}),
    attention: attentionOf(session.group),
  };
}

function projectedDockBadge(sessions: ReadonlyMap<string, ModelSession>): number {
  const snapshot = {
    ...emptyPanelSnapshot(),
    sessions: [...sessions].filter(([, session]) => !session.closed).map(([id, session]) => fleetSession(id, session)),
  };
  const items = selectUnifiedInboxItems({ snapshot, nowMs: NOW, isAcknowledged: () => false });
  return selectUnifiedAttentionCounts(items).dockBadge;
}

/** The count BadgeConsistency.tla defines, computed independently of the projection. */
function modelCount(sessions: ReadonlyMap<string, ModelSession>): number {
  return [...sessions.values()].filter((session) => !session.closed
    && (session.group === "unread" || (session.group === "needsYou" && !session.stale))).length;
}

/** Records events and owns the fake native side. Like src-tauri BadgeWriteOrder, it numbers each
 * write on arrival and, when `fenced`, drops a write older than the last one applied. */
class Harness {
  readonly events: TraceEvent[] = [];
  readonly sessions = new Map<string, ModelSession>();
  readonly inFlight: { window: string; count: number; finish: () => void }[] = [];
  leader = "none";
  dock = 0;
  private nextSeq = 1;
  private applied = 0;

  private readonly fenced: boolean;

  constructor(fenced = true) {
    this.fenced = fenced;
  }

  record(event: string, fields: Record<string, unknown>) {
    this.events.push({ step: this.events.length + 1, event, ...fields });
  }

  change(id: string, patch: Partial<ModelSession>) {
    const next = { group: "seen" as AttentionGroup, stale: false, closed: false, ...this.sessions.get(id), ...patch };
    this.sessions.set(id, next);
    const dockBadge = projectedDockBadge(this.sessions);
    expect(dockBadge).toBe(modelCount(this.sessions));
    this.record("session", { session: id, ...next, dockBadge });
    return dockBadge;
  }

  handOver(window: string) {
    this.leader = window;
    this.record("leader", { window });
  }

  send(window: string, count: number): Promise<unknown> {
    const seq = this.nextSeq++;
    this.record("send", { window, count, seq });
    return new Promise((resolve) => {
      this.inFlight.push({ window, count, finish: () => {
        const stale = this.fenced && seq < this.applied;
        if (!stale) {
          this.dock = count;
          this.applied = seq;
        }
        this.record("complete", { window, count, seq });
        resolve({ supported: true, count, ...(stale ? { stale } : {}) });
      } });
    });
  }

  async finish(index = 0) {
    const [ipc] = this.inFlight.splice(index, 1);
    expect(ipc).toBeDefined();
    ipc!.finish();
    await drainMicrotasks();
  }

  settled() {
    expect(this.inFlight).toEqual([]);
    this.record("settled", { badge: this.dock });
  }
}

/** Runs the promise reactions already queued; no timers involved. */
async function drainMicrotasks() {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
}

function writeTrace(name: string, events: readonly TraceEvent[]): string {
  const dir = process.env.FERRYX_TRACE_OUT_DIR ?? join(tmpdir(), "ferryx-t5-traces");
  mkdirSync(dir, { recursive: true });
  const path = join(dir, name);
  writeFileSync(path, `${events.map((event) => JSON.stringify(event)).join("\n")}\n`);
  return path;
}

describe("BadgeConsistency trace", () => {
  it("settles the Dock on the projected count across stale hosts, closes and a leader handover", async () => {
    const h = new Harness();
    const windows = ["w1", "w2"] as const;
    const queues = Object.fromEntries(windows.map((window) => [window,
      createBadgeWriteQueue(() => h.leader === window, (error) => { throw error; })])) as Record<string, ReturnType<typeof createBadgeWriteQueue>>;
    // Mirrors App.tsx UnifiedAttentionEffects: only the leader hands its count to its queue.
    const effect = (count: number) => {
      const window = h.leader;
      h.record("push", { window, count });
      queues[window]!(() => h.send(window, count));
    };

    h.handOver("w1");
    effect(h.change("s1", { group: "needsYou" }));
    expect(h.inFlight.map((ipc) => ipc.count)).toEqual([1]);
    effect(h.change("s2", { group: "unread" }));
    effect(h.change("s3", { group: "working" }));
    // The queue holds the newer counts back while the first IPC is out.
    expect(h.inFlight.map((ipc) => ipc.count)).toEqual([1]);
    await h.finish();
    expect(h.inFlight.map((ipc) => ipc.count)).toEqual([2]);
    // An unreachable host keeps its completion; an expired local lease drops its demand.
    effect(h.change("s2", { stale: true }));
    effect(h.change("s1", { stale: true }));
    await h.finish();
    await h.finish();
    expect(h.dock).toBe(1);
    h.settled();

    h.handOver("w2");
    effect(projectedDockBadge(h.sessions));
    await h.finish();
    effect(h.change("s1", { stale: false }));
    effect(h.change("s2", { closed: true }));
    await h.finish();
    await h.finish();
    expect(h.dock).toBe(1);
    h.settled();

    effect(h.change("s3", { group: "seen" }));
    effect(h.change("s1", { closed: true }));
    await h.finish();
    await h.finish();
    expect(h.dock).toBe(0);
    h.settled();

    // w2 hands leadership back while its write is still out; w1's newer write finishes first.
    effect(h.change("s3", { group: "needsYou" }));
    h.handOver("w1");
    effect(h.change("s2", { closed: false, group: "unread", stale: false }));
    expect(h.inFlight.map((ipc) => [ipc.window, ipc.count])).toEqual([["w2", 1], ["w1", 2]]);
    await h.finish(1);
    await h.finish(0);
    expect(h.dock).toBe(2);
    h.settled();

    const path = writeTrace("badge_consistency.valid.ndjson", h.events);
    expect(path.endsWith("badge_consistency.valid.ndjson")).toBe(true);
  });

  it("records the pre-queue write path, whose older IPC finishing last leaves a stale Dock", async () => {
    const h = new Harness(false);
    // App.tsx before createBadgeWriteQueue, on a backend before BadgeWriteOrder: every change sent
    // its own IPC at once and the last one to finish won.
    const effect = (count: number) => {
      h.record("push", { window: h.leader, count });
      void h.send(h.leader, count);
    };
    h.handOver("w1");
    effect(h.change("s1", { group: "needsYou" }));
    effect(h.change("s2", { group: "unread" }));
    expect(h.inFlight.map((ipc) => ipc.count)).toEqual([1, 2]);
    await h.finish(1);
    await h.finish(0);
    expect(h.dock).toBe(1);
    expect(modelCount(h.sessions)).toBe(2);
    h.settled();
    writeTrace("badge_consistency.negative.ndjson", h.events);
  });

  it("records an unfenced backend, where the old leader's write finishing last leaves a stale Dock", async () => {
    const h = new Harness(false);
    const queues = Object.fromEntries(["w1", "w2"].map((window) => [window,
      createBadgeWriteQueue(() => h.leader === window, (error) => { throw error; })]));
    const effect = (count: number) => {
      const window = h.leader;
      h.record("push", { window, count });
      queues[window]!(() => h.send(window, count));
    };
    h.handOver("w1");
    effect(h.change("s1", { group: "needsYou" }));
    h.handOver("w2");
    effect(h.change("s2", { group: "unread" }));
    await h.finish(1);
    await h.finish(0);
    expect(h.dock).toBe(1);
    expect(modelCount(h.sessions)).toBe(2);
    h.settled();
    writeTrace("badge_consistency.cross_window.negative.ndjson", h.events);
  });

  it("drops a waiting write once the window is no longer the leader", async () => {
    let leader = true;
    const sent: number[] = [];
    const finishers: (() => void)[] = [];
    const queue = createBadgeWriteQueue(() => leader, (error) => { throw error; });
    const write = (count: number) => () => new Promise<void>((resolve) => {
      sent.push(count);
      finishers.push(resolve);
    });
    queue(write(1));
    queue(write(2));
    leader = false;
    finishers.shift()!();
    await drainMicrotasks();
    expect(sent).toEqual([1]);
    leader = true;
    queue(write(3));
    expect(sent).toEqual([1, 3]);
  });

  it("reports a failed write and still sends the newest waiting count", async () => {
    const errors: unknown[] = [];
    const sent: number[] = [];
    const settle: ((ok: boolean) => void)[] = [];
    const queue = createBadgeWriteQueue(() => true, (error) => errors.push(error));
    const write = (count: number) => () => new Promise<void>((resolve, reject) => {
      sent.push(count);
      settle.push((ok) => (ok ? resolve() : reject(new Error(`badge ${count} failed`))));
    });
    queue(write(1));
    queue(write(2));
    queue(write(3));
    settle.shift()!(false);
    await drainMicrotasks();
    expect(errors).toEqual([new Error("badge 1 failed")]);
    expect(sent).toEqual([1, 3]);
  });
});
