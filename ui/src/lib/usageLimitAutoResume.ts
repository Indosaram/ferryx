import { useSyncExternalStore } from "react";

import type { AccountProvider } from "./agentAccounts";
import { AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY } from "./storageKeys";

export { AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY };

export const AGENTS_AUTO_RESUME_CHANGED_EVENT = "ferryx:agents-auto-resume-on-limit-reset";

function browserStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/**
 * Reads `ferryx.agents.autoResumeOnLimitReset`. Strictly opt-in: defaults to `false` unless
 * explicitly stored as `"true"`.
 */
export function loadAutoResumeOnLimitReset(storage: Storage | null = browserStorage()): boolean {
  if (!storage) return false;
  try {
    return storage.getItem(AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

/** Persists `ferryx.agents.autoResumeOnLimitReset` and notifies live listeners. */
export function saveAutoResumeOnLimitReset(
  enabled: boolean,
  storage: Storage | null = browserStorage(),
): boolean {
  try {
    storage?.setItem(AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY, String(enabled));
  } catch (error) {
    console.warn("Failed to persist autoResumeOnLimitReset setting", error);
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(
      new CustomEvent<boolean>(AGENTS_AUTO_RESUME_CHANGED_EVENT, { detail: enabled }),
    );
  }
  return enabled;
}

function subscribeSetting(listener: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  const onStorage = (event: StorageEvent) => {
    if (event.key === AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY || event.key === null) {
      listener();
    }
  };
  window.addEventListener(AGENTS_AUTO_RESUME_CHANGED_EVENT, listener);
  window.addEventListener("storage", onStorage);
  return () => {
    window.removeEventListener(AGENTS_AUTO_RESUME_CHANGED_EVENT, listener);
    window.removeEventListener("storage", onStorage);
  };
}

/** Live value of `ferryx.agents.autoResumeOnLimitReset` (default `false`). */
export function useAutoResumeOnLimitReset(): boolean {
  return useSyncExternalStore(
    subscribeSetting,
    () => loadAutoResumeOnLimitReset(),
    () => false,
  );
}

export type UsageLimitPausePhase =
  | "waitingForReset"
  | "fallbackRecommended"
  | "resumeDispatched"
  | "cancelledByHumanInput"
  | "disabled";

export type UsageLimitPauseState = {
  readonly sessionId: string;
  readonly provider: AccountProvider;
  readonly accountId: string | null;
  readonly detectedAtMs: number;
  readonly expectedResetAtMs: number | null;
  readonly pausedAtSeq: number;
  readonly phase: UsageLimitPausePhase;
  /** Per-session override; `null` inherits global `ferryx.agents.autoResumeOnLimitReset`. */
  readonly sessionOverride: boolean | null;
  /** Owner-approved fallback account recommended for handoff, if any. */
  readonly fallbackAccountId?: string | null;
};

export function resolveSessionAutoResumeEnabled(
  pause: Pick<UsageLimitPauseState, "sessionOverride">,
  globalEnabled: boolean,
): boolean {
  return pause.sessionOverride ?? globalEnabled;
}

export function isActiveUsageLimitPause(
  pause: UsageLimitPauseState | null | undefined,
): pause is UsageLimitPauseState {
  if (!pause) return false;
  return pause.phase !== "cancelledByHumanInput" && pause.phase !== "resumeDispatched";
}

/** Compact deterministic countdown label for the usage-limit status pill. */
export function formatResetCountdown(
  expectedResetAtMs: number | null,
  nowMs: number,
): string {
  if (expectedResetAtMs === null || !Number.isFinite(expectedResetAtMs)) {
    return "Waiting for quota reset";
  }
  const remainingMs = expectedResetAtMs - nowMs;
  if (remainingMs <= 0) {
    return "Reset due — checking quota";
  }
  const totalSeconds = Math.ceil(remainingMs / 1000);
  if (totalSeconds < 60) {
    return `Resets in ${totalSeconds}s`;
  }
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  if (hours > 0) {
    return minutes > 0 ? `Resets in ${hours}h ${minutes}m` : `Resets in ${hours}h`;
  }
  return seconds > 0 ? `Resets in ${minutes}m ${seconds}s` : `Resets in ${minutes}m`;
}

class UsageLimitPauseStore {
  private pauses = new Map<string, UsageLimitPauseState>();
  private listeners = new Set<() => void>();

  private emit(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getPause(sessionId: string): UsageLimitPauseState | null {
    return this.pauses.get(sessionId) ?? null;
  }

  setPause(pause: UsageLimitPauseState): void {
    this.pauses.set(pause.sessionId, pause);
    this.emit();
  }

  toggleSessionAutoResume(sessionId: string, enabled: boolean): UsageLimitPauseState | null {
    const existing = this.pauses.get(sessionId);
    if (!existing || !isActiveUsageLimitPause(existing)) return null;
    const next: UsageLimitPauseState = {
      ...existing,
      sessionOverride: enabled,
      phase: enabled
        ? existing.fallbackAccountId
          ? "fallbackRecommended"
          : "waitingForReset"
        : "disabled",
    };
    this.pauses.set(sessionId, next);
    this.emit();
    return next;
  }

  cancelPause(sessionId: string): UsageLimitPauseState | null {
    const existing = this.pauses.get(sessionId);
    if (!existing || !isActiveUsageLimitPause(existing)) return null;
    const next: UsageLimitPauseState = {
      ...existing,
      phase: "cancelledByHumanInput",
      fallbackAccountId: null,
    };
    this.pauses.set(sessionId, next);
    this.emit();
    return next;
  }

  clearPause(sessionId: string): void {
    if (this.pauses.delete(sessionId)) {
      this.emit();
    }
  }

  reset(): void {
    if (this.pauses.size > 0) {
      this.pauses.clear();
      this.emit();
    }
  }
}

export const usageLimitPauseStore = new UsageLimitPauseStore();

export function useUsageLimitPause(sessionId: string): UsageLimitPauseState | null {
  return useSyncExternalStore(
    usageLimitPauseStore.subscribe,
    () => usageLimitPauseStore.getPause(sessionId),
    () => null,
  );
}
