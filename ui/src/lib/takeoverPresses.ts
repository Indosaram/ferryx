import type { LocalRecoveryAdmissionResult } from "../state/workspaceStore";
import { isUnadoptedPane } from "./pairedPaneRebind";
import { isOpenElsewhere } from "./recoveryReasonCopy";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import type { RemoteFailure, TerminalSession } from "./types";

type OnResult = (result: LocalRecoveryAdmissionResult) => void;

/** A press older than this is not carried out: the user has moved on, and "Use here" is still offered. */
export const TAKEOVER_PRESS_LIFETIME_MS = 60_000;

/** One "Use here" press its owner has not answered yet. In memory only, so a restart never takes a pane. */
type Press = {
  readonly workspaceId: string;
  readonly sessionId: string;
  /** When it was made, on both clocks: the monotonic one may stand still while the computer sleeps. */
  readonly madeAt: number;
  readonly madeAtWall: number;
  /** The binding the last request of this press named; null when it has to be asked again. */
  askedId: string | null;
  /** The refusal the last takeover answered. A later one is another object. */
  refusal: RemoteFailure | null;
  /** The session that refusal was about. */
  refusedId: string | null;
  /** The pane was bound anew since the press, which shows it as connected before anyone attached. */
  rebound: boolean;
  /** The pane was seen waiting for its owner under the present binding. */
  waited: boolean;
  /** The takeover was sent again for the user. */
  carried: boolean;
  asking: boolean;
  /** Ends the request sent for the user, if one is under way. */
  stop?: () => void;
};

/**
 * Keeps a "Use here" press until the pane's owner answers it. A press made while the owner is away,
 * or that named a session the owner has since replaced, is carried out when the owner is back,
 * against the pane's present session. It displaces only the holder the user saw: one whose user took
 * the pane after the press keeps it. A press ends when its lifetime is over, the pane is no longer
 * shown, or the user does anything else with the pane.
 */
export function createTakeoverPresses(options: {
  getSession: (workspaceId: string, sessionId: string) => TerminalSession | undefined;
  /** Whether the user can see the pane in this window. */
  isShown: (workspaceId: string, sessionId: string) => boolean;
  /** Asks the owner for the shown pane; `takeover` displaces its holder. */
  refresh: (sessionId: string, takeover: boolean, onResult: OnResult) => () => void;
  now?: () => number;
  wallNow?: () => number;
}) {
  const now = options.now ?? (() => performance.now());
  const wallNow = options.wallNow ?? (() => Date.now());
  const presses = new Map<string, Press>();
  const keyOf = (press: Pick<Press, "workspaceId" | "sessionId">) => `${press.workspaceId}\u0000${press.sessionId}`;
  const isPending = (press: Press) => presses.get(keyOf(press)) === press;
  const isOver = (press: Press) =>
    now() - press.madeAt >= TAKEOVER_PRESS_LIFETIME_MS || wallNow() - press.madeAtWall >= TAKEOVER_PRESS_LIFETIME_MS ||
    !options.isShown(press.workspaceId, press.sessionId);
  const drop = (press: Press | undefined) => {
    if (!press) return;
    presses.delete(keyOf(press));
    press.stop?.();
  };

  const settle = (press: Press, takeover: boolean, result: LocalRecoveryAdmissionResult) => {
    if (result.kind === "pending" || !isPending(press)) return;
    press.asking = false;
    press.stop = undefined;
    switch (result.kind) {
      case "ready":
      case "exited":
        presses.delete(keyOf(press));
        return;
      case "blocked":
        // A conflict in answer to the user's own takeover means the attach that carried it was cut
        // off, and an ordinary one was refused. The one sent again for the user is the last.
        if (result.reason !== "CONTROL_CONFLICT" || (takeover && press.carried)) {
          presses.delete(keyOf(press));
          return;
        }
        break;
      case "rebound":
        press.rebound = true;
        press.askedId = null;
        break;
      case "cancelled":
        break;
    }
    review();
  };

  const ask = (press: Press, session: TerminalSession, takeover: boolean) => {
    press.askedId = session.backendSessionId ?? null;
    press.asking = true;
    press.waited = false;
    const stop = options.refresh(press.sessionId, takeover, (result) => settle(press, takeover, result));
    // An answer given at once may already have sent the next request.
    if (press.asking && !press.stop) press.stop = stop;
  };

  /** Carries out the presses whose owner is back. Called whenever a pane may have changed. */
  const review = () => {
    for (const press of [...presses.values()]) {
      if (isOver(press)) {
        drop(press);
        continue;
      }
      if (press.asking) continue;
      const session = options.getSession(press.workspaceId, press.sessionId);
      if (!session || session.lifecycle === "exited") {
        presses.delete(keyOf(press));
        continue;
      }
      if (!session.backendSessionId || isUnadoptedPane(session) || isStandbyBackendSessionId(session.backendSessionId)) continue;
      const moved = press.askedId !== session.backendSessionId;
      if (moved && press.askedId !== null) press.rebound = true;
      if (isOpenElsewhere(session)) {
        const failure = session.remoteFailure ?? null;
        // Without a refusal the pane is being dialed; the old one is what the user pressed on.
        if (!failure || failure === press.refusal) {
          press.waited = true;
          continue;
        }
        // Zero is a holder that attached by itself. A restored session starts without a history of
        // takeovers, so what the user saw counts only for the session it was about. An owner that
        // does not say cannot be told apart from one whose holder's user just took the pane.
        const seen = press.refusedId === session.backendSessionId ? press.refusal?.takenGeneration : 0;
        const taken = failure.takenGeneration;
        if (failure.takeover !== true || (failure.holder ?? null) !== (press.refusal?.holder ?? null) ||
            taken == null || (taken !== 0 && taken !== seen)) {
          presses.delete(keyOf(press));
          continue;
        }
        press.refusal = failure;
        press.refusedId = session.backendSessionId;
        press.carried = true;
        ask(press, session, true);
      } else if (moved) {
        ask(press, session, false);
      } else if (session.remoteConnectionState !== "connected") {
        press.waited = true;
      } else if (!press.rebound || press.waited) {
        presses.delete(keyOf(press));
      }
    }
  };

  return {
    review,
    /** The user did something else with the pane. */
    drop: (workspaceId: string, sessionId: string) => drop(presses.get(keyOf({ workspaceId, sessionId }))),
    /** Records the user's press. `onResult` passes its answer on; `release` says nobody waits for it. */
    press(session: TerminalSession, onResult: OnResult): { onResult: OnResult; release: () => void } {
      const press: Press = { workspaceId: session.workspaceId, sessionId: session.id,
        madeAt: now(), madeAtWall: wallNow(),
        askedId: session.backendSessionId ?? null, refusal: session.remoteFailure ?? null,
        refusedId: session.backendSessionId ?? null,
        rebound: false, waited: false, carried: false, asking: true };
      drop(presses.get(keyOf(press)));
      presses.set(keyOf(press), press);
      let answered = false;
      return {
        onResult: (result) => {
          onResult(result);
          if (result.kind !== "pending") answered = true;
          settle(press, true, result);
        },
        // Once answered, a request under way is one sent for the user, which does not end here.
        release: () => {
          if (answered) return;
          press.asking = false;
          review();
        },
      };
    },
  };
}
