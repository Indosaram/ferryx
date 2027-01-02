// Lightweight, zero-React mail transport and shell-level coordination seam.
//
// Imported by the desktop shell (`useMailShellMonitor`) at startup without pulling the heavy
// `MailRoot` bundle, and also provides the pluggable `MailTransport` seam so `RemoteApp` can
// route every mail RPC and event stream over the E2E remote gateway.

import { invoke } from "@tauri-apps/api/core";
import { listen as listenTauri, type UnlistenFn } from "@tauri-apps/api/event";
import { toIpcError } from "@/lib/tauri";
import type { MailErrorInfo } from "./app/mail_errors";
import { parseMailtoUrl, type MailtoDraft } from "./mailto";

export const MAILTO_COMPOSE_EVENT = "ferryx:mail-compose-mailto";

// Held until a mail surface takes them: on a cold start none is mounted yet.
const pendingMailtoDrafts: MailtoDraft[] = [];

/** Queues one compose draft for a `mailto:` URL; false when the URL is refused. */
export function openMailtoCompose(rawUrl: string): boolean {
  const draft = parseMailtoUrl(rawUrl);
  if (!draft) return false;
  pendingMailtoDrafts.push(draft);
  if (typeof window !== "undefined") window.dispatchEvent(new Event(MAILTO_COMPOSE_EVENT));
  return true;
}

/** Removes and returns the oldest queued draft, so each link opens exactly once. */
export function takePendingMailtoDraft(): MailtoDraft | null {
  return pendingMailtoDrafts.shift() ?? null;
}

export interface MailHandlerResult {
  readonly ok: boolean;
  readonly resultJson: string;
  /** Set on failure: the daemon's structured `{ code, message, details }`. */
  readonly error?: MailErrorInfo;
}

export interface MailStatus {
  readonly configured: boolean;
  readonly opened: boolean;
}

export interface AccountUnreadCount {
  readonly account_id: string;
  readonly unread: number;
}

export interface MailUnreadSummary {
  readonly total_unread: number;
  readonly by_account: readonly AccountUnreadCount[];
}

export interface MailOpenTarget {
  readonly accountId: string;
  readonly emailId: string;
}

export interface MailShellPrefs {
  readonly desktopNotifications: boolean;
  readonly soundEnabled: boolean;
  readonly unreadBadgeEnabled: boolean;
  readonly notificationPreview: "full" | "sender_subject" | "sender_only" | "none";
}

export const DEFAULT_MAIL_SHELL_PREFS: MailShellPrefs = {
  desktopNotifications: true,
  soundEnabled: true,
  unreadBadgeEnabled: true,
  notificationPreview: "sender_subject",
};

/** One event of the daemon's mail backend (`ferryx_mail::host::MailEvent`). */
export type MailBackendEvent =
  | { readonly kind: "accountsChanged"; readonly accountId: string }
  | { readonly kind: "authRequired"; readonly accountId: string; readonly provider: string; readonly reason: string }
  | { readonly kind: "authRefreshSucceeded"; readonly accountId: string }
  | { readonly kind: "authSignInFailed"; readonly state: string }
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
    }
  | { readonly kind: "unreadChanged"; readonly totalUnread: number }
  | {
      readonly kind: "otpDetected";
      readonly accountId: string;
      readonly emailId: string;
      readonly sender: string;
      readonly subject: string;
      readonly code: string;
      readonly expiresAtMs: number;
    }
  | {
      readonly kind: "backfill";
      readonly accountId: string;
      readonly state: "started" | "progress" | "completed" | "error";
      readonly completed: number;
      readonly total: number;
      readonly error?: string | null;
    }
  | {
      readonly kind: "outbox";
      readonly accountId: string;
      readonly state: "queued" | "flushed" | "failed";
      readonly count: number;
      readonly error?: string | null;
    }
  | {
      readonly kind: "importProgress";
      readonly accountId: string;
      readonly state: "started" | "progress" | "completed" | "error";
      readonly processed: number;
      readonly total: number;
      readonly imported: number;
      readonly error?: string | null;
    }
  | { readonly kind: "behaviorPrefsChanged" }
  | { readonly kind: "lifecycle"; readonly state: string; readonly generation: number }
  | {
      readonly kind: "agentStream";
      readonly sessionId: string;
      readonly event: "chunk" | "complete" | "error";
      readonly content?: string | null;
      readonly error?: string | null;
    }
  | {
      readonly kind: "gatekeeperPending";
      readonly accountId: string;
      readonly senderEmail: string;
      readonly senderName?: string | null;
      readonly emailId?: string;
      readonly subject?: string;
      readonly pendingCount: number;
    };

export interface MailSubscribeOptions {
  /** When true, listens passively without creating `mail.db` or prompting the OS keystore. */
  readonly passive?: boolean;
}

