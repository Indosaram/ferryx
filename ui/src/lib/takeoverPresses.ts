import type { LocalRecoveryAdmissionResult } from "../state/workspaceStore";
import { isHeldElsewhere, isUnadoptedPane } from "./pairedPaneRebind";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import type { RemoteFailure, TerminalSession } from "./types";

type OnResult = (result: LocalRecoveryAdmissionResult) => void;

/** One "Use here" press its owner has not answered yet. In memory only, so a restart never takes a pane. */
type Press = {
  readonly workspaceId: string;
  readonly sessionId: string;
  /** The binding the last request of this press named; null when it has to be asked again. */
  askedId: string | null;
  /** The refusal the last takeover answered. A later one is another object. */
  refusal: RemoteFailure | null;
  /** The pane was bound anew since the press, which shows it as connected before anyone attached. */
  rebound: boolean;
  /** The pane was seen waiting for its owner under the present binding. */
  waited: boolean;
  /** The takeover was sent again for the user. */
  carried: boolean;
  asking: boolean;
};

/**
 * Keeps a "Use here" press until the pane's owner answers it. A press made while the owner is away,
 * or that named a session the owner has since replaced, is carried out when the owner is back,
 * against the pane's present session. It displaces only the holder the user saw: one whose user took
 * the pane after the press keeps it.
 */
export function createTakeoverPresses(options: {
  getSession: (workspaceId: string, sessionId: string) => TerminalSession | undefined;
  /** Asks the owner for the pane; `takeover` displaces its holder. */
  refresh: (workspaceId: string, sessionId: string, takeover: boolean, onResult: OnResult) => () => void;
}) {
  const presses = new Map<string, Press>();
  const keyOf = (press: Pick<Press, "workspaceId" | "sessionId">) => `${press.workspaceId}\u0000${press.sessionId}`;
  const isPending = (press: Press) => presses.get(keyOf(press)) === press;

  const settle = (press: Press, takeover: boolean, result: LocalRecoveryAdmissionResult) => {
    if (result.kind === "pending" || !isPending(press)) return;
    press.asking = false;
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
    options.refresh(press.workspaceId, press.sessionId, takeover, (result) => settle(press, takeover, result));
  };

  /** Carries out the presses whose owner is back. Called whenever a pane may have changed. */
  const review = () => {
    for (const press of [...presses.values()]) {
      if (press.asking) continue;
      const session = options.getSession(press.workspaceId, press.sessionId);
      if (!session || session.lifecycle === "exited") {
        presses.delete(keyOf(press));
        continue;
      }
      if (!session.backendSessionId || isUnadoptedPane(session) || isStandbyBackendSessionId(session.backendSessionId)) continue;
      const moved = press.askedId !== session.backendSessionId;
      if (moved && press.askedId !== null) press.rebound = true;
      if (isHeldElsewhere(session)) {
        const failure = session.remoteFailure ?? null;
        // Without a refusal the pane is being dialed; the old one is what the user pressed on.
        if (!failure || failure === press.refusal) {
          press.waited = true;
          continue;
        }
        // A restored session starts without a history of takeovers.
        const seen = press.rebound ? null : press.refusal?.takenGeneration ?? null;
        const taken = failure.takenGeneration ?? null;
        if (failure.takeover !== true || (failure.holder ?? null) !== (press.refusal?.holder ?? null) ||
            (taken !== null && taken !== seen)) {
          presses.delete(keyOf(press));
          continue;
        }
        press.refusal = failure;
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
    /** Records the user's press. `onResult` passes its answer on; `release` says nobody waits for it. */
    press(session: TerminalSession, onResult: OnResult): { onResult: OnResult; release: () => void } {
      const press: Press = { workspaceId: session.workspaceId, sessionId: session.id,
        askedId: session.backendSessionId ?? null, refusal: session.remoteFailure ?? null,
        rebound: false, waited: false, carried: false, asking: true };
      presses.set(keyOf(press), press);
      let answered = false;
      return {
        onResult: (result) => {
          onResult(result);
          if (result.kind !== "pending") answered = true;
          settle(press, true, result);
        },
        // Once answered, a request under way is one sent for the user, which does not end here.
        release: () => { if (!answered) press.asking = false; },
      };
    },
  };
}
