import { RD_TOOLBAR_POSITION_STORAGE_KEY } from "./storageKeys";

/** Top-left of the session controls as fractions (0..1) of the free space in the pane. */
export type RdToolbarPosition = { x: number; y: number };

/** Movement (px) a press must exceed before it becomes a drag rather than a click. */
export const RD_TOOLBAR_DRAG_THRESHOLD_PX = 4;

function clampUnit(value: number): number {
  return Math.min(1, Math.max(0, value));
}

/** Reads the saved position; anything missing or malformed means the default top-centre spot. */
export function readRdToolbarPosition(): RdToolbarPosition | null {
  try {
    const raw = window.localStorage?.getItem(RD_TOOLBAR_POSITION_STORAGE_KEY);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return null;
    const { x, y } = parsed as Record<string, unknown>;
    if (typeof x !== "number" || typeof y !== "number" || !Number.isFinite(x) || !Number.isFinite(y)) return null;
    return { x: clampUnit(x), y: clampUnit(y) };
  } catch {
    return null;
  }
}

/** Saves (or, with `null`, forgets) the position; denied storage keeps it for this session only. */
export function writeRdToolbarPosition(position: RdToolbarPosition | null): void {
  try {
    if (position) window.localStorage?.setItem(RD_TOOLBAR_POSITION_STORAGE_KEY, JSON.stringify(position));
    else window.localStorage?.removeItem(RD_TOOLBAR_POSITION_STORAGE_KEY);
  } catch {
    // Quota or disabled storage.
  }
}

/**
 * Converts a dragged top-left offset (px, relative to the pane) to fractions of the space the
 * controls can occupy, so the spot survives pane resizes and the bar never leaves the pane.
 */
export function toolbarPositionFromOffset(
  left: number,
  top: number,
  pane: { width: number; height: number },
  bar: { width: number; height: number },
): RdToolbarPosition {
  const freeX = Math.max(0, pane.width - bar.width);
  const freeY = Math.max(0, pane.height - bar.height);
  return {
    x: freeX === 0 ? 0 : clampUnit(left / freeX),
    y: freeY === 0 ? 0 : clampUnit(top / freeY),
  };
}

/** Pixel top-left for a stored position inside the current pane. */
export function toolbarOffsetFromPosition(
  position: RdToolbarPosition,
  pane: { width: number; height: number },
  bar: { width: number; height: number },
): { left: number; top: number } {
  return {
    left: Math.round(position.x * Math.max(0, pane.width - bar.width)),
    top: Math.round(position.y * Math.max(0, pane.height - bar.height)),
  };
}

/**
 * Whether a press on `target` may start a drag: never from a control the user means to use,
 * except one marked `data-rd-drag-handle` (the collapsed pill, which is a button but also the grip).
 */
export function isToolbarDragHandle(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  const control = target.closest("button, a, input, select, textarea, label, [role='menu'], [role='menuitem'], [role='slider'], [role='switch'], [contenteditable='true'], [data-rd-no-drag]");
  return control === null || control.hasAttribute("data-rd-drag-handle");
}

/** Opening direction for a toolbar popover/menu relative to its trigger within the pane. */
export type RdToolbarMenuPlacement = { vertical: "down" | "up"; horizontal: "left" | "right" };

/** Computes vertical and horizontal menu placement from the trigger midpoint inside the pane. */
export function computeToolbarMenuPlacement(
  triggerRect: { left: number; top: number; right: number; bottom: number },
  paneRect: { left: number; top: number; width: number; height: number },
): RdToolbarMenuPlacement {
  if (paneRect.width <= 0 || paneRect.height <= 0) {
    return { vertical: "down", horizontal: "right" };
  }
  const centerY = (triggerRect.top + triggerRect.bottom) / 2 - paneRect.top;
  const centerX = (triggerRect.left + triggerRect.right) / 2 - paneRect.left;
  return {
    vertical: centerY > paneRect.height / 2 ? "up" : "down",
    horizontal: centerX < paneRect.width / 2 ? "left" : "right",
  };
}