/** The OS notification of one scheduled send waiting for the user. */
export interface ScheduleNotice {
  readonly id: string;
  readonly dueAtMs: number;
  readonly title: string;
  readonly body: string;
}

/** What another app handed to mail on a phone: a shared payload or a `mailto:` link. */
export interface InboundCompose {
  readonly mailto: string | null;
  readonly text: string | null;
  readonly files: readonly { readonly filename: string; readonly data: string }[];
  /** Files left out because they exceed the attachment limits. */
  readonly refused: readonly string[];
}

export interface MailTransport {
  readonly kind: "tauri" | "remote" | "mobile";
  call(method: string, args: readonly unknown[]): Promise<MailHandlerResult>;
  subscribe(listener: (event: MailBackendEvent) => void, options?: MailSubscribeOptions): () => void;
  status(): Promise<MailStatus>;
  openAttachment?(token: string): Promise<{ ok: boolean; errorMsg: string; error?: MailErrorInfo }>;
  saveAttachment?(token: string, filename?: string): Promise<{ ok: boolean; errorMsg: string; savedPath: string }>;
  downloadAttachmentBlob?(token: string, filename?: string): Promise<Blob>;
  beginOAuth?(provider: string, reauthorizeAccountId: string): Promise<{ ok: boolean; errorJson: string; state: string; error?: MailErrorInfo }>;
  /** Reports sign-ins that finished with nothing waiting; returns the unsubscribe. */
  watchSignIn?(onFailure: (code: string) => void): () => void;
  cancelOAuth?(state: string): Promise<{ accepted: boolean }>;
  getDownloadDir?(): Promise<{ path: string }>;
  /** Removes and returns the oldest payload waiting for a draft. */
  takeInbound?(): Promise<InboundCompose | null>;
  /** Calls `listener` whenever a payload may have arrived; returns the unsubscribe. */
  watchInbound?(listener: () => void): () => void;
  /**
   * Makes the OS-local due notifications match `notices`. Only a phone with its own engine has
   * it; where it is absent the scheduler sends scheduled mail itself.
   */
  syncScheduleNotifications?(notices: readonly ScheduleNotice[]): Promise<{ permission: boolean }>;
  /** The notice posted when the app leaves with mail still unsent. */
  setOutboxNotice?(title: string, body: string): Promise<void>;
}

function toWire(value: unknown): unknown {
  return typeof value === "bigint" ? value.toString() : value;
}

function resultText(value: unknown): string {
  return JSON.stringify(value ?? null);
}

// --- Default Tauri transport ---------------------------------------------------------------

type ListenerEntry = {
  readonly listener: (event: MailBackendEvent) => void;
  readonly passive: boolean;
};

const tauriListeners = new Set<ListenerEntry>();
let tauriSubscription: Promise<UnlistenFn> | null = null;
let rearmTimer: ReturnType<typeof setInterval> | null = null;
let retryTimer: ReturnType<typeof setTimeout> | null = null;
let retryDelayMs = 1_000;
const MAX_RETRY_DELAY_MS = 30_000;
const REARM_INTERVAL_MS = 15_000;

function hasActiveTauriListener(): boolean {
  for (const entry of tauriListeners) {
    if (!entry.passive) return true;
  }
  return false;
}

function dispatchTauriEvent(payload: MailBackendEvent): void {
  for (const entry of tauriListeners) {
    try {
      entry.listener(payload);
    } catch (error) {
      console.error("[mail] event listener failed", error);
    }
  }
}

function armTauriWatch(forceActive = false): void {
  const cmd = forceActive || hasActiveTauriListener() ? "cmd_mail_watch" : "cmd_mail_watch_passive";
  void invoke<boolean>(cmd).then(
    (watching) => {
      if (watching !== false) retryDelayMs = 1_000;
    },
    () => undefined,
  );
}

function scheduleTauriRetry(): void {
  if (retryTimer || tauriListeners.size === 0) return;
  const delay = retryDelayMs;
  retryDelayMs = Math.min(retryDelayMs * 2, MAX_RETRY_DELAY_MS);
  retryTimer = setTimeout(() => {
    retryTimer = null;
    ensureTauriSubscribed(false);
  }, delay);
}

const rearmTauriOnWake = () => {
  if (tauriListeners.size > 0) armTauriWatch(false);
};

