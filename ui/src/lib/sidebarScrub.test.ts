import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createSidebarScrubController, type SidebarScrubController, type SidebarScrubSelection } from "./sidebarScrub";

const ROW_HEIGHT = 20;
const VIEW_HEIGHT = 200;

let now = 0;
let nextFrame = 1;
let frames = new Map<number, (time: number) => void>();
const clock = {
  now: () => now,
  requestFrame: (callback: (time: number) => void) => {
    const handle = nextFrame++;
    frames.set(handle, callback);
    return handle;
  },
  cancelFrame: (handle: number) => {
    frames.delete(handle);
  },
};

function runFrame() {
  const pending = [...frames.entries()];
  frames = new Map();
  for (const [, callback] of pending) callback(now);
}

type PointerInit = { y: number; pointerType?: string; button?: number; altKey?: boolean; pointerId?: number };
function pointer(type: string, { y, pointerType = "mouse", button = 0, altKey = false, pointerId = 1 }: PointerInit) {
  const event = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: 10, clientY: y, button, altKey });
  Object.defineProperties(event, { pointerType: { value: pointerType }, pointerId: { value: pointerId } });
  return event;
}

let container: HTMLDivElement;
let row: HTMLDivElement;
let handle: HTMLSpanElement;
let scrollTop = 0;
let dragging = false;
let selections: Array<{ rowId: string; selection: SidebarScrubSelection }> = [];
let controller: SidebarScrubController;

beforeEach(() => {
  now = 0;
  nextFrame = 1;
  frames = new Map();
  scrollTop = 0;
  dragging = false;
  selections = [];
  container = document.createElement("div");
  row = document.createElement("div");
  handle = document.createElement("span");
  handle.setAttribute("data-dnd-handle", "");
  row.append(handle);
  container.append(row);
  document.body.append(container);
  Object.defineProperty(container, "scrollTop", { configurable: true, get: () => scrollTop, set: (value: number) => { scrollTop = value; } });
  vi.spyOn(container, "getBoundingClientRect").mockReturnValue(
    { x: 0, y: 0, left: 0, top: 0, right: 240, bottom: VIEW_HEIGHT, width: 240, height: VIEW_HEIGHT, toJSON: () => ({}) } as DOMRect,
  );
  controller = createSidebarScrubController({
    container,
    getRowIdAtPoint: (_x, y) => (y >= 0 && y < VIEW_HEIGHT ? `row-${Math.floor((y + scrollTop) / ROW_HEIGHT)}` : null),
    onSelectRow: (rowId, selection) => selections.push({ rowId, selection }),
    isDndDragging: () => dragging,
    clock,
  });
});

afterEach(() => {
  controller.destroy();
  container.remove();
  vi.restoreAllMocks();
});

const selected = () => selections.map((entry) => entry.rowId);

describe("createSidebarScrubController", () => {
  it("ignores touch and non-primary presses", () => {
    row.dispatchEvent(pointer("pointerdown", { y: 10, pointerType: "touch", altKey: true }));
    now = 500;
    window.dispatchEvent(pointer("pointermove", { y: 50, pointerType: "touch" }));
    row.dispatchEvent(pointer("pointerdown", { y: 10, button: 2, altKey: true }));
    window.dispatchEvent(pointer("pointermove", { y: 70 }));
    expect(controller.isScrubbing()).toBe(false);
    expect(selections).toEqual([]);
  });

  it("starts a sweep only after the hold time and a row boundary crossing", () => {
    row.dispatchEvent(pointer("pointerdown", { y: 10 }));
    now = 50;
    window.dispatchEvent(pointer("pointermove", { y: 30 }));
    expect(controller.isScrubbing()).toBe(false);
    now = 130;
    window.dispatchEvent(pointer("pointermove", { y: 15 }));
    expect(controller.isScrubbing()).toBe(false);
    window.dispatchEvent(pointer("pointermove", { y: 35 }));
    expect(controller.isScrubbing()).toBe(true);
    window.dispatchEvent(pointer("pointermove", { y: 38 }));
    window.dispatchEvent(pointer("pointermove", { y: 55 }));
    expect(selected()).toEqual(["row-1", "row-2"]);
    window.dispatchEvent(pointer("pointerup", { y: 55 }));
    expect(controller.isScrubbing()).toBe(false);
  });

  it("never sweeps from a dnd-kit handle press but still honors an Alt press", () => {
    handle.dispatchEvent(pointer("pointerdown", { y: 10 }));
    now = 500;
    window.dispatchEvent(pointer("pointermove", { y: 70 }));
    expect(controller.isScrubbing()).toBe(false);
    window.dispatchEvent(pointer("pointerup", { y: 70 }));

    handle.dispatchEvent(pointer("pointerdown", { y: 10, altKey: true }));
    expect(controller.isScrubbing()).toBe(true);
    expect(selected()).toEqual(["row-0"]);
  });

  it("aborts immediately when a dnd-kit drag becomes active", () => {
    row.dispatchEvent(pointer("pointerdown", { y: 10, altKey: true }));
    expect(controller.isScrubbing()).toBe(true);
    dragging = true;
    window.dispatchEvent(pointer("pointermove", { y: 50 }));
    expect(controller.isScrubbing()).toBe(false);
    dragging = false;
    window.dispatchEvent(pointer("pointermove", { y: 90 }));
    expect(selected()).toEqual(["row-0"]);

    dragging = true;
    row.dispatchEvent(pointer("pointerdown", { y: 10, altKey: true }));
    expect(controller.isScrubbing()).toBe(false);
  });

  it("marks earlier selections stale so out-of-order refreshes are dropped", () => {
    row.dispatchEvent(pointer("pointerdown", { y: 10, altKey: true }));
    window.dispatchEvent(pointer("pointermove", { y: 30 }));
    window.dispatchEvent(pointer("pointermove", { y: 50 }));
    const tokens = selections.map((entry) => entry.selection.token);
    expect(tokens).toEqual([1, 2, 3]);
    const applied: string[] = [];
    for (const { rowId, selection } of [...selections].reverse()) if (selection.isCurrent()) applied.push(rowId);
    expect(applied).toEqual(["row-2"]);
    window.dispatchEvent(pointer("pointerup", { y: 50 }));
    expect(selections[2].selection.isCurrent()).toBe(true);
  });

  it("auto-scrolls near the edges only while scrubbing and stops on leave, release and blur", () => {
    row.dispatchEvent(pointer("pointerdown", { y: 100, altKey: true }));
    expect(frames.size).toBe(0);
    window.dispatchEvent(pointer("pointermove", { y: 195 }));
    expect(frames.size).toBe(1);
    runFrame();
    expect(scrollTop).toBe(12);
    expect(selected()[selected().length - 1]).toBe("row-10");
    runFrame();
    expect(scrollTop).toBe(24);
    window.dispatchEvent(pointer("pointermove", { y: 100 }));
    expect(frames.size).toBe(0);

    window.dispatchEvent(pointer("pointermove", { y: 2 }));
    runFrame();
    expect(scrollTop).toBe(11);
    window.dispatchEvent(pointer("pointerup", { y: 2 }));
    expect(frames.size).toBe(0);

    row.dispatchEvent(pointer("pointerdown", { y: 199, altKey: true }));
    expect(frames.size).toBe(1);
    window.dispatchEvent(new Event("blur"));
    expect(frames.size).toBe(0);
    expect(controller.isScrubbing()).toBe(false);

    row.dispatchEvent(pointer("pointerdown", { y: 199, altKey: true }));
    controller.destroy();
    expect(frames.size).toBe(0);
  });
});
