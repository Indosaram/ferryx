import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { muteSessionPush, type PushRequest } from "../lib/pushSubscription";
import { PANEL_PRESENCE_HEARTBEAT_MS, readScreenCaptured, reportPanelVisible, SCREEN_CAPTURE_EVENT, SCREEN_CAPTURED_COMMAND, usePanelPresence } from "./panelPresence";

function sent(request: ReturnType<typeof vi.fn>): Array<{ visible: boolean; screenCaptured?: boolean; privacySilence?: boolean }> {
  return request.mock.calls.map(([, init]) => JSON.parse(String((init as RequestInit).body)));
}

async function flushMicrotasks() {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
}

function bodies(request: ReturnType<typeof vi.fn>): boolean[] {
  return request.mock.calls.map(([, init]) => JSON.parse(String((init as RequestInit).body)).visible);
}

function setVisibility(state: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", { configurable: true, value: state });
  document.dispatchEvent(new Event("visibilitychange"));
}

describe("panel presence", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
  });
  afterEach(() => {
    vi.useRealTimers();
    Reflect.deleteProperty(document, "visibilityState");
  });

  it("reports shown at once, heartbeats well inside the gateway's 120 s memory, and hidden on unmount", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const { unmount } = renderHook(() => usePanelPresence(request, true));
    expect(request).toHaveBeenCalledWith("/api/v1/push/panel-presence", expect.objectContaining({ method: "POST" }));
    expect(bodies(request)).toEqual([true]);
    expect(PANEL_PRESENCE_HEARTBEAT_MS).toBeLessThan(120_000 / 2);

    vi.advanceTimersByTime(PANEL_PRESENCE_HEARTBEAT_MS * 2);
    expect(bodies(request)).toEqual([true, true, true]);
    unmount();
    expect(bodies(request)).toEqual([true, true, true, false]);
    vi.advanceTimersByTime(PANEL_PRESENCE_HEARTBEAT_MS * 3);
    expect(request).toHaveBeenCalledTimes(4);
  });

  it("is hidden while the page is in the background and shown again on return", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    renderHook(() => usePanelPresence(request, true));
    setVisibility("hidden");
    expect(bodies(request)).toEqual([true, false]);
    vi.advanceTimersByTime(PANEL_PRESENCE_HEARTBEAT_MS * 2);
    expect(request).toHaveBeenCalledTimes(2);
    setVisibility("visible");
    expect(bodies(request)).toEqual([true, false, true]);
  });

  it("reports nothing while the panel is not the screen, and hidden when it stops being", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const { rerender } = renderHook(({ shown }) => usePanelPresence(request, shown), { initialProps: { shown: false } });
    expect(request).not.toHaveBeenCalled();
    rerender({ shown: true });
    expect(bodies(request)).toEqual([true]);
    rerender({ shown: false });
    expect(bodies(request)).toEqual([true, false]);
  });

  it("reports nothing without a request (not paired)", () => {
    renderHook(() => usePanelPresence(null, true));
    vi.advanceTimersByTime(PANEL_PRESENCE_HEARTBEAT_MS * 2);
  });

  it("treats a failed report as best effort", async () => {
    await expect(reportPanelVisible(vi.fn(async () => new Response(null, { status: 500 })), true)).resolves.toBe(false);
    await expect(reportPanelVisible(vi.fn(async () => { throw new Error("offline"); }), true)).resolves.toBe(false);
    await expect(reportPanelVisible(vi.fn(async () => new Response(null, { status: 204 })), true)).resolves.toBe(true);
  });

  it("reports screenCaptured false at once where the runtime cannot tell (web, PWA)", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    renderHook(() => usePanelPresence(request, true));
    expect(sent(request)).toEqual([{ visible: true, screenCaptured: false }]);
  });

  it("forwards screenCaptured true from the native shell on show, heartbeat and hide", async () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const readCapture = vi.fn(() => Promise.resolve(true));
    const { unmount } = renderHook(() => usePanelPresence(request, true, readCapture));
    await flushMicrotasks();
    expect(sent(request)).toEqual([{ visible: true, screenCaptured: true }]);

    vi.advanceTimersByTime(PANEL_PRESENCE_HEARTBEAT_MS);
    await flushMicrotasks();
    unmount();
    await flushMicrotasks();
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: true },
      { visible: true, screenCaptured: true },
      { visible: false, screenCaptured: true },
    ]);
    expect(readCapture).toHaveBeenCalledTimes(3);
  });

  it("re-reports at once when the native shell says capture started", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    renderHook(() => usePanelPresence(request, true, () => null));
    window.dispatchEvent(new CustomEvent(SCREEN_CAPTURE_EVENT, { detail: { captured: true } }));
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: false },
      { visible: true, screenCaptured: true },
    ]);
  });

  it("forwards privacySilence in reportPanelVisible and re-reports when toggled", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const { rerender, unmount } = renderHook(
      ({ silence }) => usePanelPresence(request, true, () => null, silence),
      { initialProps: { silence: false } },
    );
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: false, privacySilence: false },
    ]);

    rerender({ silence: true });
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: false, privacySilence: false },
      { visible: true, screenCaptured: false, privacySilence: true },
    ]);

    unmount();
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: false, privacySilence: false },
      { visible: true, screenCaptured: false, privacySilence: true },
      { visible: false, screenCaptured: false, privacySilence: true },
    ]);
  });

  it("sends privacySilence via reportPanelVisible when explicitly specified", async () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    await expect(
      reportPanelVisible(request, true, { screenCaptured: false, privacySilence: true }),
    ).resolves.toBe(true);
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: false, privacySilence: true },
    ]);
  });

  it("syncs privacySilence when toggled while off the Supervisor screen (shown=false)", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const { rerender } = renderHook(
      ({ silence }) => usePanelPresence(request, false, () => null, silence),
      { initialProps: { silence: false } },
    );
    expect(request).not.toHaveBeenCalled();

    rerender({ silence: true });
    expect(request).toHaveBeenCalledWith("/api/v1/push/panel-presence", expect.objectContaining({ method: "POST" }));
    expect(sent(request)).toEqual([
      { visible: false, screenCaptured: false, privacySilence: true },
    ]);

    rerender({ silence: false });
    expect(sent(request)).toEqual([
      { visible: false, screenCaptured: false, privacySilence: true },
      { visible: false, screenCaptured: false, privacySilence: false },
    ]);
  });

  it("syncs privacySilence=true on initial connect even when off the Supervisor screen (shown=false)", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const { rerender } = renderHook(
      ({ req, silence }) => usePanelPresence(req, false, () => null, silence),
      { initialProps: { req: null as PushRequest | null, silence: true } },
    );
    expect(request).not.toHaveBeenCalled();

    rerender({ req: request, silence: true });
    expect(sent(request)).toEqual([
      { visible: false, screenCaptured: false, privacySilence: true },
    ]);
  });

  it("reports screen-capture ON and OFF even while off the Supervisor screen (shown=false)", () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    renderHook(() => usePanelPresence(request, false, () => null));
    expect(request).not.toHaveBeenCalled();

    window.dispatchEvent(new CustomEvent(SCREEN_CAPTURE_EVENT, { detail: { captured: true } }));
    expect(sent(request)).toEqual([
      { visible: false, screenCaptured: true },
    ]);

    window.dispatchEvent(new CustomEvent(SCREEN_CAPTURE_EVENT, { detail: { captured: false } }));
    expect(sent(request)).toEqual([
      { visible: false, screenCaptured: true },
      { visible: false, screenCaptured: false },
    ]);
  });

  it("clears sticky screenCaptured when recording stops after navigating away from the Supervisor screen", async () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    let captured = true;
    const readCapture = vi.fn(() => Promise.resolve(captured));
    const { rerender } = renderHook(
      ({ shown }) => usePanelPresence(request, shown, readCapture),
      { initialProps: { shown: true } },
    );
    await flushMicrotasks();
    expect(sent(request)).toEqual([{ visible: true, screenCaptured: true }]);

    rerender({ shown: false });
    await flushMicrotasks();
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: true },
      { visible: false, screenCaptured: true },
    ]);

    captured = false;
    window.dispatchEvent(new CustomEvent(SCREEN_CAPTURE_EVENT, { detail: { captured: false } }));
    await flushMicrotasks();
    expect(sent(request)).toEqual([
      { visible: true, screenCaptured: true },
      { visible: false, screenCaptured: true },
      { visible: false, screenCaptured: false },
    ]);
  });

  it("syncs screenCaptured=true on initial connect while recording even when shown=false", async () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const readCapture = vi.fn(() => Promise.resolve(true));
    const { rerender } = renderHook(
      ({ req }) => usePanelPresence(req, false, readCapture),
      { initialProps: { req: null as PushRequest | null } },
    );
    expect(request).not.toHaveBeenCalled();

    rerender({ req: request });
    await flushMicrotasks();
    expect(readCapture).toHaveBeenCalledTimes(1);
    expect(sent(request)).toEqual([
      { visible: false, screenCaptured: true },
    ]);
  });

  it("does not emit an initial report when shown=false and initial capture read is false", async () => {
    const request = vi.fn(async () => new Response(null, { status: 204 }));
    const readCapture = vi.fn(() => Promise.resolve(false));
    renderHook(() => usePanelPresence(request, false, readCapture));
    await flushMicrotasks();
    expect(readCapture).toHaveBeenCalledTimes(1);
    expect(request).not.toHaveBeenCalled();
  });
});

