import { createElement, type ReactNode } from "react";
import { renderHook, act } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { MailPaneVisibleContext } from "../../pane_scope";
import { useBackDismiss } from "../useBackDismiss";

function popTo(state: unknown) {
  window.history.replaceState(state, "");
  window.dispatchEvent(new PopStateEvent("popstate", { state }));
}

describe("useBackDismiss", () => {
  const mockGo = () => vi.spyOn(window.history, "go").mockImplementation(() => {});

  beforeEach(() => {
    window.history.replaceState(null, "");
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("closes only the topmost open layer on back", () => {
    const goSpy = mockGo();
    const dismissMessage = vi.fn();
    const dismissDrawer = vi.fn();
    const message = renderHook(({ open }) => useBackDismiss(open, dismissMessage, true), { initialProps: { open: true } });
    const messageState = window.history.state;
    const drawer = renderHook(({ open }) => useBackDismiss(open, dismissDrawer, true), { initialProps: { open: true } });
    expect(window.history.state).toMatchObject({ mailLayer: true });

    act(() => popTo(messageState));

    expect(dismissDrawer).toHaveBeenCalledTimes(1);
    expect(dismissMessage).not.toHaveBeenCalled();
    // The drawer closing in response must not pop history a second time.
    drawer.rerender({ open: false });
    expect(goSpy).not.toHaveBeenCalled();

    act(() => popTo(null));
    expect(dismissMessage).toHaveBeenCalledTimes(1);
    message.rerender({ open: false });
    expect(goSpy).not.toHaveBeenCalled();
  });

  it("pops its own entry once, without dismissing, when closed another way", () => {
    const onDismiss = vi.fn();
    const goSpy = mockGo();
    const { rerender } = renderHook(({ open }) => useBackDismiss(open, onDismiss, true), { initialProps: { open: false } });
    rerender({ open: true });
    rerender({ open: false });

    expect(goSpy).toHaveBeenCalledTimes(1);
    expect(goSpy).toHaveBeenCalledWith(-1);
    // The pop it started lands.
    act(() => popTo(null));
    expect(onDismiss).not.toHaveBeenCalled();
  });

  it("writes a layer opened while its own pop is in flight only after that pop lands", () => {
    const goSpy = mockGo();
    const pushSpy = vi.spyOn(window.history, "pushState");
    const dismissMessage = vi.fn();
    const dismissDrawer = vi.fn();
    const message = renderHook(({ open }) => useBackDismiss(open, dismissMessage, true), { initialProps: { open: true } });
    message.rerender({ open: false });
    const drawer = renderHook(({ open }) => useBackDismiss(open, dismissDrawer, true), { initialProps: { open: true } });
    expect(goSpy).toHaveBeenCalledWith(-1);
    expect(pushSpy).toHaveBeenCalledTimes(1);

    act(() => popTo(null));
    expect(dismissDrawer).not.toHaveBeenCalled();
    expect(pushSpy).toHaveBeenCalledTimes(2);
    expect(window.history.state).toMatchObject({ mailLayer: true });

    act(() => popTo(null));
    expect(dismissDrawer).toHaveBeenCalledTimes(1);
    expect(dismissMessage).not.toHaveBeenCalled();
    drawer.rerender({ open: false });
    expect(goSpy).toHaveBeenCalledTimes(1);
  });

  it("lets go of its entry without moving history when the mail pane is hidden", () => {
    const goSpy = mockGo();
    const onDismiss = vi.fn();
    let visible = true;
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(MailPaneVisibleContext.Provider, { value: visible }, children);
    const { rerender } = renderHook(() => useBackDismiss(true, onDismiss, true), { wrapper });
    expect(window.history.state).toMatchObject({ mailLayer: true });

    visible = false;
    rerender();
    expect(goSpy).not.toHaveBeenCalled();
    expect(window.history.state).not.toHaveProperty("mailLayerId");

    act(() => popTo(null));
    expect(onDismiss).not.toHaveBeenCalled();
  });

  it("adds no history entry when disabled", () => {
    const pushSpy = vi.spyOn(window.history, "pushState");
    renderHook(() => useBackDismiss(true, vi.fn(), false));
    expect(pushSpy).not.toHaveBeenCalled();
  });
});
