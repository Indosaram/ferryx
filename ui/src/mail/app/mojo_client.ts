// The mail UI's backend handle on Ferryx: delegates transport to `../shellTransport` (Tauri
// daemon IPC by default, the remote E2E transport inside `RemoteApp`, or the phone's own engine), and
// maps every `MailEvent` onto the callback router the Maho mail UI listens on.

import type { PageCallbackRouter, PageHandlerRemote } from "./maho_mail_mojom";
import {
  callMail,
  getMailTransport,
  onMailEvent,
  type MailBackendEvent,
  type MailHandlerResult,
} from "../shellTransport";

export type { MailBackendEvent, MailHandlerResult };
export { callMail, onMailEvent };

function backendMethod(name: string): string {
  return name.charAt(0).toUpperCase() + name.slice(1);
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

/** `onOutbox(accountId, payloadJson)` with `outbox-queued` / `outbox-flushed` / `outbox-failed`. */
export function outboxArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind !== "outbox") return null;
  const eventName =
    event.state === "queued"
      ? "outbox-queued"
      : event.state === "flushed"
        ? "outbox-flushed"
        : "outbox-failed";
  return [
    event.accountId,
    JSON.stringify({
      event: eventName,
      data: {
        account_id: event.accountId,
        count: event.count,
        error: event.error ?? "",
      },
    }),
  ];
}

/** `onBackfillEvent(eventType, payloadJson)` with `backfill-*` names. */
export function backfillArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind !== "backfill") return null;
  return [
    `backfill-${event.state}`,
    JSON.stringify({
      account_id: event.accountId,
      state: event.state,
      completed: event.completed,
      total: event.total,
      error: event.error ?? "",
    }),
  ];
}

/** `onImport(payloadJson)` with `import-progress`. */
export function importArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind !== "importProgress") return null;
  return [
    JSON.stringify({
      event: "import-progress",
      data: {
        account_id: event.accountId,
        state: event.state,
        processed: event.processed,
        total: event.total,
        imported: event.imported,
        error: event.error ?? "",
      },
    }),
  ];
}

/** `onAgentStream(sessionId, chunkJson)` matching `events.ts` chunk/complete/error decoders. */
export function agentStreamArgs(event: MailBackendEvent): unknown[] | null {
  if (event.kind !== "agentStream") return null;
  if (event.event === "chunk") {
    return [
      event.sessionId,
      JSON.stringify({ kind: "token", payload: { delta: event.content ?? "" } }),
    ];
  }
  if (event.event === "complete") {
    return [event.sessionId, JSON.stringify({ kind: "complete" })];
  }
  return [
    event.sessionId,
    JSON.stringify({ kind: "error", payload: { error: event.error ?? "Agent stream error" } }),
  ];
}

export const callbackRouter = {
  removeListener(id: number) {
    routed.get(id)?.();
    routed.delete(id);
  },
  onLifecycleChanged: route((e) => (e.kind === "lifecycle" ? [e.state, BigInt(e.generation)] : null)),
  onAccountsChanged: route((e) => (e.kind === "accountsChanged" ? [] : null)),
  onAuthRequired: route((e) => (e.kind === "authRequired" ? [e.accountId, e.provider, e.reason] : null)),
  onAuthRefreshSucceeded: route((e) => (e.kind === "authRefreshSucceeded" ? [e.accountId] : null)),
  onAuthSignInFailed: route((e) => (e.kind === "authSignInFailed" ? [e.state] : null)),
  onNewMail: route((e) => (e.kind === "newMail" ? [e.accountId, e.emailId, e.messageId] : null)),
  onMutation: route(mutationArgs),
  onOutbox: route(outboxArgs),
  onScheduler: route(schedulerArgs),
  onAgentStream: route(agentStreamArgs),
  onCalendar: route(calendarArgs),
  onImport: route(importArgs),
  onSyncEvent: route(syncArgs),
  onBackfillEvent: route(backfillArgs),
  onStatusChanged: route((e) => (e.kind === "connection" ? [e.accountId, e.connected] : null)),
  onBrowserUiPrefsChanged: route((e) => (e.kind === "behaviorPrefsChanged" ? ["{}"] : null)),
  onGatekeeperPending: route((e) =>
    e.kind === "gatekeeperPending"
      ? [
          e.accountId,
          JSON.stringify({
            account_id: e.accountId,
            sender_email: e.senderEmail,
            sender_name: e.senderName ?? null,
            email_id: e.emailId ?? "",
            subject: e.subject ?? "",
            pending_count: e.pendingCount,
          }),
        ]
      : null,
  ),
} as unknown as Omit<PageCallbackRouter, "$"> & {
  onGatekeeperPending: { addListener: (cb: (accountId: string, payload: string) => void) => number };
};

// --- Methods the page handler answered itself ----------------------------------------------

/** A transport without a method does not support it: nothing falls back to desktop commands. */
const UNSUPPORTED = "not supported by this mail source";

const pageMethods = {
  async beginOAuth(provider: string, reauthorizeAccountId: string) {
    return (
      (await getMailTransport().beginOAuth?.(provider, reauthorizeAccountId)) ?? {
        ok: false,
        errorJson: UNSUPPORTED,
        state: "",
      }
    );
  },
  async cancelOAuth(state: string) {
    return (await getMailTransport().cancelOAuth?.(state)) ?? { accepted: false };
  },
  closeOnboarding(): void {},
  async openAttachment(token: string) {
    return (await getMailTransport().openAttachment?.(token)) ?? { ok: false, errorMsg: UNSUPPORTED };
  },
  async saveAttachment(token: string) {
    return (
      (await getMailTransport().saveAttachment?.(token)) ?? { ok: false, errorMsg: UNSUPPORTED, savedPath: "" }
    );
  },
  async getDownloadDir() {
    const transport = getMailTransport();
    if (!transport.getDownloadDir) throw new Error(UNSUPPORTED);
    return transport.getDownloadDir();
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
