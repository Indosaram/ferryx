import { act, cleanup, fireEvent, renderHook } from "@testing-library/react";
import { useEffect } from "react";
import { Toaster, toast } from "sonner";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { isMacShortcutPlatform } from "./shortcuts";

vi.mock("./shortcuts", () => ({
  isMacShortcutPlatform: vi.fn(() => false),
}));

const hostBridge = vi.hoisted(() => ({
  setNativeTerminalDomOverlayInput: vi.fn(async (_active: boolean) => undefined),
}));

vi.mock("./tauri", () => hostBridge);

import {
  NativeTerminalVisibilityProvider,
  notifyNativeSurfaceOcclusionChanged,
  resetNativeTerminalVisibilityForTests,
  useExternalInputOwner,
  useNativeSurfaceUnobstructed,
  useNativeTerminalVisibility,
  useNativeTerminalVisibilityState,
  useTerminalToastInset,
} from "./nativeTerminalVisibility";

/**
 * These tests exercise the hook against real MutationObserver delivery. jsdom
 * delivers observer callbacks on the microtask queue, so wrapping each DOM
 * mutation in `await act(async () => ...)` flushes both the observer callback
 * and the resulting React state update deterministically - no fixed sleeps,
 * polling, or waitFor. The hook installs its observer synchronously during
 * renderHook, so the subscription exists before any mutation is emitted.
 */
