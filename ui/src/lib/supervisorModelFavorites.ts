// The composer's starred models, kept in this computer's local storage.
import { SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY } from "./storageKeys";

type KeyStorage = Pick<Storage, "getItem" | "setItem">;

function localStore(): KeyStorage | null {
  return typeof window !== "undefined" && window.localStorage ? window.localStorage : null;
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
