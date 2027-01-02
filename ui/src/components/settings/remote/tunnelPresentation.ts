/**
 * Display helpers for the shared SSH tunnels panel.
 *
 * Everything here is pure so the panel's badge, `since` and failure copy can be tested from
 * machine values: the component never invents a state token, and a failure's text is looked up
 * in a closed table instead of echoing a raw stack or stderr string.
 */
import {
  TUNNEL_FAILURE_CODES,
  type HostTunnelDefinitions,
  type TunnelFailureCode,
  type TunnelListResponse,
  type TunnelState,
  type TunnelView,
} from "../../../lib/sshTunnels";
import {
  TUNNEL_FAILURE_PIECE_REASONS,
  TUNNEL_FAILURE_PIECE_TOKENS,
  TUNNEL_FAILURE_REASONS,
  describeTunnelFailure,
} from "../../../lib/sshTunnelErrors";

export {
  TUNNEL_FAILURE_PIECE_REASONS,
  TUNNEL_FAILURE_PIECE_TOKENS,
  TUNNEL_FAILURE_REASONS,
  describeTunnelFailure,
};

/** A snapshot older than this is rendered as `stale`, never as a confident `listening`. */
export const TUNNEL_STALE_AFTER_MS = 15_000;

/** The panel's only refresh cadence: one in-flight list call, never faster than this. */
export const TUNNEL_REFRESH_MS = 5_000;

export const TUNNEL_STATE_LABELS: Record<TunnelState, string> = {
  stopped: "Stopped",
  listening: "Listening",
  reconnecting: "Reconnecting",
  failed: "Failed",
};

export const TUNNEL_STATE_BADGE_CLASSES: Record<TunnelState, string> = {
  listening: "border-status-success/50 text-status-success",
  reconnecting: "border-status-warning/50 text-status-warning",
  failed: "border-destructive/50 text-destructive",
  stopped: "border-border/70 text-muted-foreground",
};

/** The stale marker replaces a `listening` badge; it is not a fifth runtime state. */
export const TUNNEL_STALE_BADGE_CLASSES = "border-status-warning/50 text-status-warning";

export interface TunnelRow {
  /** Stable row identity: host plus the (minted or saved) spec id. */
  key: string;
  hostId: string;
  specId: string;
  runtimeId: string | null;
  label: string;
  localPort: number;
  remoteHost: string;
  remotePort: number;
  state: TunnelState;
  since: number | null;
  attempt: number;
  failure: TunnelFailureCode | null;
  failurePiece: string | null;
  /** `definitions` membership is the only proof a spec is saved; never `specId` alone. */
  saved: boolean;
}

function rowKey(hostId: string, specId: string): string {
  return `${hostId}\u0000${specId}`;
}

/** Stable identity of a view: the host plus the (saved or minted) spec id. */
export function viewKey(view: TunnelView): string {
  return rowKey(view.hostId, view.specId);
}

function savedSpecKeys(definitions: readonly HostTunnelDefinitions[]): Set<string> {
  const keys = new Set<string>();
  for (const host of definitions) {
    for (const spec of host.specs) {
      keys.add(rowKey(host.hostId, spec.id));
    }
  }
  return keys;
}

function rowFromView(view: TunnelView, saved: boolean): TunnelRow {
  return {
    key: rowKey(view.hostId, view.specId),
    hostId: view.hostId,
    specId: view.specId,
    runtimeId: view.runtimeId,
    label: view.label,
    localPort: view.localPort,
    remoteHost: view.remoteHost,
    remotePort: view.remotePort,
    state: view.state,
    since: view.since,
    attempt: view.attempt,
    failure: view.failure,
    failurePiece: view.failurePiece,
    saved,
  };
}

/**
 * Joins the newest response with the views the panel already saw: a row whose runtime id is
 * missing from the newest response drops to `stopped` instead of keeping a green badge. The
 * daemon only reports running runtimes, so absence is the stop signal this client has.
 */
export function buildTunnelRows(
  list: TunnelListResponse | null,
  retired: readonly TunnelView[] = [],
): TunnelRow[] {
  if (!list) {
    return [];
  }
  const saved = savedSpecKeys(list.definitions);
  const rows = list.views.map((view) => rowFromView(view, saved.has(rowKey(view.hostId, view.specId))));
  const liveRuntimeIds = new Set(rows.map((row) => row.runtimeId).filter((id): id is string => id !== null));
  const presentKeys = new Set(rows.map((row) => row.key));
  const stopped: TunnelRow[] = [];
  for (const view of retired) {
    if (presentKeys.has(viewKey(view))) continue;
    if (view.runtimeId !== null && liveRuntimeIds.has(view.runtimeId)) continue;
    stopped.push({
      ...rowFromView(view, saved.has(rowKey(view.hostId, view.specId))),
      runtimeId: null,
      state: "stopped",
      attempt: 0,
      failure: null,
      failurePiece: null,
    });
  }
  return [...rows, ...stopped];
}

/** A snapshot the injected clock says is older than the threshold is stale, not green. */
export function isSnapshotStale(receivedAt: number | null, now: number, staleAfterMs = TUNNEL_STALE_AFTER_MS): boolean {
  return receivedAt !== null && now - receivedAt > staleAfterMs;
}

/**
 * The badge a row shows. A stale snapshot can only downgrade `listening`: a failed tunnel stays
 * failed (its reason is still the operator's to act on) and a stopped row stays stopped.
 */
export function tunnelBadge(row: TunnelRow, stale: boolean): { state: TunnelState | "stale"; label: string } {
  if (stale && row.state === "listening") {
    return { state: "stale", label: "Stale" };
  }
  return { state: row.state, label: TUNNEL_STATE_LABELS[row.state] };
}

/** Local wall-clock label for a runtime's `since`; the machine value stays in `data-since`. */
export function formatSince(since: number | null): string {
  if (since === null) return "never started";
  const date = new Date(since);
  if (Number.isNaN(date.getTime())) return "unknown";
  return `since ${date.toLocaleTimeString("en-US")}`;
}

/** Keeps a drifted copy table honest: every MH-4 code has a sentence. */
export function missingFailureReasonCodes(): string[] {
  return TUNNEL_FAILURE_CODES.filter((code) => !(code in TUNNEL_FAILURE_REASONS));
}
