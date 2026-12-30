// The owner's "Stop supervisor" and its start: the supervisor's own pane session on the computer
// that hosts the bot. Both go through the hub's message route (`stopSession` / `startSession` bot
// actions), so a stopped supervisor stays stopped: its pane closes, its conversation is kept, and
// nothing restarts it until the owner starts it or writes to it.
import { invoke } from "@tauri-apps/api/core";

import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";
import { botTrouble, type BotTrouble } from "./supervisorBots";
import { isStructuredIpcError, toIpcError } from "./tauri";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remote/remoteSupervisor";

export type SupervisorSessionVerb = "stop" | "start";

export type SupervisorSessionOutcome = { readonly ok: true } | { readonly ok: false; readonly error: BotTrouble };

/** Asked once before a stop; a stop ends the supervisor's running turn. */
export const STOP_SUPERVISOR_CONFIRM: Readonly<Record<MailLanguage, string>> = {
  en: "Stop the supervisor? Its running turn stops and its pane closes. It stays stopped until you start it again or send it a message.",
  ko: "수퍼바이저를 중지할까요? 진행 중인 작업이 멈추고 pane이 닫힙니다. 다시 시작하거나 메시지를 보낼 때까지 중지된 상태로 남습니다.",
};

/** A stop the owner is being asked about in the app's own dialog (`StopSupervisorDialog`). */
export type StopSupervisorQuestion = { readonly message: string; readonly answer: (stop: boolean) => void };

let question: StopSupervisorQuestion | null = null;
const listeners = new Set<() => void>();

function setQuestion(next: StopSupervisorQuestion | null): void {
  question = next;
  for (const listener of listeners) listener();
}

/** The question `StopSupervisorDialog` shows, for `useSyncExternalStore`. */
export const stopSupervisorQuestion = {
  subscribe(listener: () => void): () => void {
    listeners.add(listener);
    return () => listeners.delete(listener);
  },
  current: (): StopSupervisorQuestion | null => question,
};

/** Asks in the app's own dialog; a question still open is answered "no" when a new one comes. */
export function askInApp(message: string): Promise<boolean> {
  if (listeners.size === 0) throw new Error("no StopSupervisorDialog is mounted to ask the owner");
  question?.answer(false);
  return new Promise<boolean>((resolve) => {
    const asked: StopSupervisorQuestion = {
      message,
      answer: (stop) => {
        if (question === asked) setQuestion(null);
        resolve(stop);
      },
    };
    setQuestion(asked);
  });
}

export async function confirmStopSupervisor(
  confirm: (message: string) => Promise<boolean> = askInApp,
  language: MailLanguage = resolveMailLanguage(),
): Promise<boolean> {
  return confirm(STOP_SUPERVISOR_CONFIRM[language]);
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
