// The attention group a session is drawn under. The daemon judges it once (Rust
// `attention_group` in crates/ferryx-hub/src/supervisor/panel_contract.rs); every surface reads it
// through `groupOf`, which also protects fresh local terminal evidence from an older Seen snapshot.
// This is the only state-to-group mapping in ui/src.
import type { TerminalActivity } from "./activity";
import type { Attention, AttentionAxes, AttentionGroup, FleetSession } from "./supervisorPanel/contract";

export type { Attention, AttentionGroup } from "./supervisorPanel/contract";

export function effectiveAttentionGroup(
  axes: AttentionAxes,
  settledForEpisode: boolean,
  snoozedActive: boolean,
): AttentionGroup {
  if (axes.demand !== "none") return "needsYou";
  if (axes.ownership === "supervisor") return axes.activity === "working" ? "working" : "seen";
  if (axes.activity === "working") return "working";
  if (axes.completion === "reported" && axes.read === "unread") {
    return settledForEpisode || snoozedActive ? "seen" : "unread";
  }
  return "seen";
}

/** The daemon's judgment per backend session id; a session without one is absent. */
export type SessionAttention = Pick<Attention, "group"> & {
  readonly axes?: Attention["axes"];
  readonly episodeId?: string | null;
  readonly completedAtMs?: number | null;
  readonly lastSeenAtMs?: number | null;
  readonly leaseExpiresAtMs?: number | null;
  readonly failed?: boolean;
  readonly outcome?: "done" | "error" | null;
  readonly read?: boolean;
  /** The timestamps above are a paired host's clock, never comparable with this device's. */
  readonly pairedClock?: boolean;
  readonly kind?: TerminalActivity["kind"];
  /** Positive process-exit evidence, not inferred from an idle or Seen snapshot. */
  readonly exited?: boolean;
  /** A paired session its host watcher can't reach: drawn as stale, never as live work. */
  readonly stale?: boolean;
};

export type AttentionBySessionId = Readonly<Record<string, SessionAttention>>;

export type GroupSource = {
  /** The daemon's judgment, fused with fresh local terminal evidence. */
  readonly attention?: SessionAttention | null;
  readonly source?: "screen" | "title";
  readonly episodeId?: string | null;
  readonly episodeAtMs?: number;
  readonly completedAtMs?: number | null;
  readonly lastSeenAtMs?: number | null;
  readonly outcome?: "done" | "error" | null;
  readonly health?: FleetSession["health"];
  /** Old-peer fallback: a FleetSession state or a local pane activity state. */
  readonly state?: string | null;
  /** A local pane activity the owner has already looked at. */
  readonly seen?: boolean;
  /** A fresh failed health report (old peers only; the daemon folds health into its axes). */
  readonly failed?: boolean;
};

/** Whether a completion has not been looked at; both times must come from one clock. */
export function completionUnseen(completedAtMs: number, lastSeenAtMs: number | null | undefined): boolean {
  return lastSeenAtMs == null || completedAtMs > lastSeenAtMs;
}

/**
 * Whether the daemon recorded a read after the pane's attention episode began. The pane times its
 * episode on this device's clock, so a paired host's read time cannot be compared with it.
 */
export function readPostdatesEpisode(daemon: SessionAttention, source: GroupSource): boolean {
  return !daemon.pairedClock && source.episodeAtMs != null && daemon.lastSeenAtMs != null
    && daemon.lastSeenAtMs >= source.episodeAtMs;
}

