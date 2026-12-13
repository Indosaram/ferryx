/**
 * Press-and-drag "scrub" selection for sidebar rows, with edge auto-scroll.
 *
 * Framework-agnostic: the caller supplies hit-testing and selection. Scrub never competes
 * with dnd-kit: touch and non-primary presses are ignored, a press on a drag handle never
 * starts a sweep, and any active dnd-kit drag aborts the scrub at once.
 */

export type SidebarScrubClock = {
  now: () => number;
  requestFrame: (callback: (time: number) => void) => number;
  cancelFrame: (handle: number) => void;
};

/**
 * Handed to `onSelectRow`. Every selection gets a strictly increasing token; work started for
 * a row (such as a workspace refresh) must check `isCurrent()` before applying its result so a
 * slow refresh for an earlier row can never overwrite a later one.
 */
export type SidebarScrubSelection = { readonly token: number; readonly isCurrent: () => boolean };

export type SidebarScrubOptions = {
  container: HTMLElement;
  getRowIdAtPoint: (clientX: number, clientY: number) => string | null;
  onSelectRow: (rowId: string, selection: SidebarScrubSelection) => void;
  isDndDragging: () => boolean;
  edgeZonePx?: number;
  maxScrollPxPerFrame?: number;
  /** How long a press must be held before a sweep across rows becomes a scrub. */
  activationHoldMs?: number;
  /** Presses inside this selector belong to dnd-kit and never start a sweep. */
  dndHandleSelector?: string;
  /** Presses inside this selector (or with Alt held) start scrubbing immediately. */
  railSelector?: string;
  clock?: SidebarScrubClock;
};

export type SidebarScrubController = {
  isScrubbing: () => boolean;
  destroy: () => void;
};

type Press = {
  pointerId: number;
  startRowId: string;
  startedAt: number;
  handleCaptured: boolean;
};

function defaultClock(): SidebarScrubClock {
  return {
    now: () => performance.now(),
    requestFrame: (callback) => requestAnimationFrame(callback),
    cancelFrame: (handle) => cancelAnimationFrame(handle),
  };
}

export function createSidebarScrubController({
  container,
  getRowIdAtPoint,
  onSelectRow,
  isDndDragging,
  edgeZonePx = 36,
  maxScrollPxPerFrame = 14,
  activationHoldMs = 120,
  dndHandleSelector = "[data-dnd-handle]",
  railSelector = "[data-sidebar-scrub-rail]",
  clock = defaultClock(),
}: SidebarScrubOptions): SidebarScrubController {
  const view = container.ownerDocument.defaultView ?? window;
  let press: Press | null = null;
  let scrubbing = false;
  let sequence = 0;
  let selectedRowId: string | null = null;
  let lastX = 0;
  let lastY = 0;
  let velocity = 0;
  let frame: number | null = null;

  const stopAutoScroll = () => {
    velocity = 0;
    if (frame !== null) clock.cancelFrame(frame);
    frame = null;
  };

  const end = () => {
    stopAutoScroll();
    press = null;
    scrubbing = false;
    selectedRowId = null;
    view.removeEventListener("pointermove", handleMove, true);
    view.removeEventListener("pointerup", end, true);
    view.removeEventListener("pointercancel", end, true);
    view.removeEventListener("blur", end);
  };

  const selectAt = (clientX: number, clientY: number) => {
    const rowId = getRowIdAtPoint(clientX, clientY);
    if (!rowId || rowId === selectedRowId) return;
    selectedRowId = rowId;
    sequence += 1;
    const token = sequence;
    onSelectRow(rowId, { token, isCurrent: () => token === sequence });
  };

  const step = () => {
    frame = null;
    if (!scrubbing || velocity === 0) return;
    if (isDndDragging()) {
      end();
      return;
    }
    container.scrollTop += velocity;
    selectAt(lastX, lastY);
    frame = clock.requestFrame(step);
  };

  const updateAutoScroll = () => {
    const rect = container.getBoundingClientRect();
    const zone = Math.min(edgeZonePx, rect.height / 2);
    const speed = (depth: number) => Math.max(1, Math.round(maxScrollPxPerFrame * Math.min(1, depth / zone)));
    if (lastY < rect.top + zone) velocity = -speed(rect.top + zone - lastY);
    else if (lastY > rect.bottom - zone) velocity = speed(lastY - (rect.bottom - zone));
    else velocity = 0;
    if (velocity === 0) stopAutoScroll();
    else if (frame === null) frame = clock.requestFrame(step);
  };

  const activate = () => {
    scrubbing = true;
    selectAt(lastX, lastY);
    updateAutoScroll();
  };

  function handleMove(event: PointerEvent) {
    if (!press || event.pointerId !== press.pointerId) return;
    if (isDndDragging()) {
      end();
      return;
    }
    lastX = event.clientX;
    lastY = event.clientY;
    if (!scrubbing) {
      if (press.handleCaptured || clock.now() - press.startedAt < activationHoldMs) return;
      const rowId = getRowIdAtPoint(lastX, lastY);
      if (!rowId || rowId === press.startRowId) return;
      activate();
    } else {
      selectAt(lastX, lastY);
      updateAutoScroll();
    }
    event.preventDefault();
  }

  const handleDown = (event: PointerEvent) => {
    if (event.pointerType === "touch" || event.button !== 0 || isDndDragging()) return;
    end();
    const startRowId = getRowIdAtPoint(event.clientX, event.clientY);
    if (!startRowId) return;
    const target = event.target instanceof Element ? event.target : null;
    press = {
      pointerId: event.pointerId,
      startRowId,
      startedAt: clock.now(),
      handleCaptured: Boolean(target?.closest(dndHandleSelector)),
    };
    lastX = event.clientX;
    lastY = event.clientY;
    view.addEventListener("pointermove", handleMove, true);
    view.addEventListener("pointerup", end, true);
    view.addEventListener("pointercancel", end, true);
    view.addEventListener("blur", end);
    if (event.altKey || target?.closest(railSelector)) {
      activate();
      event.preventDefault();
    }
  };

  container.addEventListener("pointerdown", handleDown);
  return {
    isScrubbing: () => scrubbing,
    destroy: () => {
      end();
      container.removeEventListener("pointerdown", handleDown);
    },
  };
}
