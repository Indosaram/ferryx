import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import { isTauri } from "@tauri-apps/api/core";
import {
  openNativePopupMenu,
  type NativeMenuCommand,
  type NativeMenuEntry,
  type NativeMenuPoint,
} from "./nativeMenu";

export type { NativeMenuCommand, NativeMenuEntry, NativeMenuItemSpec, NativeMenuPoint } from "./nativeMenu";

/**
 * Strips leading/trailing separators, collapses consecutive separators, and drops empty submenus
 * without mutating the input array. Defined here (not imported from `./nativeMenu`) so existing
 * unit tests that partially mock `../lib/nativeMenu` continue working unchanged.
 */
export function normalizeMenuEntries(entries: readonly NativeMenuEntry[]): NativeMenuEntry[] {
  const result: NativeMenuEntry[] = [];
  for (const entry of entries) {
    if (entry.kind === "separator") {
      if (result.length === 0 || result[result.length - 1]?.kind === "separator") continue;
      result.push(entry);
    } else if (entry.kind === "submenu") {
      const children = normalizeMenuEntries(entry.items);
      if (children.length === 0) continue;
      result.push({ ...entry, items: children });
    } else {
      result.push(entry);
    }
  }
  while (result.length > 0 && result[result.length - 1]?.kind === "separator") {
    result.pop();
  }
  return result;
}

export type ContextMenuOptions = {
  readonly signal?: AbortSignal;
  /** Force the DOM fallback menu even inside Tauri (e.g. for isolated DOM surfaces). */
  readonly preferDom?: boolean;
  /** Accessible label for the DOM fallback dialog/menu. */
  readonly ariaLabel?: string;
  /** Optional test ID for the DOM fallback container. */
  readonly testId?: string;
  /**
   * When rendered as a DOM fallback over a native surface, controls whether the menu requests
   * viewport-wide native surface yielding (`"force"`) or rect occlusion (`"rect"`). Defaults to `"rect"`.
   */
  readonly nativeYield?: "rect" | "force" | "off";
  /** Invoked when the DOM fallback closes without selecting an item. */
  readonly onDismiss?: () => void;
};

export type ActiveDomContextMenu = {
  readonly id: number;
  readonly items: readonly NativeMenuEntry[];
  readonly position: NativeMenuPoint;
  readonly ariaLabel: string;
  readonly testId?: string;
  readonly nativeYield: "rect" | "force" | "off";
  readonly select: (id: string) => void;
  readonly dismiss: () => void;
};

let nextDomMenuId = 1;
let activeDomMenu: ActiveDomContextMenu | null = null;
const domListeners = new Set<() => void>();

function notifyDomListeners(): void {
  for (const listener of domListeners) listener();
}

export function subscribeActiveDomContextMenu(listener: () => void): () => void {
  domListeners.add(listener);
  return () => {
    domListeners.delete(listener);
  };
}

export function getActiveDomContextMenu(): ActiveDomContextMenu | null {
  return activeDomMenu;
}

export function dismissActiveDomContextMenu(): void {
  if (!activeDomMenu) return;
  activeDomMenu.dismiss();
}

/**
 * Unified context menu entry point across desktop (OS native popup above native terminal/browser
 * child surfaces) and web/remote/test runtimes (viewport-clamped portaled DOM fallback via
 * `ContextMenuHost`).
 */