describe("useNativeTerminalVisibility", () => {
  beforeEach(() => {
    resetNativeTerminalVisibilityForTests();
    hostBridge.setNativeTerminalDomOverlayInput.mockClear();
    vi.mocked(isMacShortcutPlatform).mockReturnValue(false);
  });

  afterEach(() => {
    cleanup();
    resetNativeTerminalVisibilityForTests();
    document.body.innerHTML = "";
  });

  // A hidden outer surface (the worktree layout behind Browser mode) hides an active inner tab.
  it("a nested owner cannot show a terminal its hidden parent hides", () => {
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <NativeTerminalVisibilityProvider visible={false}>
        <NativeTerminalVisibilityProvider visible>{children}</NativeTerminalVisibilityProvider>
      </NativeTerminalVisibilityProvider>
    );
    const { result } = renderHook(() => useNativeTerminalVisibilityState(), { wrapper });
    expect(result.current).toEqual({ visible: false, interactive: false });
  });

  it.each([
    { platform: "non-Mac", mac: false, ownerVisible: true, toastVisible: true, interactive: true },
    { platform: "Mac", mac: true, ownerVisible: true, toastVisible: true, interactive: true },
    { platform: "hidden owner", mac: false, ownerVisible: false, toastVisible: false, interactive: false },
  ])("keeps terminal interactive and visible when an error toast is displayed ($platform)", async ({ mac, ownerVisible, toastVisible, interactive }) => {
    // Given: an empty real Toaster and an already-subscribed visibility owner.
    vi.mocked(isMacShortcutPlatform).mockReturnValue(mac);
    vi.useFakeTimers(); // Sonner's deferred mount and exit-animation scheduler.
    const released = vi.fn();
    const toastId = `native-visibility-${mac}-${ownerVisible}`;
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <NativeTerminalVisibilityProvider visible={ownerVisible}>
        {children}
        <Toaster theme="light" position="bottom-right" closeButton />
      </NativeTerminalVisibilityProvider>
    );
    const { result, unmount } = renderHook(() => {
      useEffect(() => released, []);
      return useNativeTerminalVisibilityState();
    }, { wrapper });
    try {
      expect(document.querySelector('section[aria-live="polite"]')).not.toBeNull();
      expect(result.current).toEqual({ visible: ownerVisible, interactive: ownerVisible });
      await act(async () => {
        toast.error("Persistent terminal error", { id: toastId, duration: Infinity });
        await vi.runAllTimersAsync();
      });
      expect(document.querySelector("[data-sonner-toast]")).not.toBeNull();
      // Toasts must NEVER block terminal typing or hide the surface.
      expect(result.current).toEqual({ visible: toastVisible, interactive });
      expect(released).not.toHaveBeenCalled();
      const closeButton = document.querySelector<HTMLButtonElement>("[data-sonner-toast] [data-close-button]");
      if (!closeButton) throw new Error("Real Sonner close button was not mounted");

      // When: dismiss through the real button, completing Sonner's exit animation.
      await act(async () => {
        fireEvent.click(closeButton);
        await vi.runAllTimersAsync();
      });

      // Then: the empty toaster stays mounted and the same owner is restored.
      expect(document.querySelector("[data-sonner-toast]")).toBeNull();
      expect(document.querySelector('section[aria-live="polite"]')).not.toBeNull();
      expect(result.current).toEqual({ visible: ownerVisible, interactive: ownerVisible });
      expect(released).not.toHaveBeenCalled();
      unmount();
      expect(released).toHaveBeenCalledTimes(1);
    } finally {
      // Own only this toast; drain its removal work even when the RED assertion fails.
      await act(async () => {
        toast.dismiss(toastId);
        await vi.runAllTimersAsync();
      });
      cleanup();
      await vi.runAllTimersAsync();
      expect(vi.getTimerCount()).toBe(0);
      vi.useRealTimers();
    }
  });

  it("keeps a docked overlay visible but input-owned, observes marker changes, and honors another modal", async () => {
    vi.mocked(isMacShortcutPlatform).mockReturnValue(false);
    const { result } = renderHook(() => useNativeTerminalVisibilityState());
    const search = document.createElement("div");
    search.setAttribute("role", "search");
    search.setAttribute("data-native-terminal-keep-visible", "true");
    await act(async () => { document.body.append(search); });
    expect(result.current).toEqual({ visible: true, interactive: false });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(true);
    const modal = document.createElement("div");
    modal.setAttribute("role", "dialog");
    await act(async () => { document.body.append(modal); });
    expect(result.current).toEqual({ visible: false, interactive: false });
    await act(async () => { modal.remove(); });
    expect(result.current).toEqual({ visible: true, interactive: false });
    await act(async () => { search.removeAttribute("data-native-terminal-keep-visible"); });
    expect(result.current).toEqual({ visible: false, interactive: false });
    await act(async () => { search.remove(); });
    expect(result.current).toEqual({ visible: true, interactive: true });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);
  });

  it("returns true when no dialog is mounted", () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());
    expect(result.current).toBe(true);
  });

  it.each(["dialog", "search"])("keeps macOS terminal visible behind a %s overlay", async (role) => {
    vi.mocked(isMacShortcutPlatform).mockReturnValue(true);
    const { result } = renderHook(() => useNativeTerminalVisibilityState());
    const overlay = document.createElement("div");
    overlay.setAttribute("role", role);

    await act(async () => {
      document.body.appendChild(overlay);
    });

    expect(result.current).toEqual({ visible: true, interactive: false });
  });

  it.each(["dialog", "search"])("masks the macOS browser surface while a %s overlay owns input", async (role) => {
    vi.mocked(isMacShortcutPlatform).mockReturnValue(true);
    const { result } = renderHook(() => useNativeTerminalVisibility());
    const overlay = document.createElement("div");
    overlay.setAttribute("role", role);
    await act(async () => {
      document.body.appendChild(overlay);
    });
    expect(result.current).toBe(false);
    await act(async () => {
      overlay.remove();
    });
    expect(result.current).toBe(true);
  });

  it("masks the macOS browser surface during owner drop occlusion", () => {
    vi.mocked(isMacShortcutPlatform).mockReturnValue(true);
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <NativeTerminalVisibilityProvider visible occluded>{children}</NativeTerminalVisibilityProvider>
    );
    const { result } = renderHook(() => useNativeTerminalVisibility(), { wrapper });
    expect(result.current).toBe(false);
  });

  it("still hides an explicitly hidden macOS owner", () => {
    vi.mocked(isMacShortcutPlatform).mockReturnValue(true);
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <NativeTerminalVisibilityProvider visible={false}>
        {children}
      </NativeTerminalVisibilityProvider>
    );
    const { result } = renderHook(() => useNativeTerminalVisibility(), { wrapper });
    expect(result.current).toBe(false);
  });

  it("yields surface (returns false) when a standard modal dialog mounts", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());
    expect(result.current).toBe(true);

    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(dialog);
    });
    expect(result.current).toBe(false);

    await act(async () => {
      document.body.removeChild(dialog);
    });
    expect(result.current).toBe(true);
  });

  it("does not rescan for DOM churn without an overlay surface, yet yields to a dialog in the same flush", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());
    const scan = vi.spyOn(document, "querySelectorAll");
    const host = document.createElement("div");

    // When: unrelated content (streamed chat output) is added and removed.
    await act(async () => {
      document.body.appendChild(host);
      host.appendChild(document.createElement("span")).textContent = "streamed";
      host.appendChild(document.createTextNode("tail"));
      host.firstChild?.remove();
    });

    // Then: the document is not scanned again.
    expect(scan).not.toHaveBeenCalled();
    expect(result.current).toBe(true);

    // When: a dialog arrives nested inside an added subtree.
    const wrapper = document.createElement("div");
    wrapper.appendChild(document.createElement("div")).setAttribute("role", "dialog");
    await act(async () => {
      host.appendChild(wrapper);
    });

    // Then: the terminal yields in that observer flush, without waiting for a frame.
    expect(result.current).toBe(false);

    // And: removing the detached subtree that holds it restores the terminal.
    await act(async () => {
      wrapper.remove();
    });
    expect(result.current).toBe(true);
  });

  it("yields surface (returns false) when an alertdialog mounts", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());
    expect(result.current).toBe(true);

    const alert = document.createElement("div");
    alert.setAttribute("role", "alertdialog");
    await act(async () => {
      document.body.appendChild(alert);
    });
    expect(result.current).toBe(false);

    await act(async () => {
      document.body.removeChild(alert);
    });
    expect(result.current).toBe(true);
  });

  it("does not yield surface when a hidden dialog stays mounted", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());

    // A closed dialog that was left in the DOM (aria-hidden) cannot receive a keystroke.
    // Treating it as an input owner froze typing in every pane behind it.
    const hiddenDialog = document.createElement("div");
    hiddenDialog.setAttribute("role", "dialog");
    hiddenDialog.setAttribute("aria-hidden", "true");
    await act(async () => {
      document.body.appendChild(hiddenDialog);
    });
    expect(result.current).toBe(true);

    // Opening it (dropping aria-hidden) must take input again.
    await act(async () => {
      hiddenDialog.removeAttribute("aria-hidden");
    });
    expect(result.current).toBe(false);
  });

  it("still yields for the hidden surface that forces yielding", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());

    // The sidebar resize mask is invisible on purpose but must keep native surfaces from
    // swallowing the drag's pointerup, so it opts back in explicitly.
    const mask = document.createElement("div");
    mask.setAttribute("role", "dialog");
    mask.setAttribute("aria-hidden", "true");
    mask.setAttribute("data-native-terminal-force-yield", "true");
    await act(async () => {
      document.body.appendChild(mask);
    });
    expect(result.current).toBe(false);

    await act(async () => {
      document.body.removeChild(mask);
    });
    expect(result.current).toBe(true);
  });

  it("does not yield surface when an in-flow alertdialog opts out", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());

    const alert = document.createElement("div");
    alert.setAttribute("role", "alertdialog");
    alert.setAttribute("data-native-terminal-yield", "off");
    await act(async () => {
      document.body.appendChild(alert);
    });
    expect(result.current).toBe(true);

    // The opt-out is what keeps it from yielding: dropping it makes the same element yield.
    await act(async () => {
      alert.removeAttribute("data-native-terminal-yield");
    });
    expect(result.current).toBe(false);
  });

  it("does not yield surface (returns true) when dialog opts out on itself", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());
    expect(result.current).toBe(true);

    const popover = document.createElement("div");
    popover.setAttribute("role", "dialog");
    popover.setAttribute("data-native-terminal-yield", "off");
    await act(async () => {
      document.body.appendChild(popover);
    });
    expect(result.current).toBe(true);

    await act(async () => {
      document.body.removeChild(popover);
    });
    expect(result.current).toBe(true);
  });

  it("does not yield surface when dialog descends from an opted-out ancestor", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());
    expect(result.current).toBe(true);

    const container = document.createElement("div");
    container.setAttribute("data-native-terminal-yield", "off");
    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    container.appendChild(dialog);

    await act(async () => {
      document.body.appendChild(container);
    });
    expect(result.current).toBe(true);
  });

  it("still yields for a real modal even when another opted-out dialog is open", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());

    const optedOut = document.createElement("div");
    optedOut.setAttribute("role", "dialog");
    optedOut.setAttribute("data-native-terminal-yield", "off");
    await act(async () => {
      document.body.appendChild(optedOut);
    });
    expect(result.current).toBe(true);

    const realModal = document.createElement("div");
    realModal.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(realModal);
    });
    expect(result.current).toBe(false);
  });

  it("yields for a search surface that has not opted out", async () => {
    const { result } = renderHook(() => useNativeTerminalVisibility());

    const search = document.createElement("div");
    search.setAttribute("role", "search");
    await act(async () => {
      document.body.appendChild(search);
    });
    expect(result.current).toBe(false);
  });

  it("keeps provider visible=false winning regardless of surface state", async () => {
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <NativeTerminalVisibilityProvider visible={false}>
        {children}
      </NativeTerminalVisibilityProvider>
    );
    const { result } = renderHook(() => useNativeTerminalVisibility(), {
      wrapper,
    });
    // No surface mounted, yet the owner override forces invisible.
    expect(result.current).toBe(false);

    const optedOut = document.createElement("div");
    optedOut.setAttribute("role", "dialog");
    optedOut.setAttribute("data-native-terminal-yield", "off");
    await act(async () => {
      document.body.appendChild(optedOut);
    });
    expect(result.current).toBe(false);

    const realModal = document.createElement("div");
    realModal.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(realModal);
    });
    expect(result.current).toBe(false);
  });

  it("disconnects its observer on unmount, leaving nothing subscribed", () => {
    const observeSpy = vi.spyOn(MutationObserver.prototype, "observe");
    const disconnectSpy = vi.spyOn(MutationObserver.prototype, "disconnect");

    const { unmount } = renderHook(() => useNativeTerminalVisibility());
    expect(observeSpy).toHaveBeenCalledTimes(1);
    expect(disconnectSpy).not.toHaveBeenCalled();

    unmount();
    expect(disconnectSpy).toHaveBeenCalledTimes(1);

    observeSpy.mockRestore();
    disconnectSpy.mockRestore();
  });

  describe("native host overlay ownership", () => {
    it("shares one observer across five consumers and reports only ownership transitions", async () => {
      const observeSpy = vi.spyOn(MutationObserver.prototype, "observe");
      const disconnectSpy = vi.spyOn(MutationObserver.prototype, "disconnect");
      const consumers = Array.from({ length: 5 }, () => renderHook(() => useNativeTerminalVisibilityState()));
      try {
        expect(observeSpy).toHaveBeenCalledTimes(1);
        expect(hostBridge.setNativeTerminalDomOverlayInput.mock.calls).toEqual([[false]]);

        // Separate deliveries, not one coalesced MutationObserver batch.
        for (let index = 0; index < 10; index += 1) {
          await act(async () => { document.body.append(document.createElement("span")); });
        }
        expect(hostBridge.setNativeTerminalDomOverlayInput.mock.calls).toEqual([[false]]);
        for (const consumer of consumers) {
          expect(consumer.result.current).toEqual({ visible: true, interactive: true });
        }

        const dialog = document.createElement("div");
        dialog.setAttribute("role", "dialog");
        await act(async () => { document.body.append(dialog); });
        expect(hostBridge.setNativeTerminalDomOverlayInput.mock.calls).toEqual([[false], [true]]);
        for (const consumer of consumers) {
          expect(consumer.result.current).toEqual({ visible: false, interactive: false });
        }

        await act(async () => { dialog.remove(); });
        expect(hostBridge.setNativeTerminalDomOverlayInput.mock.calls).toEqual([[false], [true], [false]]);
        for (const consumer of consumers) {
          expect(consumer.result.current).toEqual({ visible: true, interactive: true });
        }

        for (const consumer of consumers.slice(0, -1)) consumer.unmount();
        expect(disconnectSpy).not.toHaveBeenCalled();
        consumers[4].unmount();
        expect(disconnectSpy).toHaveBeenCalledTimes(1);

        const remounted = renderHook(() => useNativeTerminalVisibilityState());
        expect(observeSpy).toHaveBeenCalledTimes(2);
        expect(hostBridge.setNativeTerminalDomOverlayInput.mock.calls).toEqual([[false], [true], [false], [false]]);
        remounted.unmount();
        expect(disconnectSpy).toHaveBeenCalledTimes(2);
      } finally {
        cleanup();
        observeSpy.mockRestore();
        disconnectSpy.mockRestore();
      }
    });

    it("reports overlay ownership transitions so the host releases the wheel", async () => {
      hostBridge.setNativeTerminalDomOverlayInput.mockClear();
      renderHook(() => useNativeTerminalVisibility());
      // Mounting reports the current owner so a stale host flag cannot outlive a remount.
      expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

      // The settings dialog is exactly this surface: while it covers the pane the host
      // must stop claiming wheel events, or the dialog only scrolls by scrollbar drag.
      const settingsDialog = document.createElement("div");
      settingsDialog.setAttribute("role", "dialog");
      await act(async () => {
        document.body.appendChild(settingsDialog);
      });
      expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(true);

      await act(async () => {
        settingsDialog.remove();
      });
      expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);
    });

    it("never reports ownership for a surface that opted out of yielding", async () => {
      hostBridge.setNativeTerminalDomOverlayInput.mockClear();
      renderHook(() => useNativeTerminalVisibility());

      const popover = document.createElement("div");
      popover.setAttribute("role", "dialog");
      popover.setAttribute("data-native-terminal-yield", "off");
      await act(async () => {
        document.body.appendChild(popover);
      });
      expect(
        hostBridge.setNativeTerminalDomOverlayInput.mock.calls.every(([active]) => active === false),
      ).toBe(true);

      const modal = document.createElement("div");
      modal.setAttribute("role", "dialog");
      await act(async () => {
        document.body.appendChild(modal);
      });
      expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(true);
    });

    it("never reports ownership for a hidden surface", async () => {
      hostBridge.setNativeTerminalDomOverlayInput.mockClear();
      renderHook(() => useNativeTerminalVisibility());

      const hiddenDialog = document.createElement("div");
      hiddenDialog.setAttribute("role", "dialog");
      hiddenDialog.setAttribute("aria-hidden", "true");
      await act(async () => {
        document.body.appendChild(hiddenDialog);
      });
      expect(
        hostBridge.setNativeTerminalDomOverlayInput.mock.calls.every(([active]) => active === false),
      ).toBe(true);
    });
  });
});

