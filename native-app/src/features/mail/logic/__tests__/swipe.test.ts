import {
  POST_SWIPE_CLICK_SUPPRESS_MS,
  SWIPE_MAX_OFFSET_PX,
  createSwipeController,
} from "../swipe";
import { createFakeClock } from "./fakeClock";

describe("swipeController", () => {
  test("ignores mouse pointers", () => {
    const clock = createFakeClock(1000);
    const ctrl = createSwipeController({ hasLeftAction: true, hasRightAction: true }, clock);

    ctrl.onPointerDown({ pointerId: 1, pointerType: "mouse", x: 100, y: 100 });
    ctrl.onPointerMove({ pointerId: 1, x: 0, y: 100 });
    expect(ctrl.getState().phase).toBe("idle");
    expect(ctrl.onPointerUp({ pointerId: 1 })).toBeNull();
  });

  test("vertical drag cancels swipe before horizontal activation", () => {
    const clock = createFakeClock(1000);
    const ctrl = createSwipeController({ hasLeftAction: true, hasRightAction: true }, clock);

    ctrl.onPointerDown({ pointerId: 1, pointerType: "touch", x: 100, y: 100 });
    ctrl.onPointerMove({ pointerId: 1, x: 102, y: 112 });
    expect(ctrl.getState().phase).toBe("cancelled");

    ctrl.onPointerMove({ pointerId: 1, x: 0, y: 112 });
    expect(ctrl.getState().offset).toBe(0);
    expect(ctrl.onPointerUp({ pointerId: 1 })).toBeNull();
  });

  test("commits left swipe past 80px, clamps at 160px, and suppresses click for 250ms", () => {
    const clock = createFakeClock(1000);
    const ctrl = createSwipeController(
      { hasLeftAction: true, hasRightAction: false, leftAction: "delete" },
      clock,
    );

    ctrl.onPointerDown({ pointerId: 1, pointerType: "touch", x: 200, y: 50 });
    ctrl.onPointerMove({ pointerId: 1, x: 0, y: 50 });
    expect(ctrl.getState().offset).toBe(-SWIPE_MAX_OFFSET_PX);
    expect(ctrl.getState().feedback.action).toBe("delete");
    expect(ctrl.getState().feedback.pastThreshold).toBe(true);

    const committed = ctrl.onPointerUp({ pointerId: 1 });
    expect(committed).toBe("left");
    expect(ctrl.getState().offset).toBe(0);
    expect(ctrl.shouldSuppressClick()).toBe(true);

    clock.advanceBy(POST_SWIPE_CLICK_SUPPRESS_MS - 1);
    expect(ctrl.shouldSuppressClick()).toBe(true);

    clock.advanceBy(1);
    expect(ctrl.shouldSuppressClick()).toBe(false);
  });

  test("reversing into a disabled direction clamps offset to 0 instead of sticking", () => {
    const clock = createFakeClock(1000);
    const ctrl = createSwipeController({ hasLeftAction: true, hasRightAction: false }, clock);

    ctrl.onPointerDown({ pointerId: 1, pointerType: "touch", x: 100, y: 50 });
    ctrl.onPointerMove({ pointerId: 1, x: 50, y: 50 });
    expect(ctrl.getState().offset).toBe(-50);

    ctrl.onPointerMove({ pointerId: 1, x: 140, y: 50 });
    expect(ctrl.getState().offset).toBe(0);
  });

  test("onPointerCancel never fires a swipe action and dispose clears pending timer", () => {
    const clock = createFakeClock(1000);
    const ctrl = createSwipeController({ hasLeftAction: true, hasRightAction: true }, clock);

    ctrl.onPointerDown({ pointerId: 1, pointerType: "touch", x: 200, y: 50 });
    ctrl.onPointerMove({ pointerId: 1, x: 80, y: 50 });
    ctrl.onPointerCancel({ pointerId: 1 });

    expect(ctrl.getState().phase).toBe("idle");
    expect(ctrl.getState().offset).toBe(0);
    expect(clock.pendingCount()).toBe(1);

    ctrl.dispose();
    expect(clock.pendingCount()).toBe(0);
  });
});
