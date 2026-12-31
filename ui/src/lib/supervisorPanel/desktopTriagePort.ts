// The desktop's SessionTriagePort: Done / Snooze / Undo, inbox answers (sealed secrets included)
// and held-draft clears go to this machine's daemon as agent-control team operations, with the
// same camelCase bodies the phone posts to `POST /api/v1/agent-control/team/{op}`, plus the
// request's `hostId` routing envelope for a pane on another machine.
import { tr } from "../../mail/app/i18n/language";
import { agentControlTeam, isStructuredIpcError, onSupervisorPanelEvent } from "../tauri";
import type { UndoHandle } from "./contract";
import { parseMutationFailedEvent, type AgentControlRequest, type MutationFailedEvent } from "./model";
import type { AgentControlSendResult, SessionTriagePort } from "./usePanelAttention";

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

function nonEmpty(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value : null;
}

/** Tauri rejects an unregistered command with a string naming it. */
function missingCommand(error: unknown): boolean {
  const text = typeof error === "string" ? error : error instanceof Error ? error.message : "";
  return /command \S+ not found/i.test(text);
}

/**
 * The daemon's reply to one team operation. A mark is answered with the session's new triage
 * (`{ session: { sessionId, triage } }`); its Undo is `open` fenced on the episode and revision
 * the mark produced. An explicit `undo` in the reply wins.
 */
export function desktopTriageReply(request: AgentControlRequest<unknown>, value: unknown): AgentControlSendResult {
  const reply = record(value);
  if (reply && "undo" in reply) return { ok: true, undo: (reply.undo as UndoHandle | null) ?? null };
  if (request.op !== "triage" || record(request.body)?.state === "open") return { ok: true };
  const session = record(reply?.session);
  const triage = record(session?.triage);
  const sessionId = nonEmpty(session?.sessionId);
  const expectedEpisode = nonEmpty(triage?.episode);
  const expectedRevision = triage?.triageRevision;
  if (!sessionId || !expectedEpisode || typeof expectedRevision !== "number") return { ok: true };
  return {
    ok: true,
    undo: {
      kind: "sessionTriage",
      payload: { sessionId, expectedEpisode, expectedRevision, previousSettledAtMs: null, previousSnoozeUntilMs: null },
    },
  };
}

/** A refused operation keeps the daemon's wire code (`REQUEST_CONFLICT`, ...). */
export function desktopTriageFailure(error: unknown): AgentControlSendResult {
  if (missingCommand(error)) {
    return {
      ok: false,
      code: "UNSUPPORTED",
      message: tr("This build of Ferryx can't triage sessions yet.", "이 버전의 Ferryx에서는 아직 세션 정리를 지원하지 않습니다."),
    };
  }
  if (isStructuredIpcError(error)) return { ok: false, code: error.code, message: error.message };
  return { ok: false, code: "SEND_FAILED", message: error instanceof Error ? error.message : String(error) };
}

export interface DesktopTriagePortDeps {
  readonly send?: (op: string, body: unknown) => Promise<unknown>;
  readonly subscribe?: (handler: (frame: unknown) => void) => Promise<() => void>;
  /** Called after an accepted operation, so the panel reads the truth again. */
  readonly onChanged?: () => void;
}

/** The desktop port; `deps` are test seams, the defaults talk to the Tauri backend. */
export function desktopSessionTriagePort(deps: DesktopTriagePortDeps = {}): SessionTriagePort {
  const send = deps.send ?? agentControlTeam;
  const subscribe = deps.subscribe ?? ((handler: (frame: unknown) => void) => onSupervisorPanelEvent(handler));
  return {
    send: async (request) => {
      try {
        // The daemon lifts the `hostId` envelope out of the body and routes by it.
        const body = request.hostId ? { ...(request.body as Record<string, unknown>), hostId: request.hostId } : request.body;
        const result = desktopTriageReply(request, await send(request.op, body));
        deps.onChanged?.();
        return result;
      } catch (error) {
        return desktopTriageFailure(error);
      }
    },
    // `mutation.failed` frames reach the desktop on the same forwarded panel event stream.
    subscribeMutationFailed: (handler: (event: MutationFailedEvent) => void) => {
      let disposed = false;
      let unlisten: (() => void) | undefined;
      void subscribe((frame) => {
        const event = parseMutationFailedEvent(frame);
        if (event && !disposed) handler(event);
      }).then(
        (dispose) => {
          if (disposed) dispose();
          else unlisten = dispose;
        },
        () => undefined,
      );
      return () => {
        disposed = true;
        unlisten?.();
      };
    },
  };
}
