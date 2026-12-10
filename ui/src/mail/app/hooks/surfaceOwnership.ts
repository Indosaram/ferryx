// Copyright 2026 Maho Browser. All rights reserved.

import { useCallback, useEffect, useState } from "react";

/**
 * One window can mount mail twice at once (full-screen tab plus a split pane),
 * and both mounts run the same sync hooks. Automatic work — foreground IMAP
 * sync, arrival sound, OS notification — must therefore be raised by one surface
 * only. Ownership is the oldest live claim, resolved at call time so a survivor
 * takes over when the owner unmounts. User-initiated actions skip this gate:
 * a manual sync click belongs to whichever surface the user is looking at.
 */
const claims: symbol[] = [];

export function useOwnsMailSurface(): () => boolean {
  const [claim] = useState(() => Symbol("mail-surface"));

  useEffect(() => {
    claims.push(claim);
    return () => {
      const index = claims.indexOf(claim);
      if (index !== -1) claims.splice(index, 1);
    };
  }, [claim]);

  return useCallback(() => claims[0] === claim, [claim]);
}

export function resetMailSurfaceOwnershipForTests(): void {
  claims.length = 0;
  releaseAlertLock();
}

// --- Cross-window alert ownership -------------------------------------------------------------
//
// `claims` is per JS context, and every Ferryx window is its own context: two windows with a
// mail pane both played the arrival sound and both raised the OS notification. Arrival alerts
// are additionally gated on a Web Lock that exactly one window holds while it has a mail
// surface; when that window closes the lock passes to the next waiting window. Where Web Locks
// are unavailable the per-context gate alone applies (the previous behaviour).

const ALERT_LOCK = "ferryx.mail.alert-owner";
let alertLockHeld = false;
let alertLockRequested = false;
let releaseAlertLockHolder: (() => void) | null = null;
let alertAbort: AbortController | null = null;

interface LockManagerLike {
  request(
    name: string,
    options: { mode: "exclusive"; signal?: AbortSignal },
    callback: () => Promise<void>,
  ): Promise<unknown>;
}

function lockManager(): LockManagerLike | null {
  const locks = (globalThis.navigator as { locks?: LockManagerLike } | undefined)?.locks;
  return locks && typeof locks.request === "function" ? locks : null;
}

function requestAlertLock(): void {
  const locks = lockManager();
  if (!locks || alertLockRequested) return;
  alertLockRequested = true;
  alertAbort = new AbortController();
  void locks
    .request(ALERT_LOCK, { mode: "exclusive", signal: alertAbort.signal }, () => {
      alertLockHeld = true;
      return new Promise<void>((resolve) => {
        releaseAlertLockHolder = resolve;
      });
    })
    .catch(() => undefined)
    .finally(() => {
      alertLockHeld = false;
      alertLockRequested = false;
      releaseAlertLockHolder = null;
    });
}

function releaseAlertLock(): void {
  alertAbort?.abort();
  alertAbort = null;
  releaseAlertLockHolder?.();
  releaseAlertLockHolder = null;
  alertLockHeld = false;
  alertLockRequested = false;
}

/**
 * `true` when this surface may raise automatic arrival alerts (sound, OS notification): it owns
 * the surface in its window and its window owns alerts across windows. Takes the surface's own
 * `useOwnsMailSurface` gate: a second claim here would never be the oldest one in its window.
 */
export function useOwnsMailAlerts(ownsSurface: () => boolean): () => boolean {
  useEffect(() => {
    requestAlertLock();
    return () => {
      // Release only when the last surface of this window is gone.
      queueMicrotask(() => {
        if (claims.length === 0) releaseAlertLock();
      });
    };
  }, []);
  return useCallback(() => ownsSurface() && (lockManager() === null || alertLockHeld), [ownsSurface]);
}
