// The desktop's PanelActions: every write goes to a real Tauri command and is reported as
// failed when the command is absent or refuses. Nothing here resolves ok on its own.
import {
  converseSupervisor,
  enableAgentControlOwner,
  isStructuredIpcError,
  setSupervisorPanelPaused,
  spawnAgent,
  startSupervisor,
  stopSupervisedSession,
  supervisorAnswer,
  undoSupervisorAction,
} from "../tauri";
import { setSupervisorLanePaused } from "../supervisor";
import { supervisorErrorMessage } from "../ipcErrors";
import { userFacingError } from "../userFacingError";
import {
  parseConverseReply,
  STALE_DECISION_MESSAGE,
  type PanelActionResult,
  type PanelActions,
  type PanelDecisionTarget,
} from "./actions";
import { HAND_OFF_AGENT } from "./prLane";
/** Tauri rejects an unregistered command with a string naming it. */
function missingCommand(error: unknown): string | null {
  const text = typeof error === "string" ? error : error instanceof Error ? error.message : "";
  const found = /command (\S+) not found/i.exec(text);
  return found ? found[1] : null;
}

export function failure(error: unknown, fallback: string): PanelActionResult {
  const missing = missingCommand(error);
  if (missing) {
    return {
      ok: false,
      stale: false,
      message: "This version of Ferryx doesn't support that yet. Update Ferryx and try again.",
    };
  }
  if (isStructuredIpcError(error) && error.code === "REQUEST_CONFLICT") {
    return { ok: false, stale: true, message: STALE_DECISION_MESSAGE };
  }
  if (isStructuredIpcError(error)) {
    const message = supervisorErrorMessage(error).trim() || fallback;
    return { ok: false, stale: false, message, code: error.code };
  }
  return { ok: false, stale: false, message: userFacingError(error, { lead: fallback }) };
}

async function run(call: () => Promise<unknown>, fallback: string): Promise<PanelActionResult> {
  try {
    const value = await call();
    const reply = parseConverseReply(value);
    return reply ? { ok: true, reply } : { ok: true };
  } catch (error) {
    return failure(error, fallback);
  }
}

export function desktopPanelActions(input: {
  readonly openSession: (sessionRef: string) => void;
  /** Called after a write the backend accepted, so the panel reads the truth again. */
  readonly onChanged: () => void;
  /** The bot the writes are for; absent, the daemon uses the one it hosts. */
  readonly supervisorId?: string;
  /** Why the hub cannot be turned on from here; `turnOn` then only says it. */
  readonly turnOnBlocked?: string;
  readonly setLanePaused?: (laneKey: string, paused: boolean) => Promise<void>;
}): PanelActions {
  const { openSession, onChanged, supervisorId, turnOnBlocked } = input;
  const setLanePaused = input.setLanePaused ?? setSupervisorLanePaused;
  const changed = (result: PanelActionResult): PanelActionResult => {
    if (result.ok || result.stale) onChanged();
    return result;
  };
  const sendAnswer = async (
    decision: PanelDecisionTarget,
    answer: { optionIndex: number } | { customText: string },
  ): Promise<PanelActionResult> => {
    // Answering names the screen the owner saw; without a revision there is nothing to guard.
    if (!decision.screenRevision) {
      return { ok: false, stale: true, message: STALE_DECISION_MESSAGE };
    }
    const { screenRevision } = decision;
    return changed(
      await run(
        () =>
          supervisorAnswer(
            { sessionRef: decision.sessionRef, promptId: decision.promptId, screenRevision, ...answer },
            supervisorId,
          ),
        "That answer didn't go through.",
      ),
    );
  };
  return {
    openSession,
    answer: (decision, optionIndex) => sendAnswer(decision, { optionIndex }),
    reply: (decision, customText) => sendAnswer(decision, { customText }),
    setPaused: async (paused) =>
      changed(await run(() => setSupervisorPanelPaused(paused, supervisorId), "Couldn't change the pause.")),
    setLanePaused: async (laneKey, paused) =>
      changed(await run(() => setLanePaused(laneKey, paused), "Couldn't change the pause.")),
    converse: async (text, mentions) =>
      changed(
        await run(
          () =>
            converseSupervisor({ text, mentions: [...mentions], requestId: globalThis.crypto.randomUUID() }, supervisorId).catch(
              (error: unknown) => {
                // The holder kept the message and its turn goes on; only the reply waits across a
                // daemon update ran out. It is sent, and the reply comes with the transcript: a
                // failure would invite a resend under a new request id, a second turn.
                if (isStructuredIpcError(error) && error.code === "SUPERVISOR_REPLY_HANDED_OVER") return null;
                throw error;
              },
            ),
          "The supervisor didn't get that.",
        ),
      ),
    stop: async (sessionRef) => changed(await run(() => stopSupervisedSession(sessionRef, supervisorId), "Couldn't stop that session.")),
    // A hand-off spawns in the worktree the caller matched; the prompt names the PR. The daemon
    // refuses an unknown agent or a lineage past its cap, and that refusal is shown as is.
    handOffPr: async (target) =>
      changed(
        await run(
          () =>
            spawnAgent({
              agent: HAND_OFF_AGENT,
              cwd: target.worktreePath,
              prompt: target.prompt,
              requestId: globalThis.crypto.randomUUID(),
            }),
          "That pull request didn't reach an agent.",
        ),
      ),
    undo: async (actionId) => changed(await run(() => undoSupervisorAction(actionId, supervisorId), "Couldn't undo that.")),
    // Agent control and the hub start share the daemon's owner gate: a connection it cannot
    // tell from a terminal pane is refused FORBIDDEN with the reason, and nothing is started.
    ...(turnOnBlocked ? { turnOnBlocked } : {}),
    turnOn: async () =>
      turnOnBlocked
        ? { ok: false, stale: false, message: turnOnBlocked }
        : changed(
            await run(async () => {
              await enableAgentControlOwner();
              await startSupervisor(supervisorId);
            }, "Couldn't turn the supervisor on."),
          ),
  };
}