function ensureTauriSubscribed(forceActive: boolean): void {
  if (!tauriSubscription) {
    const pending = listenTauri<MailBackendEvent>("mail://event", ({ payload }) => dispatchTauriEvent(payload));
    tauriSubscription = pending;
    pending.catch((error: unknown) => {
      console.warn("[mail] mail://event subscription failed; retrying", error);
      if (tauriSubscription === pending) tauriSubscription = null;
      scheduleTauriRetry();
    });
  }
  armTauriWatch(forceActive);
  if (!rearmTimer) {
    rearmTimer = setInterval(rearmTauriOnWake, REARM_INTERVAL_MS);
    if (typeof window !== "undefined") {
      window.addEventListener("focus", rearmTauriOnWake);
      window.addEventListener("online", rearmTauriOnWake);
    }
  }
}

function releaseTauriIfIdle(): void {
  if (tauriListeners.size > 0) return;
  if (rearmTimer) {
    clearInterval(rearmTimer);
    rearmTimer = null;
    if (typeof window !== "undefined") {
      window.removeEventListener("focus", rearmTauriOnWake);
      window.removeEventListener("online", rearmTauriOnWake);
    }
  }
  if (retryTimer) {
    clearTimeout(retryTimer);
    retryTimer = null;
  }
}

async function tauriCallMail(method: string, args: readonly unknown[]): Promise<MailHandlerResult> {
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

export const defaultTauriMailTransport: MailTransport = {
  kind: "tauri",
  call: tauriCallMail,
  subscribe(listener, options) {
    const passive = Boolean(options?.passive);
    const entry: ListenerEntry = { listener, passive };
    tauriListeners.add(entry);
    ensureTauriSubscribed(!passive);
    return () => {
      tauriListeners.delete(entry);
      releaseTauriIfIdle();
    };
  },
  async status() {
    try {
      const res = await invoke<MailStatus>("cmd_mail_status");
      if (res && typeof res.configured === "boolean" && typeof res.opened === "boolean") {
        return res;
      }
      return { configured: false, opened: false };
    } catch {
      return { configured: false, opened: false };
    }
  },
  async openAttachment(token: string) {
    try {
      await invoke("cmd_mail_open_attachment", { path: token });
      return { ok: true, errorMsg: "" };
    } catch (error) {
      const structured = toIpcError(error);
      return {
        ok: false,
        errorMsg: structured.message,
        error: { code: structured.code, message: structured.message, details: structured.details ?? {} },
      };
    }
  },
  async saveAttachment(token: string, filename?: string) {
    const safeName = filename || token.split(/[\\/]/).pop()?.replace(/^[0-9a-f]{64}_/, "") || "attachment";
    try {
      const savedPath = await invoke<string>("cmd_mail_save_attachment", { path: token, filename: safeName });
      return { ok: true, errorMsg: "", savedPath };
    } catch (error) {
      return { ok: false, errorMsg: toIpcError(error).message, savedPath: "" };
    }
  },
  async beginOAuth(provider: string, reauthorizeAccountId: string) {
    const options = reauthorizeAccountId ? { reauthorize_account_id: reauthorizeAccountId } : {};
    const started = await tauriCallMail("OAuthLoopbackSignIn", [provider, JSON.stringify(options)]);
    if (!started.ok) return { ok: false, errorJson: started.resultJson, state: "" };
    let parsed: { state?: string; auth_url?: string };
    try {
      parsed = JSON.parse(started.resultJson) as { state?: string; auth_url?: string };
    } catch {
      return { ok: false, errorJson: "OAuth start returned invalid response", state: "" };
    }
    if (!parsed.auth_url || !parsed.state) {
      return { ok: false, errorJson: "OAuth start returned no URL", state: "" };
    }
    let validOAuthUrl = false;
    try {
      const url = new URL(parsed.auth_url);
      const loopbackHost = url.hostname === "127.0.0.1" || url.hostname === "localhost" || url.hostname === "[::1]";
      validOAuthUrl = url.protocol === "https:" || (url.protocol === "http:" && loopbackHost);
    } catch {
      validOAuthUrl = false;
    }
    if (!validOAuthUrl) {
      await tauriCallMail("OAuthCancel", [parsed.state]).catch(() => undefined);
      return { ok: false, errorJson: "OAuth start returned a disallowed URL scheme", state: "" };
    }
    try {
      await invoke("cmd_browser_open_external", { url: parsed.auth_url });
      return { ok: true, errorJson: "", state: parsed.state };
    } catch (error) {
      await tauriCallMail("OAuthCancel", [parsed.state]).catch(() => undefined);
      return { ok: false, errorJson: toIpcError(error).message, state: "" };
    }
  },
  async cancelOAuth(state: string) {
    const result = await tauriCallMail("OAuthCancel", [state]);
    return { accepted: result.ok };
  },
  async getDownloadDir() {
    const { downloadDir } = await import("@tauri-apps/api/path");
    return { path: await downloadDir() };
  },
};

let activeTransport: MailTransport = defaultTauriMailTransport;

export function setMailTransport(transport: MailTransport | null): void {
  activeTransport = transport ?? defaultTauriMailTransport;
}

export function getMailTransport(): MailTransport {
  return activeTransport;
}

/** Runs one synchronous start of a backend call against the transport that was bound when pinned. */
export type MailTransportPin = <T>(step: () => T) => T;

/**
 * Remembers one transport, by default the one bound now. A flow that continues after an await, a
 * dialog or an unmount uses this, so a source switch in between cannot redirect its remaining
 * calls. A view outside Mail passes the store it reads, without binding it for everyone.
 */
export function pinMailTransport(pinned: MailTransport = activeTransport): MailTransportPin {
  return (step) => {
    const current = activeTransport;
    activeTransport = pinned;
    try {
      return step();
    } finally {
      activeTransport = current;
    }
  };
}

/** `api` with every function pinned; each must pick its transport before its first await. */
export function pinMailApi<T extends object>(api: T, pin: MailTransportPin = pinMailTransport()): T {
  // Over an empty target: a bundled module namespace is frozen, and a proxy of it could not
  // answer with anything but the original function.
  return new Proxy({} as T, {
    get(_, key) {
      const value: unknown = Reflect.get(api, key);
      if (typeof value !== "function") return value;
      return (...args: unknown[]) => pin(() => (value as (...values: unknown[]) => unknown)(...args));
    },
  });
}

export function callMail(method: string, args: readonly unknown[]): Promise<MailHandlerResult> {
  return activeTransport.call(method, args);
}

export function onMailEvent(
  listener: (event: MailBackendEvent) => void,
  options?: MailSubscribeOptions,
): () => void {
  return activeTransport.subscribe(listener, options);
}

export function getMailStatus(): Promise<MailStatus> {
  return activeTransport.status();
}

export async function fetchMailUnreadSummary(): Promise<MailUnreadSummary | null> {
  const res = await callMail("GetUnreadSummary", []);
  if (!res.ok) return null;
  try {
    const parsed = JSON.parse(res.resultJson) as Partial<MailUnreadSummary>;
    if (typeof parsed.total_unread === "number") {
      return {
        total_unread: parsed.total_unread,
        by_account: Array.isArray(parsed.by_account) ? parsed.by_account : [],
      };
    }
  } catch {
    // ignore
  }
  return null;
}

export async function loadMailShellPrefs(): Promise<MailShellPrefs> {
  const res = await callMail("GetAppSetting", ["mail_behavior_prefs"]);
  if (!res.ok) return DEFAULT_MAIL_SHELL_PREFS;
  try {
    const raw = JSON.parse(res.resultJson) as string | Record<string, unknown> | null;
    const obj: Record<string, unknown> | null =
      typeof raw === "string"
        ? (JSON.parse(raw) as Record<string, unknown>)
        : raw && typeof raw === "object"
          ? raw
          : null;
    if (!obj) return DEFAULT_MAIL_SHELL_PREFS;
    const preview = obj.notification_preview;
    const validPreview =
      preview === "full" || preview === "sender_subject" || preview === "sender_only" || preview === "none"
        ? preview
        : DEFAULT_MAIL_SHELL_PREFS.notificationPreview;
    return {
      desktopNotifications:
        typeof obj.desktop_notifications === "boolean"
          ? obj.desktop_notifications
          : DEFAULT_MAIL_SHELL_PREFS.desktopNotifications,
      soundEnabled:
        typeof obj.sound_enabled === "boolean"
          ? obj.sound_enabled
          : DEFAULT_MAIL_SHELL_PREFS.soundEnabled,
      unreadBadgeEnabled:
        typeof obj.unread_badge_enabled === "boolean"
          ? obj.unread_badge_enabled
          : DEFAULT_MAIL_SHELL_PREFS.unreadBadgeEnabled,
      notificationPreview: validPreview,
    };
  } catch {
    return DEFAULT_MAIL_SHELL_PREFS;
  }
}

// --- Shell alert ownership & cross-surface open-email handoff ------------------------------

let shellOwnsMailAlerts = false;

export function setShellOwnsMailAlerts(active: boolean): void {
  shellOwnsMailAlerts = active;
}

export function isShellOwningMailAlerts(): boolean {
  return shellOwnsMailAlerts;
}

export const MAIL_SELECT_EMAIL_EVENT = "ferryx:mail-select-email";
let pendingOpenTarget: MailOpenTarget | null = null;

export function requestOpenMailEmail(target: MailOpenTarget): void {
  pendingOpenTarget = target;
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<MailOpenTarget>(MAIL_SELECT_EMAIL_EVENT, { detail: target }));
  }
}

export function takePendingOpenMailEmail(): MailOpenTarget | null {
  const next = pendingOpenTarget;
  pendingOpenTarget = null;
  return next;
}
