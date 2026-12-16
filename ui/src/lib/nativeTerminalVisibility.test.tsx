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
  resetNativeTerminalVisibilityForTests,
  useExternalInputOwner,
  useNativeTerminalVisibility,
  useNativeTerminalVisibilityState,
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