export function groupOf(source: GroupSource): AttentionGroup {
  const daemon = source.attention;
  if (daemon?.group === "needsYou" || daemon?.group === "unread") return daemon.group;
  if (daemon?.group === "working" && (daemon.leaseExpiresAtMs == null || daemon.leaseExpiresAtMs > Date.now())) return "working";
  const hasLocalEvidence = source.source === "screen" || source.source === "title" || source.seen !== undefined;
  // A read the daemon recorded covers the pane's episode when it names the same episode, or (local
  // entries carry no episode id) when it was made after the pane's attention episode began: the
  // owner answered or opened it on another device. Rust `attention_group`: a read demand is seen.
  const episodeMatchedRead = daemon?.read === true && (
    (daemon.episodeId != null && daemon.episodeId === source.episodeId)
    || (source.episodeId == null && source.state === "waiting" && readPostdatesEpisode(daemon, source)));
  const daemonSeen = Boolean(daemon?.axes ? (daemon.group === "seen" || daemon.axes.read === "read") : daemon?.read === true);
  const daemonAcknowledged = !hasLocalEvidence && source.state !== "working" && daemonSeen;
  const acknowledged = Boolean(source.seen) || episodeMatchedRead || daemonAcknowledged;
  // Fresh local work outranks an older seen judgment, including its stale failure or error.
  const liveLocal = (source.source === "screen" || source.source === "title")
    && (source.state === "working" || source.state === "waiting") && !source.seen;
  if (daemon?.group === "seen" && liveLocal && !episodeMatchedRead && !daemon.exited) {
    return source.state === "working" ? "working" : "needsYou";
  }
  // A session the supervisor handles is working or seen, never an owner ping (Rust `attention_group`).
  if (daemon?.axes?.ownership === "supervisor" && !liveLocal) return "seen";
  if (!acknowledged && (source.failed || source.health?.type === "failed" || source.outcome === "error" || daemon?.failed || daemon?.outcome === "error")) return "needsYou";
  if (daemon) {
    // A judgment that carries its axes already weighed the completion against the read. One without
    // them (an older daemon) is checked by the timestamps below unless the daemon recorded the read.
    if (daemon.group === "seen" && (daemon.axes
      ? acknowledged || (!hasLocalEvidence && daemon.axes.read === "read")
      : daemonAcknowledged || episodeMatchedRead)) return "seen";
    // A paired host's times pair only with each other, ours only with ours.
    const [completedAtMs, lastSeenAtMs] = !daemon.pairedClock
      ? [daemon.completedAtMs ?? source.completedAtMs, daemon.lastSeenAtMs ?? source.lastSeenAtMs]
      : daemon.completedAtMs != null
        ? [daemon.completedAtMs, daemon.lastSeenAtMs]
        : [source.completedAtMs, source.lastSeenAtMs];
    if (completedAtMs != null) return completionUnseen(completedAtMs, lastSeenAtMs) ? "unread" : "seen";
    if (daemon.group === "seen") return "seen";
    // An expired working lease is no longer evidence of ongoing work.
  }
  if (source.state !== "working" && source.state !== "waiting" && source.state !== "blocked" && source.completedAtMs != null) {
    return completionUnseen(source.completedAtMs, source.lastSeenAtMs) ? "unread" : "seen";
  }
  switch (source.state) {
    case "working":
      return "working";
    case "blocked":
    case "waiting":
      return source.seen ? "seen" : "needsYou";
    case "done":
      return source.seen ? "seen" : "unread";
    default:
      return "seen";
  }
}

/** The pane activity state a group is drawn with; a seen session draws no state. */
export function activityStateOfGroup(group: AttentionGroup): "working" | "waiting" | "done" | null {
  switch (group) {
    case "needsYou":
      return "waiting";
    case "unread":
      return "done";
    case "working":
      return "working";
    case "seen":
      return null;
  }
}

/**
 * The backend session id a `<hostId>:<backendSessionId>` ref names.
 * Relay host ids (`https://relay.ferryx.dev/host/<machine>:<backendId>`) contain scheme/port
 * colons, so split after `/host/` before taking the trailing backend session id.
 */
export function backendSessionIdOf(sessionRef: string): string {
  const first = sessionRef.indexOf(":");
  if (first < 0) return sessionRef;
  let at = first;
  if (sessionRef.startsWith("://", first)) {
    const marker = sessionRef.indexOf("/host/", first + 3);
    if (marker >= 0) {
      const colon = sessionRef.indexOf(":", marker + "/host/".length);
      if (colon >= 0) at = colon;
    }
  }
  return sessionRef.slice(at + 1);
}

/** The host id a `<hostId>:<backendSessionId>` ref names (`local` for this machine); null for a bare id. */
export function hostIdOf(sessionRef: string): string | null {
  const backend = backendSessionIdOf(sessionRef);
  return backend.length < sessionRef.length ? sessionRef.slice(0, sessionRef.length - backend.length - 1) : null;
}

/**
 * The lease a surface may judge a session by. A paired host's clock may skew from ours, so only a
 * local session's lease counts; a paired session follows its host watcher's `stale` flag instead.
 */
export function sessionLeaseExpiresAtMs(session: Pick<FleetSession, "hostId" | "leaseExpiresAtMs">): number | null | undefined {
  return isLocalHostId(session.hostId) ? session.leaseExpiresAtMs : undefined;
}

