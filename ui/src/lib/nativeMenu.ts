import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { currentWindowLabel } from "./windowIdentity";

function resolveCurrentWindowLabel(): string {
  try {
    const label = getCurrentWindow().label;
    if (typeof label === "string" && label.length > 0) return label;
  } catch {
    // Non-Tauri runtimes or unit tests without a mocked window bridge fall back to URL identity.
  }
  return currentWindowLabel();
}

export type NativeMenuPoint = { x: number; y: number };

export type NativeMenuItemSpec = {
  id: string;
  label: string;
  enabled?: boolean;
  checked?: boolean;
  icon?: string;
  shortcut?: string;
  destructive?: boolean;
};

export type NativeMenuEntry =
  | ({ kind: "item" } & NativeMenuItemSpec)
  | { kind: "separator" }
  | { kind: "submenu"; label: string; items: NativeMenuEntry[] };

export type NativeMenuCommand =
  | "cmd_native_popup_menu"
  | "cmd_native_terminal_context_menu"
  | "cmd_native_tab_context_menu"
  | "cmd_native_new_tab_menu"
  | "cmd_native_sidebar_context_menu";

/**
 * Strips leading/trailing separators, collapses consecutive separators, and drops empty submenus
 * without mutating the input array.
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

const MENU_ACTION_EVENT = "ferryx://menu-action";

export async function openNativePopupMenu(
  command: NativeMenuCommand,
  items: NativeMenuEntry[],
  position: NativeMenuPoint,
  onAction: (id: string) => void,
  signal?: AbortSignal,
  onDismiss?: () => void,
): Promise<UnlistenFn> {
  if (!isTauri() || signal?.aborted) {
    onDismiss?.();
    return () => undefined;
  }

  const normalized = normalizeMenuEntries(items);
  if (normalized.length === 0) {
    onDismiss?.();
    return () => undefined;
  }

  // The backend round-trips opaque item IDs, including submenu children.
  const popupId = crypto.randomUUID();
  const actionIds = new Map<string, string>();
  const correlate = (entries: NativeMenuEntry[]): NativeMenuEntry[] => entries.map((entry) => {
    if (entry.kind === "submenu") return { ...entry, items: correlate(entry.items) };
    if (entry.kind !== "item") return entry;
    const id = `${popupId}:${actionIds.size}`;
    actionIds.set(id, entry.id);
    const { destructive: _destructive, ...wireSpec } = entry;
    return { ...wireSpec, id };
  });
  const popupItems = correlate(normalized);
  let cleanedUp = false;
  let acted = false;
  let dismissed = false;
  let unlistenFn: UnlistenFn | null = null;
  let dismissTimer: ReturnType<typeof setTimeout> | null = null;

  const notifyDismiss = () => {
    if (acted || dismissed) return;
    dismissed = true;
    onDismiss?.();
  };

  const cleanup = () => {
    if (cleanedUp) return;
    cleanedUp = true;
    signal?.removeEventListener("abort", onAbort);
    if (dismissTimer !== null) {
      clearTimeout(dismissTimer);
      dismissTimer = null;
    }
    if (unlistenFn) {
      unlistenFn();
      unlistenFn = null;
    }
  };

  const onAbort = () => {
    cleanup();
    notifyDismiss();
  };

  signal?.addEventListener("abort", onAbort, { once: true });
  try {
    // The backend routes the menu action to the window that opened the menu (emit_to).
    const unlisten = await listen<{ id: string }>(MENU_ACTION_EVENT, (event) => {
      if (cleanedUp) return;
      const id = actionIds.get(event.payload.id);
      if (id === undefined) return;
      // Revoke ownership before user code can throw, reopen, or dispatch again.
      acted = true;
      cleanup();
      onAction(id);
    }, { target: resolveCurrentWindowLabel() });

    if (cleanedUp) {
      unlisten();
      return onAbort;
    }
    unlistenFn = unlisten;
    await invoke(command, { items: popupItems, position });
    // Once invoke resolves, the OS native popup has closed (either via selection or dismissal).
    // Allow a short window for any queued action event to dispatch, then automatically tear down.
    if (!cleanedUp) {
      dismissTimer = setTimeout(() => {
        cleanup();
        notifyDismiss();
      }, 200);
    }
  } catch (error) {
    cleanup();
    notifyDismiss();
    throw error;
  }

  return onAbort;
}
