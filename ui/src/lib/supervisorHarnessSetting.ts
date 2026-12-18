// The supervisor's harness choice (Settings > Agents > Supervisor) and the composer's starred
// models. Both live in this computer's local storage; the phone has no copy and falls back to the
// first available harness.
import { SUPERVISOR_HARNESS_STORAGE_KEY, SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY } from "./storageKeys";
import type { HarnessView } from "./supervisorChatTypes";

type KeyStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

function localStore(): KeyStorage | null {
  return typeof window !== "undefined" && window.localStorage ? window.localStorage : null;
}

export function readSupervisorHarnessId(storage: KeyStorage | null = localStore()): string | null {
  try {
    const value = storage?.getItem(SUPERVISOR_HARNESS_STORAGE_KEY) ?? null;
    return value && value.trim() ? value : null;
  } catch {
    return null;
  }
}

/** `null` clears the choice: new threads take the first available harness. */
export function writeSupervisorHarnessId(harnessId: string | null, storage: KeyStorage | null = localStore()): void {
  try {
    if (harnessId) storage?.setItem(SUPERVISOR_HARNESS_STORAGE_KEY, harnessId);
    else storage?.removeItem(SUPERVISOR_HARNESS_STORAGE_KEY);
  } catch {
    // Disabled storage: the choice lasts until the settings close.
  }
}

/** The configured harness while it is usable, else the first enabled and available one. */
export function resolveSupervisorHarness(harnesses: readonly HarnessView[], configuredId: string | null): HarnessView | null {
  const usable = (harness: HarnessView) => harness.enabled && harness.available;
  const configured = configuredId ? harnesses.find((harness) => harness.id === configuredId) : undefined;
  if (configured && usable(configured)) return configured;
  return harnesses.find(usable) ?? null;
}

export function readModelFavorites(storage: KeyStorage | null = localStore()): readonly string[] {
  try {
    const parsed: unknown = JSON.parse(storage?.getItem(SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY) ?? "[]");
    return Array.isArray(parsed) ? parsed.filter((key): key is string => typeof key === "string") : [];
  } catch {
    return [];
  }
}

export function writeModelFavorites(keys: readonly string[], storage: KeyStorage | null = localStore()): void {
  try {
    storage?.setItem(SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY, JSON.stringify(keys));
  } catch {
    // Disabled storage: the stars last for this session.
  }
}
