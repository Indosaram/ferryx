import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useGraceAction } from "./controls";

let visibility: DocumentVisibilityState = "visible";

/** Flips the page's visibility the way a minimize or restore does, then announces it. */
function setVisibility(state: DocumentVisibilityState) {
  visibility = state;
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => visibility });
  Object.defineProperty(document, "hidden", { configurable: true, get: () => visibility === "hidden" });
  document.dispatchEvent(new Event("visibilitychange"));
}

function resetVisibility() {
  visibility = "visible";
  Reflect.deleteProperty(document, "visibilityState");
  Reflect.deleteProperty(document, "hidden");
}

/** Records `visibilitychange` listeners so a test can prove unmount removed every one it added. */
function trackVisibilityListeners() {
  const add = vi.spyOn(document, "addEventListener");
  const remove = vi.spyOn(document, "removeEventListener");
  const listeners = (calls: ReadonlyArray<readonly unknown[]>) =>
    calls.filter(([type]) => type === "visibilitychange").map(([, listener]) => listener);
  return {
    added: () => listeners(add.mock.calls).length,
    live: () => {
      const removed = new Set(listeners(remove.mock.calls));
      return listeners(add.mock.calls).filter((listener) => !removed.has(listener));
    },
  };
}

const T0 = Date.UTC(2026, 11, 20, 12, 0, 0);
const GRACE_MS = 10_000;

afterEach(() => {
  cleanup();
  resetVisibility();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function GraceHarness({ run, onRender }: { run: (value: string) => void; onRender: () => void }) {
  const grace = useGraceAction<string>(GRACE_MS);
  onRender();
  return (
    <>
      <span data-testid="seconds-left">{grace.secondsLeft}</span>
      <span data-testid="queued">{grace.queued ?? ""}</span>
      <button type="button" onClick={() => grace.queue("answer", run)}>queue</button>
    </>
  );
}

function mountGrace() {
  const run = vi.fn();
  const onRender = vi.fn();
  const view = render(<GraceHarness run={run} onRender={onRender} />);
  const secondsLeft = () => screen.getByTestId("seconds-left").textContent;
  return { run, onRender, secondsLeft, ...view };
}

describe("useGraceAction while the window is hidden", () => {
  it("still runs the held call on its deadline while hidden, with no countdown repaints", () => {
    vi.useFakeTimers();
    vi.setSystemTime(T0);
    const { run, onRender, secondsLeft } = mountGrace();
    fireEvent.click(screen.getByRole("button", { name: "queue" }));
    expect(secondsLeft()).toBe("10");
    act(() => vi.advanceTimersByTime(1_000));
    expect(secondsLeft()).toBe("9");

    act(() => setVisibility("hidden"));
    expect(document.hidden).toBe(true);
    // Only the deadline timer is left; the 250 ms repaint is gone.
    expect(vi.getTimerCount()).toBe(1);
    onRender.mockClear();
    act(() => vi.advanceTimersByTime(GRACE_MS - 1_000 - 1));
    expect(onRender).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();

    act(() => vi.advanceTimersByTime(1));
    expect(run).toHaveBeenCalledTimes(1);
    expect(run).toHaveBeenCalledWith("answer");
    expect(screen.getByTestId("queued").textContent).toBe("");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("catches the countdown up at once on reveal and resumes its cadence", () => {
    vi.useFakeTimers();
    vi.setSystemTime(T0);
    act(() => setVisibility("hidden"));
    const { run, secondsLeft } = mountGrace();
    fireEvent.click(screen.getByRole("button", { name: "queue" }));
    expect(vi.getTimerCount()).toBe(1);
    act(() => vi.advanceTimersByTime(4_000));
    expect(secondsLeft()).toBe("10");

    act(() => setVisibility("visible"));
    expect(secondsLeft()).toBe("6");
    expect(vi.getTimerCount()).toBe(2);
    act(() => vi.advanceTimersByTime(1_000));
    expect(secondsLeft()).toBe("5");
    act(() => vi.advanceTimersByTime(5_000));
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("removes its timers and visibility listener on unmount", () => {
    vi.useFakeTimers();
    vi.setSystemTime(T0);
    const listeners = trackVisibilityListeners();
    const { run, onRender, unmount } = mountGrace();
    fireEvent.click(screen.getByRole("button", { name: "queue" }));
    expect(listeners.added()).toBeGreaterThan(0);
    expect(vi.getTimerCount()).toBe(2);

    unmount();
    expect(listeners.live()).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
    onRender.mockClear();
    act(() => setVisibility("hidden"));
    act(() => setVisibility("visible"));
    act(() => vi.advanceTimersByTime(60_000));
    expect(onRender).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
  });
});
