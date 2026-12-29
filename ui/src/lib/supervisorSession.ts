// The owner's "Stop supervisor" and its start: the supervisor's own pane session on the computer
// that hosts the bot. Both go through the hub's message route (`stopSession` / `startSession` bot
// actions), so a stopped supervisor stays stopped: its pane closes, its conversation is kept, and
// nothing restarts it until the owner starts it or writes to it.
import { invoke } from "@tauri-apps/api/core";

import { botTrouble, type BotTrouble } from "./supervisorBots";
import { isStructuredIpcError, toIpcError } from "./tauri";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remote/remoteSupervisor";

export type SupervisorSessionVerb = "stop" | "start";

export type SupervisorSessionOutcome = { readonly ok: true } | { readonly ok: false; readonly error: BotTrouble };

/** Asked once before a stop; a stop ends the supervisor's running turn. */
export const STOP_SUPERVISOR_CONFIRM =
  "Stop the supervisor? Its running turn stops and its pane closes. It stays stopped until you start it again or send it a message.";

/** `window.confirm` answers at once in a browser and with a promise under the Tauri dialog plugin. */
export async function confirmStopSupervisor(confirm: (message: string) => boolean | Promise<boolean> = (message) => window.confirm(message)): Promise<boolean> {
  return Boolean(await confirm(STOP_SUPERVISOR_CONFIRM));
}

/** The desktop: the owner socket, for the bot this computer hosts (`supervisorId` absent). */
export async function desktopSupervisorSession(verb: SupervisorSessionVerb, supervisorId?: string | null): Promise<SupervisorSessionOutcome> {
  try {
    await invoke<unknown>("cmd_supervisor_bots", {
      request: { action: verb === "stop" ? "stopSession" : "startSession", ...(supervisorId ? { supervisorId } : {}) },
    });
    return { ok: true };
  } catch (error) {
    const refusal = isStructuredIpcError(error) ? error : toIpcError(error);
    return { ok: false, error: { code: refusal.code, message: refusal.message } };
  }
}

/** The phone: `POST /api/v1/supervisor/bots/{id}/stop-session|start-session` on the hosting computer. */
export async function phoneSupervisorSession(fetchLike: SupervisorFetch, supervisorId: string, verb: SupervisorSessionVerb): Promise<SupervisorSessionOutcome> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchLike(`/api/v1/supervisor/bots/${encodeURIComponent(supervisorId)}/${verb}-session`, { method: "POST" });
  } catch {
    return { ok: false, error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "The computer did not answer. Check the supervisor before trying again." } };
  }
  if (res.status >= 200 && res.status < 300) return { ok: true };
  let data: unknown = null;
  try {
    data = JSON.parse(typeof res.body === "string" ? res.body : new TextDecoder().decode(res.body));
  } catch {
    data = null;
  }
  const refusal = botTrouble((data as { error?: unknown } | null)?.error ?? data);
  return { ok: false, error: refusal ?? { code: `HTTP_${res.status}`, message: "That didn't go through." } };
}
