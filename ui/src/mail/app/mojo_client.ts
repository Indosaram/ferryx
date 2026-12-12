// The mail UI's backend handle on Ferryx: every `handler.<method>(...)` call of the Maho mail
// UI runs `<Method>` in the daemon-owned mail backend through `cmd_mail_call`, and answers in
// the shape the Maho mojom bindings returned (`{ ok, resultJson }`). Events arrive from the
// daemon as the `mail://event` Tauri event and reach the UI's listeners as before.
//
// Methods the Chromium page handler answered itself (navigation, OAuth tab, download dir) are
// implemented here on Ferryx's own surfaces.

import { invoke } from "@tauri-apps/api/core";
import { listen as listenTauri, type UnlistenFn } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import { toIpcError } from "@/lib/tauri";
import type { PageCallbackRouter, PageHandlerRemote } from "./maho_mail_mojom";
import type { MailErrorInfo } from "./mail_errors";

export interface MailHandlerResult {
  readonly ok: boolean;
  readonly resultJson: string;
  /** Set on failure: the daemon's structured `{ code, message, details }`. */
  readonly error?: MailErrorInfo;
}

/** One event of the daemon's mail backend (`ferryx_mail::host::MailEvent`). */
export type MailBackendEvent =
  | { readonly kind: "accountsChanged"; readonly accountId: string }
  | { readonly kind: "authRequired"; readonly accountId: string; readonly provider: string; readonly reason: string }
  | { readonly kind: "authRefreshSucceeded"; readonly accountId: string }
  | {
      readonly kind: "newMail";
      readonly accountId: string;
      readonly emailId: string;
      readonly messageId: string;
      readonly sender: string;
      readonly subject: string;
      readonly cursor: number;
      readonly epoch: number;
    }
  | {
      readonly kind: "scheduler";
      /** sendLaterSent | sendLaterFailed | sendLaterUncertain | reminderTriggered | snoozeTriggered | agentSend{Queued,Sent,Cancelled,Failed} */
      readonly event: string;
      readonly itemId: string;
      readonly accountId?: string | null;
      readonly emailId?: string | null;
      readonly error?: string | null;
    }
  | {
      readonly kind: "sync";
      readonly accountId: string;
      readonly state: "started" | "finished" | "error";
      readonly error?: string | null;
    }
  | {
      readonly kind: "mutationFailed";
      readonly accountId: string;
      readonly emailIds: readonly string[];
      readonly op: string;
      readonly error: string;
    }
  | { readonly kind: "connection"; readonly accountId: string; readonly connected: boolean }
  | { readonly kind: "pendingMutations"; readonly accountId: string; readonly state: "queued" | "flushed" }
  | { readonly kind: "calendarAutoDeclined"; readonly accountId: string; readonly count: number }
  | {
      readonly kind: "rsvpReply";
      readonly accountId: string;
      readonly state: "failed" | "drained";
      readonly eventId: string;
      readonly summary: string;
      readonly error?: string | null;
    };

function toWire(value: unknown): unknown {
  // mojom int64 arguments are BigInt in the UI; JSON has no BigInt.
  return typeof value === "bigint" ? value.toString() : value;
}

/** The daemon answers with the backend's parsed JSON value; the UI parses `resultJson` again. */
function resultText(value: unknown): string {
  return JSON.stringify(value ?? null);
}

/**
 * Runs one backend method; failures come back as `{ ok: false, resultJson: <message>, error }`
 * where `error` keeps the daemon's `{ code, message, details }` for callers to branch on.
 */
export async function callMail(method: string, args: readonly unknown[]): Promise<MailHandlerResult> {
  try {
    const value = await invoke<unknown>("cmd_mail_call", { method, args: args.map(toWire) });
    return { ok: true, resultJson: resultText(value) };
  } catch (error) {
    const structured = toIpcError(error);
    return {
      ok: false,
      resultJson: structured.message,
      error: { code: structured.code, message: structured.message, details: structured.details ?? {} },
    };
  }
}

