import { useSyncExternalStore } from "react";

import { getBrowserState, onBrowserStateChanged } from "./browserTauri";

/**
 * Whether each tab's engine loads its page past an untrusted certificate the user accepted, as
 * the host reports it (`BrowserState.certificateOverridden`, see
 * crates/ferryx-browser/src/browser/certificate_overrides.rs). The host keeps those exceptions for the whole
 * process, so a second window or a reloaded app webview reads them back from it: a tab seen for
 * the first time is asked once, and every later state change updates it.
 */
type Listener = () => void;

const overridden = new Map<string, boolean>();
const asked = new Set<string>();
const listeners = new Set<Listener>();
let version = 0;
let stopHostUpdates: (() => void) | null = null;

function set(browserId: string, value: boolean): void {
  if (overridden.get(browserId) === value) return;
  overridden.set(browserId, value);
  version += 1;
  for (const listener of listeners) listener();
}

function startHostUpdates(): void {
  let stopped = false;
  let unlisten: (() => void) | undefined;
  stopHostUpdates = () => {
    stopped = true;
    unlisten?.();
  };
  void Promise.resolve()
    .then(() => onBrowserStateChanged((payload) => set(payload.browserId, payload.certificateOverridden === true)))
    .then((stop) => {
      if (stopped) stop();
      else unlisten = stop;
    })
    .catch((error: unknown) => console.warn("Certificate state updates are unavailable", error));
}

function subscribe(listener: Listener): () => void {
  listeners.add(listener);
  if (!stopHostUpdates) startHostUpdates();
  return () => {
    listeners.delete(listener);
    if (listeners.size > 0 || !stopHostUpdates) return;
    stopHostUpdates();
    stopHostUpdates = null;
    // Nothing hears the host now, so what is known would go stale: the next mount asks again.
    overridden.clear();
    asked.clear();
  };
}

function askHost(browserId: string): void {
  if (asked.has(browserId)) return;
  asked.add(browserId);
  void Promise.resolve()
    .then(() => getBrowserState(browserId))
    .then((state) => {
      // A state change that arrived meanwhile is newer than this answer.
      if (!overridden.has(browserId)) set(browserId, state?.certificateOverridden === true);
    })
    .catch(() => {
      // No session (yet): its first state change reports the flag.
    });
}

/** Whether `browserId`'s page is loaded past a certificate error the user accepted. */
export function useCertificateOverridden(browserId: string | undefined): boolean {
  useSyncExternalStore(subscribe, () => version, () => version);
  if (!browserId) return false;
  if (!overridden.has(browserId)) askHost(browserId);
  return overridden.get(browserId) === true;
}
