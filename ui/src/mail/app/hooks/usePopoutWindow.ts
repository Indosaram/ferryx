// Copyright 2026 Maho Browser. All rights reserved.

import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { emit as emitTauri, listen as listenTauri } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { currentWindowLabel, isDesktopRuntime } from "@/lib/windowIdentity";
import { errorToastMessage, useToast } from "../components/ui/Toast";
import type { ComposeInitPayload } from "../events";
import i18next from "i18next";

class PopoutInitTimeoutError extends Error {}

export type { ComposeInitPayload };

export interface PopoutOptions {
  url: string;
  title: string;
  width?: number;
  height?: number;
  /** Optional query string (`emailId=...&popout=1` or `mode=compose&popout=1`) used by native Tauri popouts. */
  query?: string;
  /** Optional staged compose payload handed to Rust before the popout window opens. */
  initPayload?: ComposeInitPayload;
}

export type MailUpdateAction =
  | "markRead"
  | "markUnread"
  | "toggleStar"
  | "delete"
  | "move"
  | "send";

export interface MailUpdatedPayload {
  emailId: string;
  /** Present when a bulk operation updates multiple emails in one cross-window event. */
  emailIds?: string[];
  action: MailUpdateAction;
  sourceLabel: string;
}

export function mailUpdatedIncludes(payload: MailUpdatedPayload, emailId: string): boolean {
  if (payload.emailId === emailId) return true;
  return Array.isArray(payload.emailIds) && payload.emailIds.includes(emailId);
}

export interface MailRollbackPayload {
  emailId: string;
  action: MailUpdateAction;
  sourceLabel: string;
}

const POPOUT_CHANNEL_NAME = "maho-mail-popout";
const TAURI_MAIL_UPDATED_EVENT = "mail://updated";
const TAURI_MAIL_ROLLBACK_EVENT = "mail://rollback";

function sanitizeLabelSegment(raw: string): string {
  const cleaned = raw.replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, 64);
  return cleaned || "item";
}

function queryFromOptions(options: PopoutOptions): string {
  if (options.query) return options.query.replace(/^\?/, "");
  const qIndex = options.url.indexOf("?");
  return qIndex >= 0 ? options.url.slice(qIndex + 1) : "popout=1";
}

function toTauriLabel(label: string): string {
  if (label.startsWith("mail-")) return label;
  return `mail-${sanitizeLabelSegment(label)}`;
}

/** Identity of this window. On Tauri desktop reads the native window label; on web reads `window.name`. */
export function getWindowLabel(): string {
  if (typeof window === "undefined") return "main";
  if (isDesktopRuntime()) return currentWindowLabel();
  return window.name || "main";
}

export function closeSelf(): void {
  if (typeof window === "undefined") return;
  if (isDesktopRuntime()) {
    void getCurrentWindow()
      .close()
      .catch(() => window.close());
    return;
  }
  window.close();
}

interface PopoutMessage {
  event: string;
  payload: unknown;
}

let cachedEmitChannel: { ctor: typeof BroadcastChannel; channel: BroadcastChannel } | null = null;

function getSharedEmitChannel(): BroadcastChannel | null {
  if (typeof BroadcastChannel === "undefined") return null;
  if (cachedEmitChannel && cachedEmitChannel.ctor === BroadcastChannel) {
    return cachedEmitChannel.channel;
  }
  if (cachedEmitChannel) {
    try {
      cachedEmitChannel.channel.close();
    } catch {
      // Ignore close errors on stale/mocked channels.
    }
    cachedEmitChannel = null;
  }
  const channel = new BroadcastChannel(POPOUT_CHANNEL_NAME);
  cachedEmitChannel = { ctor: BroadcastChannel, channel };
  return channel;
}

/** Closes the lazily cached web BroadcastChannel (used on page unload and in test teardown). */
export function resetPopoutEmitChannel(): void {
  if (!cachedEmitChannel) return;
  try {
    cachedEmitChannel.channel.close();
  } catch {
    // Ignore close errors.
  }
  cachedEmitChannel = null;
}

function popoutEmit(event: string, payload: unknown): void {
  if (isDesktopRuntime()) {
    const tauriEvent =
      event === "mail-updated"
        ? TAURI_MAIL_UPDATED_EVENT
        : event === "mail-rollback"
          ? TAURI_MAIL_ROLLBACK_EVENT
          : `mail://${event}`;
    void emitTauri(tauriEvent, payload).catch(() => undefined);
    return;
  }
  const channel = getSharedEmitChannel();
  if (!channel) return;
  const message: PopoutMessage = { event, payload };
  try {
    channel.postMessage(message);
  } catch {
    // Channel may have been closed externally; recreate once and retry.
    resetPopoutEmitChannel();
    const fresh = getSharedEmitChannel();
    fresh?.postMessage(message);
  }
}

