import type { TerminalSession } from "./types";

function positiveGeneration(value: number | null | undefined): number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0 ? value : 0;
}

/** Highest positive remote generation observed on this session binding so far. */
export function remoteHighWater(
  session: Pick<TerminalSession, "remoteGeneration" | "remoteHighWaterGeneration"> | null | undefined,
): number {
  if (!session) return 0;
  return Math.max(
    positiveGeneration(session.remoteHighWaterGeneration),
    positiveGeneration(session.remoteGeneration),
  );
}

/** True when a session is currently refused (`blocked`) or disconnected on its remote binding. */
export function isRefusedOrDisconnected(
  session: Pick<TerminalSession, "remoteConnectionState" | "recoveryState"> | null | undefined,
): boolean {
  if (!session) return false;
  return session.recoveryState?.phase === "blocked" || session.remoteConnectionState === "disconnected";
}

/**
 * The generation floor `G` recorded when this binding was refused or disconnected.
 * `null` when the binding is not fenced by a refusal or disconnect.
 */
export function disconnectedGenerationFloor(
  session:
    | Pick<
        TerminalSession,
        | "remoteConnectionState"
        | "recoveryState"
        | "remoteGeneration"
        | "remoteHighWaterGeneration"
        | "remoteDisconnectedAfterGeneration"
      >
    | null
    | undefined,
): number | null {
  if (!session) return null;
  if (
    typeof session.remoteDisconnectedAfterGeneration === "number" &&
    Number.isSafeInteger(session.remoteDisconnectedAfterGeneration) &&
    session.remoteDisconnectedAfterGeneration >= 0
  ) {
    return session.remoteDisconnectedAfterGeneration;
  }
  if (session.recoveryState?.phase === "blocked") {
    const highWater = remoteHighWater(session);
    return highWater > 0 ? highWater : null;
  }
  return null;
}

/**
 * Shared admission rule for returning a remote/paired pane to `connected`:
 * - A pane refused or disconnected after generation `G` accepts `connected` only for a generation
 *   strictly above `G`, or when `freshRead` is true (a daemon status read made after the refusal).
 * - Otherwise `generation >= highWater` (with `generation > 0`) is accepted so newly opened
 *   windows and first reports still connect.
 */
export function canAcceptRemoteConnected(
  current: TerminalSession | null | undefined,
  generation: number | null | undefined,
  options?: { freshRead?: boolean; observedHighWater?: number },
): boolean {
  const gen = positiveGeneration(generation);
  if (gen <= 0) return false;
  if (options?.freshRead === true) return true;
  const floor = disconnectedGenerationFloor(current);
  if (floor !== null) {
    return gen > floor;
  }
  const highWater = Math.max(remoteHighWater(current), positiveGeneration(options?.observedHighWater));
  return gen >= highWater;
}

/**
 * Reconciles a same-binding session update against the shared refusal/disconnect fence.
 *
 * Returns `null` when `incoming` attempts to return a refused/disconnected pane to `connected`
 * with a stale generation `<= G` (without `freshRead`), or returns `incoming` stamped with updated
 * transient fence metadata (`remoteHighWaterGeneration` and `remoteDisconnectedAfterGeneration`).
 */
export function reconcileRemoteSessionUpdate(
  current: TerminalSession,
  incoming: TerminalSession,
  options?: { freshRead?: boolean },
): TerminalSession | null {
  if (
    !current.backendSessionId ||
    incoming.backendSessionId !== current.backendSessionId ||
    (current.incarnation != null && incoming.incarnation !== current.incarnation)
  ) {
    return incoming;
  }

  const prevHighWater = remoteHighWater(current);
  const incomingGen = positiveGeneration(incoming.remoteGeneration);
  const nextHighWater = Math.max(prevHighWater, incomingGen);
  const prevFloor = disconnectedGenerationFloor(current);

  const enteringConnected = incoming.remoteConnectionState === "connected";
  if (enteringConnected && prevFloor !== null && options?.freshRead !== true) {
    if (incomingGen <= prevFloor) {
      return null;
    }
  }

  let nextFloor: number | null;
  if (enteringConnected) {
    nextFloor = null;
  } else if (isRefusedOrDisconnected(incoming)) {
    nextFloor = Math.max(prevFloor ?? 0, nextHighWater);
  } else if (incoming.remoteConnectionState === "expired" || incoming.lifecycle === "exited") {
    nextFloor = null;
  } else {
    nextFloor = prevFloor;
  }

  const stampedHighWater = nextHighWater > 0 ? nextHighWater : (incoming.remoteHighWaterGeneration ?? null);
  if (
    (incoming.remoteHighWaterGeneration ?? null) === stampedHighWater &&
    (incoming.remoteDisconnectedAfterGeneration ?? null) === nextFloor
  ) {
    return incoming;
  }
  return {
    ...incoming,
    ...(stampedHighWater != null ? { remoteHighWaterGeneration: stampedHighWater } : {}),
    remoteDisconnectedAfterGeneration: nextFloor,
  };
}