/**
 * The Remote Desktop canvas is not a dialog: it covers the pane, paints its own remote
 * screen, and handles every keystroke itself. The terminal behind it must keep its PTY
 * binding (so the session survives the switch) while giving up document-level input.
 */
describe("useExternalInputOwner", () => {
  beforeEach(() => {
    resetNativeTerminalVisibilityForTests();
    hostBridge.setNativeTerminalDomOverlayInput.mockClear();
    vi.mocked(isMacShortcutPlatform).mockReturnValue(false);
  });

  afterEach(() => {
    cleanup();
    resetNativeTerminalVisibilityForTests();
    document.body.innerHTML = "";
  });

  function renderOwnerHooks(owner: { visible: boolean; occluded?: boolean } = { visible: true }) {
    return renderHook(
      () => ({
        owned: useExternalInputOwner(),
        state: useNativeTerminalVisibilityState(),
      }),
      {
        wrapper: ({ children }: { children: React.ReactNode }) => (
          <NativeTerminalVisibilityProvider visible={owner.visible} occluded={owner.occluded}>
            {children}
          </NativeTerminalVisibilityProvider>
        ),
      },
    );
  }

  async function appendOwnerSurface(attributes: Record<string, string>) {
    const surface = document.createElement("div");
    for (const [name, value] of Object.entries(attributes)) surface.setAttribute(name, value);
    await act(async () => {
      document.body.appendChild(surface);
    });
    return surface;
  }

  it("takes the keys for an on-screen owner without hiding or detaching the terminal", async () => {
    const { result } = renderOwnerHooks();
    expect(result.current.owned).toBe(false);

    const canvas = await appendOwnerSurface({ "data-native-terminal-input-owner": "true" });
    expect(result.current.owned).toBe(true);
    // A pane that stays visible keeps its attach tuple and scrollback across the switch;
    // only input is yielded, which is why this must not read as an occluding overlay.
    expect(result.current.state).toEqual({ visible: true, interactive: true });

    await act(async () => { canvas.remove(); });
    expect(result.current.owned).toBe(false);
  });

  it("ignores an owner that is unmounted, hidden, or opted out of yielding", async () => {
    const { result } = renderOwnerHooks();
    expect(result.current.owned).toBe(false);

    const yielding = await appendOwnerSurface({
      "data-native-terminal-input-owner": "true",
      "data-native-terminal-yield": "off",
    });
    expect(result.current.owned).toBe(false);

    const hidden = await appendOwnerSurface({
      "data-native-terminal-input-owner": "true",
      "aria-hidden": "true",
    });
    expect(result.current.owned).toBe(false);

    // A live marker inside an opted-out ancestor is still an opted-out surface.
    const nested = document.createElement("div");
    nested.setAttribute("data-native-terminal-yield", "off");
    nested.appendChild(document.createElement("div")).setAttribute("data-native-terminal-input-owner", "true");
    await act(async () => {
      document.body.appendChild(nested);
    });
    expect(result.current.owned).toBe(false);

    await act(async () => {
      yielding.remove();
      hidden.remove();
      nested.remove();
    });
    expect(result.current.owned).toBe(false);
  });

  it("yields nothing while the terminal owner itself is hidden or occluded", async () => {
    const hiddenPane = renderOwnerHooks({ visible: false });
    const hiddenCanvas = await appendOwnerSurface({ "data-native-terminal-input-owner": "true" });
    expect(hiddenCanvas.isConnected).toBe(true);
    expect(hiddenPane.result.current.owned).toBe(false);
    hiddenPane.unmount();
    hiddenCanvas.remove();

    // The pane is fully covered by a modal, so its own input state is already inactive. The
    // marker stays in the DOM the whole time, which is what a live pane looks like.
    const occludingDialog = await appendOwnerSurface({ role: "dialog" });
    const occludedPane = renderOwnerHooks({ visible: true, occluded: true });
    expect(occludingDialog.isConnected).toBe(true);
    expect(occludedPane.result.current.state.interactive).toBe(false);
    expect(occludedPane.result.current.owned).toBe(false);
    occludedPane.unmount();
    await act(async () => { occludingDialog.remove(); });
  });

  it("tracks a surface that flips its ownership marker in place", async () => {
    const { result } = renderOwnerHooks();
    const canvas = await appendOwnerSurface({ "data-native-terminal-input-owner": "false" });
    expect(result.current.owned).toBe(false);

    // The Remote Desktop pane rewrites this attribute as focus and connection state change
    // instead of remounting, so the observer must react to the attribute alone.
    await act(async () => { canvas.setAttribute("data-native-terminal-input-owner", "true"); });
    expect(result.current.owned).toBe(true);

    await act(async () => { canvas.setAttribute("data-native-terminal-input-owner", "false"); });
    expect(result.current.owned).toBe(false);

    await act(async () => { canvas.remove(); });
    expect(result.current.owned).toBe(false);
  });

  it("reports DOM overlay wheel ownership without detaching or occluding terminals and restores on clear", async () => {
    const { result } = renderOwnerHooks();
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

    // Side-by-side RD pane sets input-owner only: sibling terminal keeps hover-scroll.
    const surface = await appendOwnerSurface({
      "data-native-terminal-input-owner": "true",
      "data-native-terminal-wheel-owner": "false",
    });
    expect(result.current.owned).toBe(true);
    expect(result.current.state).toEqual({ visible: true, interactive: true });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

    // Entering fullscreen flips wheel-owner to true: host releases scroll events without occluding.
    await act(async () => { surface.setAttribute("data-native-terminal-wheel-owner", "true"); });
    expect(result.current.state).toEqual({ visible: true, interactive: true });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(true);

    // Clearing wheel-owner restores false immediately.
    await act(async () => { surface.setAttribute("data-native-terminal-wheel-owner", "false"); });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

    // Hidden or opted-out wheel owners never claim the wheel.
    const hiddenWheel = await appendOwnerSurface({
      "data-native-terminal-wheel-owner": "true",
      "aria-hidden": "true",
    });
    const optedOutWheel = await appendOwnerSurface({
      "data-native-terminal-wheel-owner": "true",
      "data-native-terminal-yield": "off",
    });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

    await act(async () => {
      surface.remove();
      hiddenWheel.remove();
      optedOutWheel.remove();
    });
  });
});