function backendMethod(name: string): string {
  return name.charAt(0).toUpperCase() + name.slice(1);
}

// --- Event fan-out -----------------------------------------------------------------------

type Listener = (event: MailBackendEvent) => void;
const listeners = new Set<Listener>();
let subscription: Promise<UnlistenFn> | null = null;
let rearmTimer: ReturnType<typeof setInterval> | null = null;
let retryTimer: ReturnType<typeof setTimeout> | null = null;
let retryDelayMs = 1_000;
const MAX_RETRY_DELAY_MS = 30_000;
/**
 * The Tauri-side forwarder (`cmd_mail_watch`) ends when the daemon connection drops (handover,
 * restart). It is idempotent, so re-asking on a timer and on focus/online re-arms it after a
 * reconnect without the UI needing a separate signal.
 */
const REARM_INTERVAL_MS = 15_000;

function dispatch(payload: MailBackendEvent): void {
  for (const listener of listeners) {
    try {
      listener(payload);
    } catch (error) {
      console.error("[mail] event listener failed", error);
    }
  }
}

function armWatch(): void {
  void invoke<boolean>("cmd_mail_watch").then(
    (watching) => {
      // `false`: the daemon has no mail service yet; the next re-arm tick asks again.
      if (watching !== false) retryDelayMs = 1_000;
    },
    () => undefined,
  );
}

function scheduleSubscribeRetry(): void {
  if (retryTimer || listeners.size === 0) return;
  const delay = retryDelayMs;
  retryDelayMs = Math.min(retryDelayMs * 2, MAX_RETRY_DELAY_MS);
  retryTimer = setTimeout(() => {
    retryTimer = null;
    ensureSubscribed();
  }, delay);
}

const rearmOnWake = () => {
  if (listeners.size > 0) armWatch();
};

function ensureSubscribed(): void {
  if (!subscription) {
    const pending = listenTauri<MailBackendEvent>("mail://event", ({ payload }) => dispatch(payload));
    subscription = pending;
    pending.catch((error: unknown) => {
      // A failed listen must not leave the module believing it is subscribed forever.
      console.warn("[mail] mail://event subscription failed; retrying", error);
      if (subscription === pending) subscription = null;
      scheduleSubscribeRetry();
    });
  }
  // The daemon forwards events once a window asks; this is idempotent across windows.
  armWatch();
  if (!rearmTimer) {
    rearmTimer = setInterval(rearmOnWake, REARM_INTERVAL_MS);
    if (typeof window !== "undefined") {
      window.addEventListener("focus", rearmOnWake);
      window.addEventListener("online", rearmOnWake);
    }
  }
}

function releaseIfIdle(): void {
  if (listeners.size > 0) return;
  if (rearmTimer) {
    clearInterval(rearmTimer);
    rearmTimer = null;
    if (typeof window !== "undefined") {
      window.removeEventListener("focus", rearmOnWake);
      window.removeEventListener("online", rearmOnWake);
    }
  }
  if (retryTimer) {
    clearTimeout(retryTimer);
    retryTimer = null;
  }
}

/** Subscribes to mail backend events; returns the unsubscribe function. */
export function onMailEvent(listener: Listener): () => void {
  listeners.add(listener);
  ensureSubscribed();
  return () => {
    listeners.delete(listener);
    releaseIfIdle();
  };
}

// --- The callback router the Maho UI listens on --------------------------------------------


let nextListenerId = 1;
const routed = new Map<number, () => void>();

function route(map: (event: MailBackendEvent) => unknown[] | null) {
  return {
    addListener(listener: (...args: never[]) => void): number {
      const id = nextListenerId++;
      routed.set(
        id,
        onMailEvent((event) => {
          const args = map(event);
          if (args) (listener as (...a: unknown[]) => void)(...args);
        }),
      );
      return id;
    },
    removeListener(id: number) {
      routed.get(id)?.();
      routed.delete(id);
    },
  };
}