/** The host id this machine's own sessions carry. */
export const LOCAL_HOST_ID = "local";

export function isLocalHostId(hostId: string): boolean {
  return hostId === LOCAL_HOST_ID;
}

/** A paired session its host watcher can no longer reach: it keeps its last group, drawn as stale. */
export function isPairedSessionStale(session: Pick<FleetSession, "hostId" | "stale">): boolean {
  return !isLocalHostId(session.hostId) && session.stale;
}

/** A working or needs-you claim whose local lease ran out. */
export function isSessionLeaseStale(session: FleetSession, nowMs = Date.now()): boolean {
  const leaseExpiresAtMs = sessionLeaseExpiresAtMs(session);
  return leaseExpiresAtMs != null && nowMs > leaseExpiresAtMs;
}

/**
 * Whether a fleet session's demand counts on any attention surface (Dock, Inbox, Worktrees rail,
 * Supervisor screen): the session is still in the fleet, its local working lease has not
 * expired and its paired host is reachable. A needsYou session or a decision that fails this
 * counts nowhere; a reported completion (unread) still counts.
 */
export function isDemandLive(session: FleetSession | undefined, nowMs: number): session is FleetSession {
  return session !== undefined && !isSessionLeaseStale(session, nowMs) && !isPairedSessionStale(session);
}

/** The judged sessions of a panel snapshot, keyed by backend session id. */
export function attentionBySessionIdOf(sessions: readonly FleetSession[]): AttentionBySessionId {
  const result: Record<string, SessionAttention> = {};
  for (const session of sessions) {
    if (session.attention) {
      const { episodeId, completedAtMs, lastSeenAtMs, outcome } = session;
      const leaseExpiresAtMs = sessionLeaseExpiresAtMs(session);
      result[backendSessionIdOf(session.sessionRef)] = {
        group: session.attention.group,
        axes: session.attention.axes,
        episodeId, completedAtMs, lastSeenAtMs, leaseExpiresAtMs, outcome,
        ...(session.health?.type === "failed" ? { failed: true } : {}),
        ...(isPairedSessionStale(session) ? { stale: true } : {}),
        read: session.attention.axes?.read === "read",
        ...(isLocalHostId(session.hostId) ? {} : { pairedClock: true }),
        ...(session.pendingPrompt ? { kind: session.pendingPrompt.kind === "question" ? "question" : "permission" } as const : {}),
      };
    }
  }
  return result;
}

/** The last-seen time laid over a pane, in the same clock as the completion time beside it. */
function lastSeenOf(
  activity: TerminalActivity | undefined,
  attention: SessionAttention,
): { readonly lastSeenAtMs?: number | null } {
  if (attention.pairedClock && attention.completedAtMs != null) {
    // This pane saw the host's completion: say so in the host's time.
    return {
      lastSeenAtMs: activity?.seen
        ? Math.max(attention.lastSeenAtMs ?? 0, attention.completedAtMs)
        : attention.lastSeenAtMs ?? null,
    };
  }
  if (attention.pairedClock || attention.lastSeenAtMs == null) return {};
  return {
    lastSeenAtMs: activity?.lastSeenAtMs != null ? Math.max(activity.lastSeenAtMs, attention.lastSeenAtMs) : attention.lastSeenAtMs,
  };
}

/**
 * A pane's activity with the daemon's judgment for its backend session laid over it. A judged
 * session the pane has no local activity for still shows (as the state its group draws); a seen
 * one needs no entry.
 */
export function withAttention(
  activity: TerminalActivity | undefined,
  attention: SessionAttention | undefined,
): TerminalActivity | undefined {
  if (!attention) return activity;
  const group = groupOf({ ...activity, attention });
  const state = activityStateOfGroup(group);
  if (!activity && state === null) return undefined;
  const metadata = {
    ...(attention.failed !== undefined ? { failed: attention.failed } : {}),
    ...(attention.outcome != null ? { outcome: attention.outcome } : {}),
    // Never manufacture a matching local episode identity from the snapshot being compared.
    ...(attention.episodeId !== undefined && !activity ? { episodeId: attention.episodeId } : {}),
    ...(attention.kind !== undefined ? { kind: attention.kind } : {}),
    ...(attention.completedAtMs !== undefined ? { completedAtMs: attention.completedAtMs } : {}),
    ...lastSeenOf(activity, attention),
  };
  return { ...(activity ?? { state: state!, title: "", isAgent: true }), ...metadata, attention };
}
