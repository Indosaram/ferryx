import { useEffect, useState } from "react";

import { getMigratedItem, REMOTE_TERMINAL_FONT_SIZE_STORAGE_KEY } from "./storageKeys";

export const MIN_TERMINAL_FONT_SIZE = 10;
export const MAX_TERMINAL_FONT_SIZE = 36;

const REMOTE_TERMINAL_FONT_SIZE_EVENT = "ferryx:remote-terminal-font-size";

export function clampTerminalFontSize(fontSize: number): number {
  return Math.min(MAX_TERMINAL_FONT_SIZE, Math.max(MIN_TERMINAL_FONT_SIZE, Math.round(fontSize)));
}

/** The text size chosen for remote terminals; null while they follow the terminal settings. */
export function loadRemoteTerminalFontSize(): number | null {
  try {
    const raw = getMigratedItem(REMOTE_TERMINAL_FONT_SIZE_STORAGE_KEY);
    if (!raw) return null;
    const parsed = Number.parseFloat(raw);
    return Number.isFinite(parsed) ? clampTerminalFontSize(parsed) : null;
  } catch {
    return null;
  }
}

/** Stores the size and applies it to every open remote terminal. Null follows the settings again. */
export function saveRemoteTerminalFontSize(fontSize: number | null): void {
  const next = fontSize === null ? null : clampTerminalFontSize(fontSize);
  try {
    if (next === null) localStorage.removeItem(REMOTE_TERMINAL_FONT_SIZE_STORAGE_KEY);
    else localStorage.setItem(REMOTE_TERMINAL_FONT_SIZE_STORAGE_KEY, String(next));
  } catch {
    // Storage may be unavailable in private browsing or restricted embeds; open terminals still change.
  }
  window.dispatchEvent(new CustomEvent<number | null>(REMOTE_TERMINAL_FONT_SIZE_EVENT, { detail: next }));
}

export function useRemoteTerminalFontSize(): number | null {
  const [fontSize, setFontSize] = useState(loadRemoteTerminalFontSize);
  useEffect(() => {
    const sync = (event: Event) => setFontSize((event as CustomEvent<number | null>).detail);
    window.addEventListener(REMOTE_TERMINAL_FONT_SIZE_EVENT, sync);
    return () => window.removeEventListener(REMOTE_TERMINAL_FONT_SIZE_EVENT, sync);
  }, []);
  return fontSize;
}