/** The backend never emits these; their listeners stay registered and silent. */
const silent = route(() => null);

/** The scheduler's camelCase event names as the UI's kebab-case `listen` names. */
const SCHEDULER_EVENT_NAMES: Readonly<Record<string, string>> = {
  sendLaterSent: "send-later-sent",
  sendLaterFailed: "send-later-failed",
  sendLaterUncertain: "send-later-uncertain",
  reminderTriggered: "reminder-triggered",
  snoozeTriggered: "snooze-triggered",
  agentSendQueued: "agent-send-queued",
  agentSendSent: "agent-send-sent",
  agentSendCancelled: "agent-send-cancelled",
  agentSendFailed: "agent-send-failed",
};

/**
 * `onScheduler(accountId, payloadJson)` with `{ event, data }`, the shape `events.ts` reads.
 * Each `data` keeps the shape its existing `useAutoSync` handler expects.
 */
export function schedulerArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind !== "scheduler") return null;
  const name = SCHEDULER_EVENT_NAMES[event.event];
  if (!name) return null;
  const accountId = event.accountId ?? "";
  let data: unknown;
  switch (event.event) {
    case "sendLaterSent":
      data = event.itemId;
      break;
    case "snoozeTriggered":
      data = [event.emailId ?? event.itemId];
      break;
    case "reminderTriggered":
      data = [[event.emailId ?? event.itemId, ""]];
      break;
    default:
      data = {
        id: event.itemId,
        account_id: accountId,
        email_id: event.emailId ?? null,
        error: event.error ?? "",
      };
  }
  return [accountId, JSON.stringify({ event: name, data })];
}

/** `onSyncEvent(eventType, payloadJson)` with the `sync-*` names `events.ts` filters on. */
export function syncArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind !== "sync") return null;
  switch (event.state) {
    case "started":
      return ["sync-started", JSON.stringify({ account_id: event.accountId })];
    case "finished":
      return ["sync-completed", JSON.stringify({ account_id: event.accountId })];
    case "error":
      return [
        "sync-error",
        JSON.stringify({ account_id: event.accountId, error: event.error ?? "", error_type: "other" }),
      ];
    default:
      return null;
  }
}

/**
 * `onMutation(accountId, payloadJson)` with `{ event, data }`: `mutation-failed` for a dead-lettered
 * intent, `mutation-queued` / `mutations-flushed` when the offline queue changed.
 */
export function mutationArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind === "pendingMutations") {
    const name = event.state === "queued" ? "mutation-queued" : "mutations-flushed";
    return [event.accountId, JSON.stringify({ event: name, data: { account_id: event.accountId } })];
  }
  if (event.kind !== "mutationFailed") return null;
  return [
    event.accountId,
    JSON.stringify({
      event: "mutation-failed",
      data: { account_id: event.accountId, email_ids: [...event.emailIds], op: event.op, error: event.error },
    }),
  ];
}

/** `onCalendar(accountId, payloadJson)` with the `{ event, data }` of the `calendar-*` notices. */
export function calendarArgs(event: MailBackendEvent): unknown[] | null {
  switch (event.kind) {
    case "calendarAutoDeclined":
      return [event.accountId, JSON.stringify({ event: "calendar-auto-declined", data: event.count })];
    case "rsvpReply":
      return [
        event.accountId,
        JSON.stringify({
          event: `calendar-rsvp-reply-${event.state}`,
          data: { event_id: event.eventId, summary: event.summary, error: event.error ?? "" },
        }),
      ];
    default:
      return null;
  }
}

