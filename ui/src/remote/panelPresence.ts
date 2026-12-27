// Tells the gateway whether this client shows the panel. While any client does, decision pushes
// are held back (plan D13: no push while a client shows the panel). The gateway forgets a client
// that goes quiet after PANEL_PRESENCE_STALE (120 s), so a heartbeat well inside that keeps a
// shown panel counted and a crashed or suspended page stops counting by itself.
//
// Every report also says whether the screen is being recorded or mirrored, so the gateway can
// keep secrets out of pushes while it is. Only the native mobile shell can tell
// (`get_screen_captured`, iOS); the web app and PWA report `false`.
import { useEffect, useRef } from "react";

import { jsonPost, type PushRequest } from "../lib/pushSubscription";

export const PANEL_PRESENCE_HEARTBEAT_MS = 45_000;
/** The native shell's command answering `{ supported, captured }`. */
export const SCREEN_CAPTURED_COMMAND = "get_screen_captured";
/** Dispatched on `window` by the native shell whenever capture starts or stops (`{ captured }`). */
export const SCREEN_CAPTURE_EVENT = "ferryx:screen-capture-changed";

/** Privacy signals sent with a presence report; a field left undefined is not sent. */
export type PanelPresencePrivacy = {
  /** The screen is being captured or mirrored. */
  readonly screenCaptured?: boolean;
  /** The person asked for pushes to stay silent. */
  readonly privacySilence?: boolean;
};

/** Reads the capture state; null when this runtime cannot tell (the report then says `false`). */
export type ScreenCaptureReader = () => Promise<boolean> | null;

type InvokeFn = (command: string) => Promise<unknown>;

function inNativeShell(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

async function defaultInvoke(command: string): Promise<unknown> {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke(command);
}

/**
 * Asks the native shell whether the screen is captured. Outside the shell it answers null; an
 * invoke failure or a malformed answer is `false`, never a thrown error.
 */
export function readScreenCaptured(invoke: InvokeFn = defaultInvoke, native: boolean = inNativeShell()): Promise<boolean> | null {
  if (!native) return null;
  return invoke(SCREEN_CAPTURED_COMMAND).then(
    (state) => (state as { captured?: unknown } | null)?.captured === true,
    () => false,
  );
}

/** One report. Resolves false on any failure: presence is best effort, never user-facing. */
export async function reportPanelVisible(
  request: PushRequest,
  visible: boolean,
  privacy: PanelPresencePrivacy = {},
): Promise<boolean> {
  const body: { visible: boolean; screenCaptured?: boolean; privacySilence?: boolean } = { visible };
  if (privacy.screenCaptured !== undefined) body.screenCaptured = privacy.screenCaptured;
  if (privacy.privacySilence !== undefined) body.privacySilence = privacy.privacySilence;
  try {
    const res = await request("/api/v1/push/panel-presence", jsonPost(body));
    return res.ok;
  } catch {
    return false;
  }
}

/**
 * Reports `shown` (the panel is the screen) while the page is in the foreground: on show, on a
 * heartbeat, on focus, on a capture change, and a final hidden on hide, background or unmount.
 * Each report reads the capture state first; reports go out in the order they were asked for.
 * `request` null reports nothing.
 */
export function usePanelPresence(
  request: PushRequest | null,
  shown: boolean,
  readCapture: ScreenCaptureReader = readScreenCaptured,
  privacySilence?: boolean,
): void {
  const readCaptureRef = useRef(readCapture);
  readCaptureRef.current = readCapture;
  const privacySilenceRef = useRef(privacySilence);
  privacySilenceRef.current = privacySilence;
  const reportingRef = useRef(false);
  const reportFnRef = useRef<((visible: boolean, known?: boolean) => void) | null>(null);
  const prevPrivacyRef = useRef(privacySilence);
  const syncedRequestRef = useRef<PushRequest | null>(null);

  useEffect(() => {
    if (!request) {
      syncedRequestRef.current = null;
      return;
    }
    const isNewRequest = syncedRequestRef.current !== request;
    syncedRequestRef.current = request;
    let reporting = false;
    let timer: ReturnType<typeof setInterval> | undefined;
    // Reports waiting on a capture read; a report with nothing to wait for and nothing ahead of it
    // is sent at once, so the web app reports in the same tick as its trigger.
    let queue: Promise<unknown> | null = null;
    const buildPrivacy = (screenCaptured: boolean): PanelPresencePrivacy =>
      privacySilenceRef.current !== undefined
        ? { screenCaptured, privacySilence: privacySilenceRef.current }
        : { screenCaptured };
    const report = (visible: boolean, known?: boolean) => {
      const capture = known === undefined ? readCaptureRef.current() : null;
      if (capture === null && queue === null) {
        void reportPanelVisible(request, visible, buildPrivacy(known ?? false));
        return;
      }
      const screenCaptured = capture ?? Promise.resolve(known ?? false);
      const next: Promise<unknown> = (queue ?? Promise.resolve())
        .then(() => screenCaptured)
        .then((captured) => reportPanelVisible(request, visible, buildPrivacy(captured)))
        .finally(() => {
          if (queue === next) queue = null;
        });
      queue = next;
    };
    reportFnRef.current = report;
    const sync = () => {
      const visible = shown && document.visibilityState !== "hidden";
      if (visible && !reporting) {
        reporting = true;
        reportingRef.current = true;
        prevPrivacyRef.current = privacySilenceRef.current;
        report(true);
        timer = setInterval(() => report(true), PANEL_PRESENCE_HEARTBEAT_MS);
      } else if (!visible && reporting) {
        reporting = false;
        reportingRef.current = false;
        clearInterval(timer);
        report(false);
      }
    };
    const onFocus = () => {
      if (reporting) report(true);
    };
    let cancelled = false;
    let captureEventSeen = false;
    const onCaptureChanged = (event: Event) => {
      captureEventSeen = true;
      const captured = (event as CustomEvent<{ captured?: unknown } | null>).detail?.captured;
      report(reporting, captured === true);
    };
    sync();
    if (!reporting && isNewRequest) {
      if (privacySilenceRef.current === true) {
        prevPrivacyRef.current = privacySilenceRef.current;
        report(false);
      } else {
        const initialCapture = readCaptureRef.current();
        if (initialCapture !== null) {
          void initialCapture.then(
            (captured) => {
              if (!cancelled && !reporting && !captureEventSeen && captured) {
                report(false, true);
              }
            },
            () => undefined,
          );
        }
      }
    }
    document.addEventListener("visibilitychange", sync);
    window.addEventListener("focus", onFocus);
    window.addEventListener(SCREEN_CAPTURE_EVENT, onCaptureChanged);
    return () => {
      cancelled = true;
      document.removeEventListener("visibilitychange", sync);
      window.removeEventListener("focus", onFocus);
      window.removeEventListener(SCREEN_CAPTURE_EVENT, onCaptureChanged);
      clearInterval(timer);
      reportFnRef.current = null;
      reportingRef.current = false;
      if (reporting) report(false);
    };
  }, [request, shown]);

  useEffect(() => {
    if (prevPrivacyRef.current === privacySilence) return;
    prevPrivacyRef.current = privacySilence;
    if (!request) return;
    reportFnRef.current?.(reportingRef.current);
  }, [privacySilence, request]);
}
