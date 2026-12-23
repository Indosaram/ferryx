// Drives the real Dock badge count - selectUnifiedInboxItems and selectUnifiedAttentionCounts -
// through fleet sessions (local and paired), stale demand, closes, decisions, a workspace pane
// bound to a fleet session, a local-only pane and another window's items, and writes the run as
// an NDJSON trace that specs/BadgeConsistencyTrace.tla checks against its own count definition.
// The backend write order is traced from Rust (src-tauri/src/ipc/notifications.rs tests).
import { mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import type { TerminalActivity } from "./activity";
import { isDemandLive } from "./attentionGroup";
import {
  selectUnifiedAttentionCounts,
  selectUnifiedInboxItems,
  type UnifiedInboxItem,
} from "./attentionProjection";
import type { Attention, AttentionGroup, Escalation, FleetSession } from "./supervisorPanel/contract";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";

const NOW = Date.UTC(2026, 11, 21, 12, 0, 0);

type ModelSession = { group: AttentionGroup; stale: boolean; closed: boolean };
type TraceEvent = Record<string, unknown>;

/** s1 is local (stale = an expired working lease); s2 and s3 sit on a paired host (stale = its
 * watcher can't reach it). */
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

function escalation(id: string): Escalation {
  return {
    sessionRef: REFS[id]!,
    prompt: { promptId: `prompt-${id}`, kind: "approval", question: `Allow ${id}?`, command: null,
      options: ["Allow", "Deny"], screenRevision: `rev-${id}` },
    recommendedIndex: 0, reason: "recommended", createdAtMs: NOW - 5_000,
  };
}

const PANE_STATE: Record<AttentionGroup, Pick<TerminalActivity, "state" | "seen">> = {
  needsYou: { state: "waiting" }, unread: { state: "done" }, working: { state: "working" }, seen: { state: "done", seen: true },
};

/** Owns the projection inputs and records every change with the count the projection gives. */
class Harness {
  readonly events: TraceEvent[] = [];
  readonly sessions = new Map<string, ModelSession>();
  readonly decisions = new Set<string>();
  readonly panes = new Map<string, AttentionGroup>();
  readonly peers = new Set<string>();

  record(event: string, fields: Record<string, unknown>) {
    const dockBadge = this.dockBadge();
    expect(dockBadge).toBe(this.modelCount());
    this.events.push({ step: this.events.length + 1, event, ...fields, dockBadge });
  }

  session(id: string, patch: Partial<ModelSession>) {
    const next = { group: "seen" as AttentionGroup, stale: false, closed: false, ...this.sessions.get(id), ...patch };
    this.sessions.set(id, next);
    this.record("session", { session: id, ...next });
  }

  decision(id: string, open: boolean) {
    if (open) this.decisions.add(id);
    else this.decisions.delete(id);
    this.record("decision", { session: id, open });
  }

  pane(key: string, group: AttentionGroup) {
    this.panes.set(key, group);
    this.record("pane", { key, group });
  }

  peer(key: string, present: boolean) {
    if (present) this.peers.add(key);
    else this.peers.delete(key);
    this.record("peer", { key, present });
  }

  /** The count the real projection puts on the Dock. */
  dockBadge(): number {
    const open = [...this.sessions].filter(([, session]) => !session.closed);
    // s2's pane, while s2 is in the fleet: its row is the fleet session's, keyed by the same ref.
    const bound = open.some(([id]) => id === "s2") ? [{ sessionId: "bound", sessionRef: REFS.s2!, backendSessionId: "s2" }] : [];
    const snapshot = { ...emptyPanelSnapshot(),
      sessions: open.map(([id, session]) => fleetSession(id, session)),
      decisions: [...this.decisions].map(escalation) };
    const items = selectUnifiedInboxItems({ snapshot, nowMs: NOW, isAcknowledged: () => false,
      workspaces: [{ workspaceId: "ws", hostId: "mac",
        sessions: [...bound, ...[...this.panes.keys()].map((key) => ({ sessionId: key }))],
        activityBySessionId: { bound: { state: "waiting", title: "s2", isAgent: true },
          ...Object.fromEntries([...this.panes].map(([key, group]) => [key, { ...PANE_STATE[group], title: key, isAgent: true }])) } }],
      peerWindowItems: [...this.peers].map((key): UnifiedInboxItem => ({ key, kind: "question",
        sessionRef: REFS[key] ?? null, backendSessionId: null, workspaceId: null, sessionId: null, tabId: null,
        worktreePath: null, title: key, locationLabel: "peer", hostLabel: null, reason: null,
        returnAtMs: NOW, episodeId: null, promptId: null, decision: null })) });
    return selectUnifiedAttentionCounts(items).dockBadge;
  }

  /** The count BadgeConsistency.tla defines, computed without the projection. */
  modelCount(): number {
    const rows = new Set<string>();
    for (const [id, session] of this.sessions) {
      if (session.closed) continue;
      if (session.group === "unread" || (session.group === "needsYou" && !session.stale)) rows.add(id);
      if (this.decisions.has(id) && !session.stale && session.group !== "working") rows.add(id);
    }
    for (const [key, group] of this.panes) if (group === "needsYou" || group === "unread") rows.add(`ws:${key}`);
    for (const key of this.peers) rows.add(key);
    return rows.size;
  }
}

function writeTrace(name: string, events: readonly TraceEvent[]): string {
  const dir = process.env.FERRYX_TRACE_OUT_DIR ?? join(tmpdir(), "ferryx-t5-traces");
  mkdirSync(dir, { recursive: true });
  const path = join(dir, name);
  writeFileSync(path, `${events.map((event) => JSON.stringify(event)).join("\n")}\n`);
  return path;
}

function mutateDockBadge(events: readonly TraceEvent[], step: number): TraceEvent[] {
  return events.map((event) => event.step === step ? { ...event, dockBadge: (event.dockBadge as number) + 1 } : event);
}

describe("BadgeConsistency count trace", () => {
  it("counts live demand, unread completions, live decisions, panes and peer items once each", () => {
    const h = new Harness();
    h.session("s1", { group: "needsYou" });
    h.session("s2", { group: "unread" });
    h.session("s3", { group: "working" });
    h.pane("p1", "needsYou");
    h.peer("peer:1", true);
    h.peer("s1", true);
    h.peer("s1", false);
    // Stale demand counts nowhere; a stale host's reported completion still counts.
    h.session("s1", { stale: true });
    h.session("s2", { group: "needsYou", stale: true });
    const staleDemandStep = h.events.length;
    h.session("s2", { group: "unread" });
    h.session("s3", { group: "seen" });
    h.decision("s3", true);
    h.decision("s1", true);
    const staleDecisionStep = h.events.length;
    h.session("s1", { stale: false, group: "working" });
    h.session("s3", { closed: true });
    h.pane("p1", "seen");
    h.peer("peer:1", false);
    h.session("s1", { group: "seen" });
    h.decision("s1", false);
    h.session("s2", { group: "seen" });
    expect(h.dockBadge()).toBe(0);
    writeTrace("badge_count.valid.ndjson", h.events);
    writeTrace("badge_count.stale_counted.negative.ndjson", mutateDockBadge(h.events, staleDemandStep));
    writeTrace("badge_count.stale_decision.negative.ndjson", mutateDockBadge(h.events, staleDecisionStep));
  });

  it("drops a decision whose session left the fleet", () => {
    const h = new Harness();
    h.session("s3", { group: "seen" });
    h.decision("s3", true);
    expect(h.dockBadge()).toBe(1);
    h.session("s3", { closed: true });
    expect(h.dockBadge()).toBe(0);
  });

  it("treats a missing, lease-expired or unreachable session's demand as not live", () => {
    expect(isDemandLive(undefined, NOW)).toBe(false);
    expect(isDemandLive(fleetSession("s1", { group: "needsYou", stale: true, closed: false }), NOW)).toBe(false);
    expect(isDemandLive(fleetSession("s2", { group: "needsYou", stale: true, closed: false }), NOW)).toBe(false);
    expect(isDemandLive(fleetSession("s2", { group: "needsYou", stale: false, closed: false }), NOW)).toBe(true);
  });
});