function rect(left: number, top: number, width: number, height: number): DOMRect {
  return {
    left,
    top,
    right: left + width,
    bottom: top + height,
    width,
    height,
    x: left,
    y: top,
    toJSON: () => ({}),
  } as DOMRect;
}

describe("useNativeSurfaceUnobstructed (browser-only rect occluders)", () => {
  beforeEach(() => {
    resetNativeTerminalVisibilityForTests();
    hostBridge.setNativeTerminalDomOverlayInput.mockClear();
    vi.mocked(isMacShortcutPlatform).mockReturnValue(false);
  });

  afterEach(() => {
    cleanup();
    resetNativeTerminalVisibilityForTests();
    document.body.innerHTML = "";
  });

  it("masks only overlapping browser surfaces, never hides surfaces inside the card, updates on move/resize, and leaves terminals interactive", async () => {
    const terminalHook = renderHook(() => useNativeTerminalVisibilityState());

    const mainEl = document.createElement("div");
    const mainBox = rect(0, 0, 800, 600);
    mainEl.getBoundingClientRect = () => mainBox;

    const splitEl = document.createElement("div");
    const splitBox = rect(820, 0, 400, 600);
    splitEl.getBoundingClientRect = () => splitBox;

    const card = document.createElement("section");
    card.setAttribute("data-native-browser-occlusion", "rect");
    let cardBox = rect(400, 64, 360, 500);
    card.getBoundingClientRect = () => cardBox;

    const innerBrowser = document.createElement("div");
    innerBrowser.getBoundingClientRect = () => cardBox;
    card.appendChild(innerBrowser);

    document.body.append(mainEl, splitEl);

    const mainRef = { current: mainEl };
    const splitRef = { current: splitEl };
    const innerRef = { current: innerBrowser };

    const mainHook = renderHook(() => useNativeSurfaceUnobstructed(mainRef));
    const splitHook = renderHook(() => useNativeSurfaceUnobstructed(splitRef));
    const innerHook = renderHook(() => useNativeSurfaceUnobstructed(innerRef));

    expect(mainHook.result.current).toBe(true);
    expect(splitHook.result.current).toBe(true);
    expect(innerHook.result.current).toBe(true);

    // Mounting the browser-only rect occluder hides the overlapped main page, keeps the
    // non-overlapping split pane and the card's own inner page visible, and never yields terminals.
    await act(async () => {
      document.body.appendChild(card);
    });
    expect(mainHook.result.current).toBe(false);
    expect(splitHook.result.current).toBe(true);
    expect(innerHook.result.current).toBe(true);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });
    expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

    // Moving the card via style mutation onto the split pane shifts the occlusion rect.
    cardBox = rect(840, 64, 360, 500);
    await act(async () => {
      card.style.left = "840px";
    });
    expect(mainHook.result.current).toBe(true);
    expect(splitHook.result.current).toBe(false);
    expect(innerHook.result.current).toBe(true);

    // Resizing the card wider via programmatic geometry + notify re-evaluates overlap.
    cardBox = rect(760, 64, 440, 500);
    await act(async () => {
      notifyNativeSurfaceOcclusionChanged();
    });
    expect(mainHook.result.current).toBe(false);
    expect(splitHook.result.current).toBe(false);
    expect(innerHook.result.current).toBe(true);

    // Hiding the card restores all sibling browser surfaces.
    await act(async () => {
      card.setAttribute("aria-hidden", "true");
    });
    expect(mainHook.result.current).toBe(true);
    expect(splitHook.result.current).toBe(true);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });
  });

  it.each([
    { platform: "non-Mac", mac: false, overlapping: "0px 0px 108px 0px" },
    { platform: "Mac", mac: true, overlapping: "0px" },
  ])("moves only the terminal under a short-lived toast off it ($platform)", async ({ mac, overlapping }) => {
    vi.mocked(isMacShortcutPlatform).mockReturnValue(mac);
    const underToast = document.createElement("div");
    underToast.getBoundingClientRect = () => rect(700, 400, 500, 400);
    const besideToast = document.createElement("div");
    besideToast.getBoundingClientRect = () => rect(0, 0, 500, 800);
    const underRef = { current: underToast };
    const besideRef = { current: besideToast };
    const toaster = document.createElement("div");
    toaster.className = "ferryx-toaster";
    const toastEl = document.createElement("li");
    toastEl.setAttribute("data-sonner-toast", "");
    toastEl.getBoundingClientRect = () => rect(840, 700, 340, 72);
    toaster.append(toastEl);
    document.body.append(underToast, besideToast);
    const under = renderHook(() => useTerminalToastInset(underRef));
    const beside = renderHook(() => useTerminalToastInset(besideRef));

    await act(async () => {
      document.body.append(toaster);
    });
    expect(under.result.current).toBe(overlapping);
    expect(beside.result.current).toBe("0px");

    await act(async () => {
      toastEl.remove();
    });
    expect(under.result.current).toBe("0px");
  });

  it("masks only browser surfaces overlapped by a visible toast without yielding terminals", async () => {
    vi.useFakeTimers();
    const terminalHook = renderHook(() => useNativeTerminalVisibilityState());
    const bottomRightPane = document.createElement("div");
    bottomRightPane.getBoundingClientRect = () => rect(700, 400, 500, 400);
    const leftSplitPane = document.createElement("div");
    leftSplitPane.getBoundingClientRect = () => rect(0, 0, 500, 800);
    document.body.append(bottomRightPane, leftSplitPane);

    const rightRef = { current: bottomRightPane };
    const leftRef = { current: leftSplitPane };
    const rightHook = renderHook(() => useNativeSurfaceUnobstructed(rightRef));
    const leftHook = renderHook(() => useNativeSurfaceUnobstructed(leftRef));

    const wrapper = ({ children }: { children: React.ReactNode }) => <>{children}<Toaster position="bottom-right" closeButton /></>;
    renderHook(() => undefined, { wrapper });

    const toastId = "browser-occlusion-toast";
    try {
      await act(async () => {
        toast.error("Failed to open link", { id: toastId, duration: Infinity });
        await vi.runAllTimersAsync();
      });
      const toastEl = document.querySelector<HTMLElement>("[data-sonner-toast]");
      if (!toastEl) throw new Error("Expected Sonner toast element");
      toastEl.getBoundingClientRect = () => rect(840, 700, 340, 72);
      await act(async () => {
        notifyNativeSurfaceOcclusionChanged();
      });

      expect(rightHook.result.current).toBe(false);
      expect(leftHook.result.current).toBe(true);
      expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });
      expect(hostBridge.setNativeTerminalDomOverlayInput).toHaveBeenLastCalledWith(false);

      const closeBtn = toastEl.querySelector<HTMLButtonElement>("[data-close-button]");
      if (!closeBtn) throw new Error("Expected Sonner close button");
      await act(async () => {
        fireEvent.click(closeBtn);
        await vi.runAllTimersAsync();
      });

      expect(rightHook.result.current).toBe(true);
      expect(leftHook.result.current).toBe(true);
      expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });
    } finally {
      await act(async () => {
        toast.dismiss(toastId);
        await vi.runAllTimersAsync();
      });
      cleanup();
      await vi.runAllTimersAsync();
      vi.useRealTimers();
    }
  });

  it("re-measures toast overlap on data-expanded, transitionend, transitioncancel, data-removed exit, and reduced-motion mutations without timers", async () => {
    const pane = document.createElement("div");
    pane.getBoundingClientRect = () => rect(700, 400, 500, 260);
    document.body.appendChild(pane);

    const paneRef = { current: pane };
    const paneHook = renderHook(() => useNativeSurfaceUnobstructed(paneRef));
    expect(paneHook.result.current).toBe(true);

    const toastEl = document.createElement("li");
    toastEl.setAttribute("data-sonner-toast", "");
    toastEl.setAttribute("data-mounted", "false");
    toastEl.setAttribute("data-expanded", "false");
    let toastBox = rect(840, 720, 340, 72);
    toastEl.getBoundingClientRect = () => toastBox;

    await act(async () => {
      document.body.appendChild(toastEl);
    });
    expect(paneHook.result.current).toBe(true);

    // Expanding the toast stack toggles data-expanded and animates into its settled rect on transitionend.
    await act(async () => {
      toastEl.setAttribute("data-expanded", "true");
      toastEl.dispatchEvent(new Event("transitionrun"));
    });
    expect(paneHook.result.current).toBe(true);

    toastBox = rect(840, 600, 340, 72);
    await act(async () => {
      toastEl.dispatchEvent(new Event("transitionend"));
    });
    expect(paneHook.result.current).toBe(false);

    // Cancelling the transition at a non-overlapping rect also re-measures.
    toastBox = rect(840, 720, 340, 72);
    await act(async () => {
      toastEl.dispatchEvent(new Event("transitioncancel"));
    });
    expect(paneHook.result.current).toBe(true);

    // Reduced motion drops CSS transitions: data-expanded flipping re-measures without transition events.
    toastBox = rect(840, 600, 340, 72);
    await act(async () => {
      toastEl.setAttribute("data-expanded", "false");
    });
    expect(paneHook.result.current).toBe(false);

    // Dismissing sets data-removed="true" at exit start: the page unmasks immediately while toast stays mounted.
    await act(async () => {
      toastEl.setAttribute("data-removed", "true");
    });
    expect(paneHook.result.current).toBe(true);
  });

  it("re-measures on split swap, target style/class move, and ancestor scroll while ignoring unrelated scrolls and coalescing per frame", async () => {
    vi.useFakeTimers();
    try {
      const scrollHost = document.createElement("div");
      const splitRow = document.createElement("div");
      const leftPane = document.createElement("div");
      const rightPane = document.createElement("div");
      const unrelatedTerminal = document.createElement("div");
      let leftBox = rect(0, 0, 400, 600);
      let rightBox = rect(400, 0, 400, 600);
      let paneMeasures = 0;
      leftPane.getBoundingClientRect = () => {
        paneMeasures += 1;
        return leftBox;
      };
      rightPane.getBoundingClientRect = () => rightBox;
      splitRow.append(leftPane, rightPane);
      scrollHost.appendChild(splitRow);

      const card = document.createElement("section");
      card.setAttribute("data-native-browser-occlusion", "rect");
      card.getBoundingClientRect = () => rect(420, 64, 360, 500);
      document.body.append(scrollHost, unrelatedTerminal, card);

      const leftRef = { current: leftPane };
      const leftHook = renderHook(() => useNativeSurfaceUnobstructed(leftRef));
      await act(async () => {
        await vi.runAllTimersAsync();
      });
      expect(leftHook.result.current).toBe(true);

      // Equal-size swap: leftPane moves to the right slot with identical 400x600 dimensions.
      leftBox = rect(400, 0, 400, 600);
      rightBox = rect(0, 0, 400, 600);
      await act(async () => {
        splitRow.appendChild(leftPane);
        await vi.runAllTimersAsync();
      });
      expect(leftHook.result.current).toBe(false);

      // Target's own style/class change moves it clear of and back under the card without resizing.
      leftBox = rect(0, 0, 400, 600);
      await act(async () => {
        leftPane.style.transform = "translateX(-400px)";
        await vi.runAllTimersAsync();
      });
      expect(leftHook.result.current).toBe(true);

      leftBox = rect(400, 0, 400, 600);
      await act(async () => {
        leftPane.className = "shifted-right";
        await vi.runAllTimersAsync();
      });
      expect(leftHook.result.current).toBe(false);

      // Cost guard: scrolling an unrelated sibling (streaming terminal/chat) causes 0 target measurements.
      paneMeasures = 0;
      await act(async () => {
        for (let i = 0; i < 5; i += 1) {
          unrelatedTerminal.dispatchEvent(new Event("scroll"));
        }
        await vi.runAllTimersAsync();
      });
      expect(paneMeasures).toBe(0);
      expect(leftHook.result.current).toBe(false);

      // Multiple ancestor scrolls in the same frame coalesce to 1 target measurement.
      leftBox = rect(400, 600, 400, 600);
      await act(async () => {
        for (let i = 0; i < 5; i += 1) {
          scrollHost.dispatchEvent(new Event("scroll"));
        }
        await vi.runAllTimersAsync();
      });
      expect(paneMeasures).toBe(1);
      expect(leftHook.result.current).toBe(true);
    } finally {
      cleanup();
      vi.useRealTimers();
    }
  });

  it("skips full DOM rescans on unrelated data-state mutations while catching role transitions into and out of a surface", async () => {
    const pane = document.createElement("div");
    pane.getBoundingClientRect = () => rect(0, 0, 400, 600);
    const unrelated = document.createElement("button");
    unrelated.setAttribute("data-state", "closed");
    const dynamicSurface = document.createElement("div");
    document.body.append(pane, unrelated, dynamicSurface);

    const paneRef = { current: pane };
    const paneHook = renderHook(() => useNativeSurfaceUnobstructed(paneRef));
    expect(paneHook.result.current).toBe(true);

    const scan = vi.spyOn(document, "querySelectorAll");
    scan.mockClear();

    // Unrelated data-state or data-index mutations elsewhere in body must not rescan overlays.
    await act(async () => {
      unrelated.setAttribute("data-state", "open");
      unrelated.setAttribute("data-index", "3");
    });
    expect(scan).not.toHaveBeenCalled();
    expect(paneHook.result.current).toBe(true);

    // Turning an element into a surface and back out via role must still trigger a rescan.
    await act(async () => {
      dynamicSurface.setAttribute("role", "dialog");
    });
    expect(scan).toHaveBeenCalled();
    expect(paneHook.result.current).toBe(false);

    scan.mockClear();
    await act(async () => {
      dynamicSurface.removeAttribute("role");
    });
    expect(scan).toHaveBeenCalled();
    expect(paneHook.result.current).toBe(true);
  });

  it("masks overlapping browser pages under Radix menu and listbox poppers without hiding tooltips or yielding terminals", async () => {
    const terminalHook = renderHook(() => useNativeTerminalVisibilityState());
    const leftPane = document.createElement("div");
    leftPane.getBoundingClientRect = () => rect(0, 0, 400, 600);
    const rightPane = document.createElement("div");
    rightPane.getBoundingClientRect = () => rect(420, 0, 400, 600);
    document.body.append(leftPane, rightPane);

    const leftRef = { current: leftPane };
    const rightRef = { current: rightPane };
    const leftHook = renderHook(() => useNativeSurfaceUnobstructed(leftRef));
    const rightHook = renderHook(() => useNativeSurfaceUnobstructed(rightRef));

    // Tooltips inside a Radix popper wrapper must never mask browser pages on hover.
    const tooltipWrapper = document.createElement("div");
    tooltipWrapper.setAttribute("data-radix-popper-content-wrapper", "");
    tooltipWrapper.getBoundingClientRect = () => rect(20, 20, 180, 40);
    const tooltip = document.createElement("div");
    tooltip.setAttribute("role", "tooltip");
    tooltipWrapper.appendChild(tooltip);
    await act(async () => {
      document.body.appendChild(tooltipWrapper);
    });
    expect(leftHook.result.current).toBe(true);
    expect(rightHook.result.current).toBe(true);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });

    // An open DropdownMenu/ContextMenu popper masks only the overlapped browser pane.
    const menuWrapper = document.createElement("div");
    menuWrapper.setAttribute("data-radix-popper-content-wrapper", "");
    menuWrapper.getBoundingClientRect = () => rect(440, 40, 200, 240);
    const menu = document.createElement("div");
    menu.setAttribute("role", "menu");
    menu.setAttribute("data-state", "open");
    menuWrapper.appendChild(menu);
    await act(async () => {
      document.body.appendChild(menuWrapper);
    });
    expect(leftHook.result.current).toBe(true);
    expect(rightHook.result.current).toBe(false);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });

    // Closing the menu restores the page even before exit animation unmounts it.
    await act(async () => {
      menu.setAttribute("data-state", "closed");
    });
    expect(rightHook.result.current).toBe(true);
    menuWrapper.remove();

    // An open Select listbox popper also masks only the overlapped browser pane.
    const selectWrapper = document.createElement("div");
    selectWrapper.setAttribute("data-radix-popper-content-wrapper", "");
    selectWrapper.getBoundingClientRect = () => rect(40, 40, 220, 200);
    const listbox = document.createElement("div");
    listbox.setAttribute("role", "listbox");
    listbox.setAttribute("data-state", "open");
    selectWrapper.appendChild(listbox);
    await act(async () => {
      document.body.appendChild(selectWrapper);
    });
    expect(leftHook.result.current).toBe(false);
    expect(rightHook.result.current).toBe(true);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });
  });

  it("coalesces rect-occluder style animations into rAF with zero document.querySelectorAll scans while keeping modal occlusion immediate", async () => {
    const leftPane = document.createElement("div");
    const rightPane = document.createElement("div");
    leftPane.getBoundingClientRect = () => rect(0, 0, 300, 400);
    rightPane.getBoundingClientRect = () => rect(400, 0, 300, 400);
    document.body.append(leftPane, rightPane);

    let drawerLeft = 310;
    const drawer = document.createElement("div");
    drawer.setAttribute("data-native-browser-occlusion", "rect");
    drawer.getBoundingClientRect = () => rect(drawerLeft, 0, 80, 400);
    document.body.appendChild(drawer);

    const leftRef = { current: leftPane };
    const rightRef = { current: rightPane };
    const leftHook = renderHook(() => useNativeSurfaceUnobstructed(leftRef));
    const rightHook = renderHook(() => useNativeSurfaceUnobstructed(rightRef));
    const terminalHook = renderHook(() => useNativeTerminalVisibilityState());

    expect(leftHook.result.current).toBe(true);
    expect(rightHook.result.current).toBe(true);

    // Queue rAF callbacks manually so we can observe coalescing and immediate modal behavior.
    const rafQueue: FrameRequestCallback[] = [];
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    const qsaSpy = vi.spyOn(document, "querySelectorAll");
    qsaSpy.mockClear();

    // 1) Unrelated DOM churn must not trigger document.querySelectorAll.
    await act(async () => {
      for (let i = 0; i < 20; i += 1) {
        const div = document.createElement("div");
        div.className = "unrelated-chat-line";
        div.textContent = `line-${i}`;
        document.body.appendChild(div);
      }
    });
    expect(qsaSpy).not.toHaveBeenCalled();

    // 2) Rapid rect-occluder style frames coalesce without re-running document.querySelectorAll.
    await act(async () => {
      drawerLeft = 260;
      drawer.setAttribute("style", "transform: translateX(260px)");
      drawerLeft = 250;
      drawer.setAttribute("style", "transform: translateX(250px)");
      drawerLeft = 240;
      drawer.setAttribute("style", "transform: translateX(240px)");
    });
    expect(qsaSpy).not.toHaveBeenCalled();
    // Flush any queued trailing rAF.
    await act(async () => {
      while (rafQueue.length > 0) {
        const cb = rafQueue.shift();
        cb?.(performance.now());
      }
    });
    expect(qsaSpy).not.toHaveBeenCalled();
    expect(leftHook.result.current).toBe(false);
    expect(rightHook.result.current).toBe(true);

    // 3) Opening a modal dialog must mask native surfaces IMMEDIATELY without waiting for rAF.
    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(dialog);
    });
    expect(rightHook.result.current).toBe(false);
    expect(terminalHook.result.current.interactive).toBe(false);

    // Cleanup spies and nodes.
    dialog.remove();
    drawer.remove();
    leftPane.remove();
    rightPane.remove();
    rafSpy.mockRestore();
    qsaSpy.mockRestore();
  });
});
