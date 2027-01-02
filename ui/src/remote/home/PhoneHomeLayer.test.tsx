import { act, cleanup, render } from "@testing-library/react";
import { createRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { PhoneHomeLayer } from "./PhoneHomeLayer";
import { useEdgeSwipeBack, type EdgeSwipeUnderlay } from "./useEdgeSwipeBack";

afterEach(cleanup);

describe("PhoneHomeLayer", () => {
  it("stays mounted under a session, ignores updates while hidden and catches up when revealed", () => {
    const ref = createRef<EdgeSwipeUnderlay>();
    const layer = (covered: boolean, text: string) => (
      <PhoneHomeLayer ref={ref} covered={covered}><p data-testid="content">{text}</p></PhoneHomeLayer>
    );
    const { getByTestId, rerender } = render(layer(false, "one"));
    const node = getByTestId("content");
    rerender(layer(true, "covered"));
    rerender(layer(true, "later"));
    expect(getByTestId("content")).toBe(node);
    expect(node).toHaveTextContent("covered");
    expect(node).not.toBeVisible();
    act(() => ref.current!.reveal());
    expect(node).toHaveTextContent("later");
    expect(node).toBeVisible();
    act(() => ref.current!.conceal());
    expect(node).not.toBeVisible();
    rerender(layer(false, "home"));
    expect(node).toBeVisible();
    // The next session covers it again even though the last one was swiped away.
    rerender(layer(true, "covered"));
    expect(node).not.toBeVisible();
  });

  it("is uncovered by an edge swipe and covered again when the swipe is given up", () => {
    const onBack = vi.fn();
    const homeRef = createRef<EdgeSwipeUnderlay>();
    function Stack() {
      const session = useEdgeSwipeBack({ enabled: true, onBack, underlayRef: homeRef });
      return (
        <>
          <PhoneHomeLayer ref={homeRef} covered><p data-testid="content">home</p></PhoneHomeLayer>
          <div ref={session} data-testid="session" />
        </>
      );
    }
    const { getByTestId } = render(<Stack />);
    const session = getByTestId("session");
    const pointer = (type: string, clientX: number) => {
      const event = new PointerEvent(type, { bubbles: true, cancelable: true, clientX, clientY: 200, button: 0 });
      Object.defineProperty(event, "pointerId", { value: 1 });
      Object.defineProperty(event, "pointerType", { value: "mouse" });
      act(() => { session.dispatchEvent(event); });
    };
    pointer("pointerdown", 10);
    pointer("pointermove", 60);
    expect(getByTestId("content")).toBeVisible();
    pointer("pointercancel", 60);
    expect(getByTestId("content")).not.toBeVisible();
    expect(getByTestId("phone-home-layer").style.transform).toBe("");
    expect(session.style.transform).toBe("");
    expect(onBack).not.toHaveBeenCalled();
  });
});