export async function openContextMenu(
  command: NativeMenuCommand,
  items: readonly NativeMenuEntry[],
  position: NativeMenuPoint,
  onAction: (id: string) => void,
  options?: ContextMenuOptions,
): Promise<() => void> {
  if (options?.signal?.aborted) {
    options.onDismiss?.();
    return () => undefined;
  }
  const normalized = normalizeMenuEntries(items);
  if (normalized.length === 0) {
    options?.onDismiss?.();
    return () => undefined;
  }
  if ((isTauri() || domListeners.size === 0) && !options?.preferDom) {
    return options?.onDismiss
      ? openNativePopupMenu(command, normalized, position, onAction, options.signal, options.onDismiss)
      : openNativePopupMenu(command, normalized, position, onAction, options?.signal);
  }
  if (domListeners.size === 0) {
    options?.onDismiss?.();
    return () => undefined;
  }

  // Close any previous DOM context menu before opening the new one.
  activeDomMenu?.dismiss();

  const id = nextDomMenuId++;
  let closed = false;
  const finish = (selectedId: string | null) => {
    if (closed) return;
    closed = true;
    options?.signal?.removeEventListener("abort", onAbort);
    if (activeDomMenu?.id === id) {
      activeDomMenu = null;
      notifyDomListeners();
    }
    if (selectedId !== null) {
      onAction(selectedId);
    } else {
      options?.onDismiss?.();
    }
  };
  const onAbort = () => finish(null);
  options?.signal?.addEventListener("abort", onAbort, { once: true });

  activeDomMenu = {
    id,
    items: normalized,
    position,
    ariaLabel: options?.ariaLabel ?? "Context menu",
    testId: options?.testId,
    nativeYield: options?.nativeYield ?? "rect",
    select: (selectedId) => finish(selectedId),
    dismiss: () => finish(null),
  };
  notifyDomListeners();

  return () => finish(null);
}

let lastContextMenuKeyAt = 0;
let suppressKeyFollowupCleanup: (() => void) | null = null;

function clearKeyFollowupSuppressor(): void {
  suppressKeyFollowupCleanup?.();
  suppressKeyFollowupCleanup = null;
}

/**
 * Records that a `Shift+F10` / `ContextMenu` keydown just opened a menu and installs a short-lived
 * capture-phase `contextmenu` suppressor so Chromium/WebView2's synthetic follow-up `(0, 0)`
 * `contextmenu` event never reaches any UI surface (preventing double-open and aborting popup #1).
 */
export function markContextMenuKeyHandled(): void {
  lastContextMenuKeyAt = typeof performance !== "undefined" ? performance.now() : Date.now();
  clearKeyFollowupSuppressor();
  if (typeof window === "undefined") return;
  const onFollowupContextMenu = (event: MouseEvent) => {
    if (event.clientX === 0 && event.clientY === 0 && wasContextMenuKeyJustHandled(80)) {
      event.preventDefault();
      event.stopImmediatePropagation();
      clearKeyFollowupSuppressor();
    }
  };
  const onPointerDown = () => clearKeyFollowupSuppressor();
  const timer = setTimeout(clearKeyFollowupSuppressor, 80);
  window.addEventListener("contextmenu", onFollowupContextMenu, true);
  window.addEventListener("pointerdown", onPointerDown, true);
  suppressKeyFollowupCleanup = () => {
    clearTimeout(timer);
    window.removeEventListener("contextmenu", onFollowupContextMenu, true);
    window.removeEventListener("pointerdown", onPointerDown, true);
  };
}

export function wasContextMenuKeyJustHandled(windowMs = 60): boolean {
  if (lastContextMenuKeyAt === 0) return false;
  const now = typeof performance !== "undefined" ? performance.now() : Date.now();
  return now - lastContextMenuKeyAt >= 0 && now - lastContextMenuKeyAt <= windowMs;
}

/**
 * Shared keyboard trigger for `ContextMenu` key and `Shift+F10` so every row/tab/card opens its
 * context menu beside the focused element without duplicating coordinate math.
 */
export function isContextMenuKeyEvent(
  event: Pick<KeyboardEvent, "key" | "shiftKey"> &
    Partial<Pick<KeyboardEvent, "ctrlKey" | "altKey" | "metaKey" | "isComposing">>,
): boolean {
  if (event.ctrlKey || event.altKey || event.metaKey || event.isComposing) return false;
  return event.key === "ContextMenu" || (event.shiftKey && event.key === "F10");
}

export function anchorPointForElement(element: HTMLElement): NativeMenuPoint {
  const rect = element.getBoundingClientRect();
  return {
    x: rect.left + Math.min(24, rect.width / 2),
    y: rect.bottom,
  };
}

export function handleContextMenuKeyDown(
  event: ReactKeyboardEvent<HTMLElement>,
  onOpen: (position: NativeMenuPoint) => void,
): boolean {
  if (!isContextMenuKeyEvent(event.nativeEvent)) return false;
  event.preventDefault();
  event.stopPropagation();
  markContextMenuKeyHandled();
  onOpen(anchorPointForElement(event.currentTarget));
  return true;
}