export const callbackRouter = {
  removeListener(id: number) {
    routed.get(id)?.();
    routed.delete(id);
  },
  // The daemon owns the backend's lifetime: it is ready whenever a call can reach it.
  onLifecycleChanged: silent,
  onAccountsChanged: route((e) => (e.kind === "accountsChanged" ? [] : null)),
  onAuthRequired: route((e) => (e.kind === "authRequired" ? [e.accountId, e.provider, e.reason] : null)),
  onAuthRefreshSucceeded: route((e) => (e.kind === "authRefreshSucceeded" ? [e.accountId] : null)),
  onNewMail: route((e) => (e.kind === "newMail" ? [e.accountId, e.emailId, e.messageId] : null)),
  onMutation: route(mutationArgs),
  onOutbox: silent,
  onScheduler: route(schedulerArgs),
  onAgentStream: silent,
  onCalendar: route(calendarArgs),
  onImport: silent,
  onSyncEvent: route(syncArgs),
  onBackfillEvent: silent,
  onStatusChanged: route((e) => (e.kind === "connection" ? [e.accountId, e.connected] : null)),
  onBrowserUiPrefsChanged: silent,
} as unknown as Omit<PageCallbackRouter, "$">;

// --- Methods the page handler answered itself ----------------------------------------------

interface OAuthStart {
  readonly state?: string;
  readonly auth_url?: string;
}

const pageMethods = {
  /** Starts OAuth with a loopback redirect and opens the consent page in the system browser. */
  async beginOAuth(provider: string, reauthorizeAccountId: string) {
    const options = reauthorizeAccountId ? { reauthorize_account_id: reauthorizeAccountId } : {};
    const started = await callMail("OAuthLoopbackSignIn", [provider, JSON.stringify(options)]);
    if (!started.ok) return { ok: false, errorJson: started.resultJson, state: "" };
    let parsed: OAuthStart;
    try {
      parsed = JSON.parse(started.resultJson) as OAuthStart;
    } catch {
      return { ok: false, errorJson: "OAuth start returned no URL", state: "" };
    }
    if (!parsed.auth_url || !parsed.state) return { ok: false, errorJson: "OAuth start returned no URL", state: "" };
    await openUrl(parsed.auth_url);
    return { ok: true, errorJson: "", state: parsed.state };
  },
  async cancelOAuth(state: string) {
    const result = await callMail("OAuthCancel", [state]);
    return { accepted: result.ok };
  },
  /** The pane stays open; onboarding finishing just shows the mail client. */
  closeOnboarding(): void {},
  /** `token` is the cache path `DownloadAttachment` answered; the app checks it is one. */
  async openAttachment(token: string) {
    try {
      await invoke("cmd_mail_open_attachment", { path: token });
      return { ok: true, errorMsg: "" };
    } catch (error) {
      // `MAIL_ATTACHMENT_BLOCKED` (details `{ extension, saveInstead }`) is kept for the caller.
      const structured = toIpcError(error);
      return {
        ok: false,
        errorMsg: structured.message,
        error: { code: structured.code, message: structured.message, details: structured.details ?? {} },
      };
    }
  },
  async saveAttachment(token: string) {
    const filename = token.split(/[\\/]/).pop()?.replace(/^[0-9a-f]{64}_/, "") || "attachment";
    try {
      const savedPath = await invoke<string>("cmd_mail_save_attachment", { path: token, filename });
      return { ok: true, errorMsg: "", savedPath };
    } catch (error) {
      return { ok: false, errorMsg: toIpcError(error).message, savedPath: "" };
    }
  },
  async getDownloadDir() {
    const { downloadDir } = await import("@tauri-apps/api/path");
    return { path: await downloadDir() };
  },
};

/**
 * `handler.listEmails(accountId, folderId, limit, offset)` -> backend `ListEmails`. Typed as the
 * mojom bindings were, so every call site keeps its compile-time argument check.
 */
export const handler = new Proxy(pageMethods, {
  get(target, name) {
    if (typeof name !== "string") return undefined;
    if (name in target) return target[name as keyof typeof target];
    return (...args: unknown[]) => callMail(backendMethod(name), args);
  },
}) as unknown as Omit<PageHandlerRemote, "$">;

export function closeMojoClient(): void {
  for (const unlisten of routed.values()) unlisten();
  routed.clear();
}