describe("readScreenCaptured", () => {
  it("answers null outside the native shell without invoking anything", () => {
    const invoke = vi.fn(async () => ({ supported: true, captured: true }));
    expect(readScreenCaptured(invoke, false)).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("reads get_screen_captured in the native shell and falls back to false on failure", async () => {
    const captured = vi.fn(async () => ({ supported: true, captured: true }));
    await expect(readScreenCaptured(captured, true)).resolves.toBe(true);
    expect(captured).toHaveBeenCalledWith(SCREEN_CAPTURED_COMMAND);
    await expect(readScreenCaptured(vi.fn(async () => ({ supported: false, captured: false })), true)).resolves.toBe(false);
    await expect(readScreenCaptured(vi.fn(async () => { throw new Error("no command"); }), true)).resolves.toBe(false);
  });
});

describe("muteSessionPush", () => {
  it("posts the exact session ref and the asked-for state", async () => {
    const request = vi.fn<PushRequest>(async () => new Response(null, { status: 204 }));
    await expect(muteSessionPush(request, "mac:s1", true)).resolves.toBe(true);
    expect(request).toHaveBeenCalledWith("/api/v1/push/session-mute", expect.objectContaining({
      method: "POST",
      body: JSON.stringify({ sessionRef: "mac:s1", muted: true }),
    }));
    await muteSessionPush(request, "mac:s1", false);
    expect(JSON.parse(String(request.mock.calls[1][1]?.body))).toEqual({ sessionRef: "mac:s1", muted: false });
  });

  it("reports false when the gateway refuses or cannot be reached, so the row keeps its real state", async () => {
    await expect(muteSessionPush(vi.fn(async () => new Response(null, { status: 403 })), "mac:s1", true)).resolves.toBe(false);
    await expect(muteSessionPush(vi.fn(async () => { throw new Error("offline"); }), "mac:s1", true)).resolves.toBe(false);
  });
});
