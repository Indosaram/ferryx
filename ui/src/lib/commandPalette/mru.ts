import { useSyncExternalStore } from "react";

import { COMMAND_PALETTE_MRU_STORAGE_KEY } from "../storageKeys";

export const MAX_PALETTE_MRU_ENTRIES = 25;
const EMPTY_MRU: readonly string[] = Object.freeze([]);

const subscribers = new Set<() => void>();
let cachedRaw: string | null | undefined;
let cachedList: readonly string[] = EMPTY_MRU;

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function parseMruJson(raw: string | null): readonly string[] {
  if (!raw) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const seen = new Set<string>();
    const result: string[] = [];
    for (const entry of parsed) {
      if (typeof entry !== "string" || entry.length === 0 || seen.has(entry)) continue;
      seen.add(entry);
      result.push(entry);
      if (result.length >= MAX_PALETTE_MRU_ENTRIES) break;
    }
    return result;
  } catch {
    return [];
  }
}

function notify(): void {
  for (const listener of subscribers) listener();
}

export function loadPaletteMru(storage: Storage | null = defaultStorage()): readonly string[] {
  if (!storage) return EMPTY_MRU;
  let raw: string | null = null;
  try {
    raw = storage.getItem(COMMAND_PALETTE_MRU_STORAGE_KEY);
  } catch {
    return EMPTY_MRU;
  }
  if (storage === defaultStorage()) {
    if (raw === cachedRaw) return cachedList;
    cachedRaw = raw;
    const parsed = parseMruJson(raw);
    cachedList = parsed.length === 0 ? EMPTY_MRU : parsed;
    return cachedList;
  }
  return parseMruJson(raw);
}

export function recordPaletteMru(
  key: string | null | undefined,
  storage: Storage | null = defaultStorage(),
): readonly string[] {
  if (!key || !storage) return loadPaletteMru(storage);
  const current = loadPaletteMru(storage);
  const next = [key, ...current.filter((entry) => entry !== key)].slice(0, MAX_PALETTE_MRU_ENTRIES);
  const serialized = JSON.stringify(next);
  try {
    storage.setItem(COMMAND_PALETTE_MRU_STORAGE_KEY, serialized);
  } catch {
    return current;
  }
  if (storage === defaultStorage()) {
    cachedRaw = serialized;
    cachedList = next;
    notify();
  }
  return next;
}

export function clearPaletteMru(storage: Storage | null = defaultStorage()): void {
  if (!storage) return;
  try {
    storage.removeItem(COMMAND_PALETTE_MRU_STORAGE_KEY);
  } catch {
    // Ignore storage errors in restricted environments.
  }
  if (storage === defaultStorage()) {
    cachedRaw = null;
    cachedList = EMPTY_MRU;
    notify();
  }
}

export function subscribePaletteMru(listener: () => void): () => void {
  subscribers.add(listener);
  return () => {
    subscribers.delete(listener);
  };
}

export function usePaletteMru(): readonly string[] {
  return useSyncExternalStore(
    subscribePaletteMru,
    () => loadPaletteMru(),
    () => EMPTY_MRU,
  );
}