function popoutListen(
  event: string,
  handler: (payload: unknown) => void,
): () => void {
  if (isDesktopRuntime()) {
    const tauriEvent =
      event === "mail-updated"
        ? TAURI_MAIL_UPDATED_EVENT
        : event === "mail-rollback"
          ? TAURI_MAIL_ROLLBACK_EVENT
          : `mail://${event}`;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void listenTauri<unknown>(tauriEvent, (ev) => {
      if (!disposed) handler(ev.payload);
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
      unlisten = null;
    };
  }
  if (typeof BroadcastChannel === "undefined") return () => {};
  const channel = new BroadcastChannel(POPOUT_CHANNEL_NAME);
  const onMessage = (e: MessageEvent<PopoutMessage>) => {
    if (e.data && e.data.event === event) handler(e.data.payload);
  };
  channel.addEventListener("message", onMessage);
  return () => {
    channel.removeEventListener("message", onMessage);
    channel.close();
  };
}

const openWindows = new Map<string, Window>();

function popoutUrl(query: string): string {
  const origin = typeof window !== "undefined" ? window.location.origin : "";
  return `${origin}/?${query}`;
}

export async function focusOrCreate(
  label: string,
  options: PopoutOptions,
): Promise<boolean> {
  if (isDesktopRuntime()) {
    const nativeLabel = toTauriLabel(label);
    return invoke<boolean>("cmd_mail_popout_open", {
      request: {
        label: nativeLabel,
        query: queryFromOptions(options),
        title: options.title,
        width: options.width ?? 900,
        height: options.height ?? 700,
        initPayload: options.initPayload ?? null,
      },
    });
  }

  const existing = openWindows.get(label);
  if (existing && !existing.closed) {
    existing.focus();
    return false;
  }

  const width = options.width ?? 900;
  const height = options.height ?? 700;
  const features = `popup=yes,width=${width},height=${height}`;
  const child = window.open(options.url, label, features);
  if (!child) {
    throw new Error("Popup blocked by the browser.");
  }
  openWindows.set(label, child);
  const checkClosedInterval = setInterval(() => {
    if (child.closed) {
      clearInterval(checkClosedInterval);
      if (openWindows.get(label) === child) {
        openWindows.delete(label);
      }
    }
  }, 1000);
  try {
    child.document.title = options.title;
  } catch {
    // Cross-document title set may fail before load; the popout sets its own title.
  }
  return true;
}

export async function closePopout(label: string): Promise<void> {
  if (isDesktopRuntime()) {
    await invoke<void>("cmd_mail_popout_close", { label: toTauriLabel(label) }).catch(() => undefined);
    return;
  }
  const existing = openWindows.get(label);
  if (existing && !existing.closed) {
    existing.close();
  }
  openWindows.delete(label);
}

export function isPopout(): boolean {
  return (
    typeof window !== "undefined" &&
    new URLSearchParams(window.location.search).has("popout")
  );
}

export function getPopoutType(): "reader" | "compose" | null {
  if (typeof window === "undefined") return null;
  const params = new URLSearchParams(window.location.search);
  if (params.has("emailId")) return "reader";
  if (params.get("mode") === "compose") return "compose";
  return null;
}

export function getPopoutEmailId(): string | null {
  if (typeof window === "undefined") return null;
  return new URLSearchParams(window.location.search).get("emailId");
}

export async function emitMailUpdated(
  emailId: string,
  action: MailUpdateAction,
): Promise<void> {
  const payload: MailUpdatedPayload = {
    emailId,
    action,
    sourceLabel: getWindowLabel(),
  };
  popoutEmit("mail-updated", payload);
}

/**
 * Emits a single batched cross-window mail update event for bulk operations instead of
 * firing N separate Tauri IPC or BroadcastChannel messages.
 */
export async function emitMailUpdatedBatch(
  emailIds: readonly string[],
  action: MailUpdateAction,
): Promise<void> {
  if (emailIds.length === 0) return;
  if (emailIds.length === 1) {
    const payload: MailUpdatedPayload = {
      emailId: emailIds[0],
      action,
      sourceLabel: getWindowLabel(),
    };
    popoutEmit("mail-updated", payload);
    return;
  }
  const payload: MailUpdatedPayload = {
    emailId: emailIds[0],
    emailIds: [...emailIds],
    action,
    sourceLabel: getWindowLabel(),
  };
  popoutEmit("mail-updated", payload);
}

export async function emitComposeInit(
  targetLabel: string,
  payload: ComposeInitPayload,
): Promise<void> {
  popoutEmit(`compose:init:${targetLabel}`, payload);
}

export function useMailUpdatedListener(
  onUpdate: (payload: MailUpdatedPayload) => void,
): void {
  const callbackRef = useRef(onUpdate);
  callbackRef.current = onUpdate;

  useEffect(() => {
    const myLabel = getWindowLabel();
    return popoutListen("mail-updated", (raw) => {
      const payload = raw as MailUpdatedPayload;
      if (payload.sourceLabel === myLabel) return;
      callbackRef.current(payload);
    });
  }, []);
}

export async function emitMailRollback(
  emailId: string,
  action: MailUpdateAction,
): Promise<void> {
  const payload: MailRollbackPayload = {
    emailId,
    action,
    sourceLabel: getWindowLabel(),
  };
  popoutEmit("mail-rollback", payload);
}

export function useMailRollbackListener(
  onRollback: (payload: MailRollbackPayload) => void,
): void {
  const callbackRef = useRef(onRollback);
  callbackRef.current = onRollback;

  useEffect(() => {
    const myLabel = getWindowLabel();
    return popoutListen("mail-rollback", (raw) => {
      const payload = raw as MailRollbackPayload;
      if (payload.sourceLabel === myLabel) return;
      callbackRef.current(payload);
    });
  }, []);
}

export function useComposeInitListener(
  onInit: (payload: ComposeInitPayload) => void,
): void {
  const callbackRef = useRef(onInit);
  callbackRef.current = onInit;
  const [received, setReceived] = useState(false);

  useEffect(() => {
    if (received) return;
    const myLabel = getWindowLabel();
    let cancelled = false;

    if (isDesktopRuntime() && myLabel.startsWith("mail-")) {
      void invoke<ComposeInitPayload | null>("cmd_mail_popout_take_init", { label: myLabel })
        .then((staged) => {
          if (cancelled || !staged) return;
          setReceived(true);
          callbackRef.current(staged);
        })
        .catch(() => undefined);
    }

    const unlisten = popoutListen(`compose:init:${myLabel}`, (raw) => {
      if (cancelled) return;
      setReceived(true);
      callbackRef.current(raw as ComposeInitPayload);
    });

    return () => {
      cancelled = true;
      unlisten();
    };
  }, [received]);
}

export function usePopoutWindow() {
  const { toast } = useToast();

  const openReader = useCallback(
    async (emailId: string, subject: string) => {
      const query = `emailId=${encodeURIComponent(emailId)}&popout=1`;
      const label = isDesktopRuntime()
        ? `mail-reader-${sanitizeLabelSegment(emailId)}`
        : `reader-${emailId}`;
      await focusOrCreate(label, {
        url: popoutUrl(query),
        query,
        title: subject || "Email",
        width: 900,
        height: 700,
      });
    },
    [],
  );

  const openCompose = useCallback(
    async (initPayload: ComposeInitPayload): Promise<boolean> => {
      if (isDesktopRuntime()) {
        const label = `mail-compose-${Date.now()}`;
        try {
          await focusOrCreate(label, {
            url: popoutUrl("mode=compose&popout=1"),
            query: "mode=compose&popout=1",
            title: initPayload.subject?.trim() || i18next.t("app.compose"),
            width: 800,
            height: 650,
            initPayload,
          });
          return true;
        } catch (err) {
          toast("error", errorToastMessage(err, i18next.t("compose.popoutOpenFailed")));
          return false;
        }
      }

      const label = `compose-${Date.now()}`;
      const created = await focusOrCreate(label, {
        url: popoutUrl("mode=compose&popout=1"),
        title: i18next.t("app.compose"),
        width: 800,
        height: 650,
      });

      if (!created) {
        return true;
      }

      let resolved = false;
      let unlistenFn: (() => void) | undefined;
      let pingTimer: ReturnType<typeof setTimeout> | undefined;

      try {
        await new Promise<void>((resolve, reject) => {
          const timeout10s = setTimeout(async () => {
            if (resolved) return;
            resolved = true;
            unlistenFn?.();
            if (pingTimer) clearTimeout(pingTimer);
            await closePopout(label);
            reject(new PopoutInitTimeoutError(i18next.t("compose.popoutInitFailed")));
          }, 10000);

          pingTimer = setTimeout(() => {
            if (resolved) return;
            popoutEmit(`compose:ping:${label}`, null);
          }, 5000);

          unlistenFn = popoutListen(`compose:ready:${label}`, () => {
            if (resolved) return;
            resolved = true;
            clearTimeout(timeout10s);
            if (pingTimer) clearTimeout(pingTimer);
            unlistenFn?.();
            resolve();
          });
        });

        await emitComposeInit(label, initPayload);
        return true;
      } catch (err) {
        const lead =
          err instanceof PopoutInitTimeoutError
            ? err.message
            : i18next.t("compose.popoutOpenFailed");
        toast("error", errorToastMessage(err, lead));
        return false;
      }
    },
    [toast],
  );

  const close = useCallback(async (label: string) => {
    await closePopout(label);
  }, []);

  return {
    openReader,
    openCompose,
    close,
    isPopout: isPopout(),
    popoutType: getPopoutType(),
    popoutEmailId: getPopoutEmailId(),
  };
}

/** Emits the compose-ready signal and answers ping requests from the opener.
 *  Used by the compose popout window to complete the open handshake. */
export function announceComposeReady(): () => void {
  if (isDesktopRuntime()) {
    return () => {};
  }
  const label = getWindowLabel();
  popoutEmit(`compose:ready:${label}`, null);
  return popoutListen(`compose:ping:${label}`, () => {
    popoutEmit(`compose:ready:${label}`, null);
  });
}
