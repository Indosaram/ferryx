// Startup "settled" gate: the moment the first meaningful content is on screen (a ready active
// terminal pane, the empty-project welcome view, or an actionable boot-error panel; never the
// bare boot splash), or the startup deadline passed. Settling is one-way and idempotent: the
// first call records the reason and reveals the window once, on the next animation frame so the
// content has painted (or after a bounded timeout when a hidden webview suspends rAF), retrying
// one failed reveal; every later call is a no-op.
// The bootstraps that would compete with the session restore wait for this gate. A project on a
// paired machine cannot restore before the paired inventory is read, so it asks for that part
// itself (`requirePairedHosts`); otherwise the gate and the inventory would wait for each other.

import { isTauri } from "@tauri-apps/api/core";
import { useSyncExternalStore } from "react";

import { revealWindow } from "../lib/tauri";

export type StartupSettledReason = "first-meaningful-paint" | "empty-project" | "boot-error" | "deadline";

export interface StartupSettledState {
  readonly settled: boolean;
  readonly reason: StartupSettledReason | null;
  readonly settledAtMs: number | null;
}

export interface StartupRevealDeps {
  /** Brings the window forward (`cmd_window_reveal`). */
  readonly reveal: () => Promise<void>;
  readonly scheduleFrame: (callback: () => void) => void;
  readonly now: () => number;
}

/** A hidden WKWebView/WebView2 may never fire rAF, so the reveal falls back to a timer. */
const REVEAL_FRAME_FALLBACK_MS = 250;

/** No start may hold the gate longer than this: a hung command, or a project that cannot open. */
export const STARTUP_SETTLE_DEADLINE_MS = 15_000;

const UNSETTLED: StartupSettledState = Object.freeze({ settled: false, reason: null, settledAtMs: null });

function defaultDeps(): StartupRevealDeps {
  return {
    reveal: async () => {
      if (!isTauri()) return;
      await revealWindow();
    },
    scheduleFrame: (callback) => {
      let ran = false;
      const run = () => {
        if (ran) return;
        ran = true;
        cancelAnimationFrame(frame);
        clearTimeout(timer);
        callback();
      };
      const timer = setTimeout(run, REVEAL_FRAME_FALLBACK_MS);
      const frame = requestAnimationFrame(run);
    },
    now: () => Date.now(),
  };
}

let state: StartupSettledState = UNSETTLED;
let pairedHostsRequired = false;
let deps: StartupRevealDeps = defaultDeps();
const listeners = new Set<() => void>();

function notify(): void {
  for (const listener of Array.from(listeners)) listener();
}

export function subscribeStartupSettled(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function getStartupSettledSnapshot(): StartupSettledState {
  return state;
}

/** Settles startup with `reason`. Returns true only for the call that settled it. */
export function markStartupSettled(reason: StartupSettledReason): boolean {
  if (state.settled) return false;
  const { reveal, scheduleFrame, now } = deps;
  state = Object.freeze({ settled: true, reason, settledAtMs: now() });
  notify();
  scheduleFrame(() => {
    reveal()
      .catch(() => reveal())
      .catch((error: unknown) => {
        console.warn("Startup window reveal failed:", error);
      });
  });
  return true;
}

/** The active project is on a paired machine: read the paired inventory before startup settles. */
export function requirePairedHosts(): void {
  if (pairedHostsRequired) return;
  pairedHostsRequired = true;
  notify();
}

/**
 * Runs each bootstrap once: `secondary` when startup settles, `pairedHosts` then or as soon as the
 * active project requires it. Startup settles at the deadline at the latest. Returns a stop.
 */
export function scheduleStartupBootstraps(run: { pairedHosts: () => void; secondary: () => void }): () => void {
  let pairedHostsStarted = false;
  let stopped = false;
  const advance = () => {
    if (!pairedHostsStarted && (pairedHostsRequired || state.settled)) {
      pairedHostsStarted = true;
      run.pairedHosts();
    }
    if (!state.settled || stopped) return;
    stop();
    run.secondary();
  };
  const timer = setTimeout(() => markStartupSettled("deadline"), STARTUP_SETTLE_DEADLINE_MS);
  const unsubscribe = subscribeStartupSettled(advance);
  const stop = () => {
    stopped = true;
    clearTimeout(timer);
    unsubscribe();
  };
  advance();
  return stop;
}

export function useStartupSettled(): StartupSettledState {
  return useSyncExternalStore(subscribeStartupSettled, getStartupSettledSnapshot, getStartupSettledSnapshot);
}

/** Restores the unsettled state; `overrides` replace the reveal/frame/clock dependencies. */
export function resetStartupSettledForTests(overrides: Partial<StartupRevealDeps> = {}): void {
  deps = { ...defaultDeps(), ...overrides };
  pairedHostsRequired = false;
  if (state === UNSETTLED) return;
  state = UNSETTLED;
  notify();
}
