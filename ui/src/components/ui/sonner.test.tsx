import { act, cleanup, fireEvent, render, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { toast } from "sonner";

import {
  APPEARANCE_SETTINGS_EVENT,
  _resetNativeOsThemeForTest,
  clearThemeDraftPreview,
  saveAppearanceSettings,
  setPublishedEnvironmentThemes,
  setThemeDraftPreview,
} from "../../lib/appearanceSettings";
import { CURATED_THEMES, parseT3ThemeFile, themeDefinitionToDocument } from "../../lib/themePalettes";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../../lib/storageKeys";
import { Toaster, useToastTheme } from "./sonner";
import { showStarNagToast } from "../star-nag/StarNagToast";
import { isBrowserModeBlockedByModal } from "../../lib/shortcuts";

describe("sonner Toaster and useToastTheme", () => {
  afterEach(() => {
    cleanup();
    localStorage.clear();
    _resetNativeOsThemeForTest();
    vi.unstubAllGlobals();
    act(() => {
      toast.dismiss();
    });
  });

  it("maps appearance themes to sonner themes", () => {
    saveAppearanceSettings({ theme: "dark" });
    const { result } = renderHook(() => useToastTheme());
    expect(result.current).toBe("dark");

    act(() => {
      saveAppearanceSettings({ theme: "light" });
    });
    expect(result.current).toBe("light");

    act(() => {
      saveAppearanceSettings({ theme: "dark" });
    });
    expect(result.current).toBe("dark");

    act(() => {
      saveAppearanceSettings({ theme: "system" });
    });
    expect(result.current).toBe("system");
  });

  it("updates theme on APPEARANCE_SETTINGS_EVENT custom event", () => {
    const { result } = renderHook(() => useToastTheme());

    act(() => {
      window.dispatchEvent(
        new CustomEvent(APPEARANCE_SETTINGS_EVENT, {
          detail: { theme: "light" },
        }),
      );
    });

    expect(result.current).toBe("light");
  });

  it("tracks T3 variants, preview rollback, environment updates, halves and OS changes", () => {
    const parsed = parseT3ThemeFile({ version: 1, id: "apple-frost", name: "Apple Frost", appearance: "light",
      colors: { canvas: "white" }, variants: { dark: { canvas: "black" } } });
    if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
    const doc = parsed.doc;
    const media = Object.assign(new EventTarget(), { matches: false });
    vi.stubGlobal("matchMedia", () => media);
    saveAppearanceSettings({ theme: "dark", customThemes: [doc], activeCustomThemeId: doc.id });
    const { result } = renderHook(() => useToastTheme());
    expect(result.current).toBe("dark");
    act(() => setThemeDraftPreview(doc, "light"));
    expect(result.current).toBe("light");
    act(() => clearThemeDraftPreview());
    expect(result.current).toBe("dark");
    act(() => saveAppearanceSettings({ theme: "system" }));
    act(() => { media.matches = true; media.dispatchEvent(new Event("change")); });
    expect(result.current).toBe("light");
    act(() => setPublishedEnvironmentThemes([{ doc: { ...doc, appearance: "dark", variants: undefined }, hasBackground: false }]));
    expect(result.current).toBe("dark");
    act(() => setPublishedEnvironmentThemes([]));
    expect(result.current).toBe("light");
    act(() => saveAppearanceSettings({ activeCustomThemeId: "grove" }));
    expect(result.current).toBe("light");
    act(() => saveAppearanceSettings({ activeCustomThemeId: null, themeHalves: { light: "dark" } }));
    expect(result.current).toBe("dark");
    act(() => setThemeDraftPreview(themeDefinitionToDocument(CURATED_THEMES[0]), "light"));
    expect(result.current).toBe("light");
    act(() => clearThemeDraftPreview());
    expect(result.current).toBe("dark");
  });

  it("keeps system mode for inactive or unresolved halves and activates the matching OS half", () => {
    const media = Object.assign(new EventTarget(), { matches: true });
    vi.stubGlobal("matchMedia", () => media);
    saveAppearanceSettings({ theme: "system", themeHalves: { dark: "grove" } });
    const { result } = renderHook(() => useToastTheme());
    expect(result.current).toBe("system");
    act(() => { media.matches = false; media.dispatchEvent(new Event("change")); });
    expect(result.current).toBe("dark");
    act(() => saveAppearanceSettings({ themeHalves: { dark: "missing-theme" } }));
    expect(result.current).toBe("system");
    act(() => saveAppearanceSettings({ themeHalves: { dark: "light" } }));
    expect(result.current).toBe("light");
    act(() => { media.matches = true; media.dispatchEvent(new Event("change")); });
    expect(result.current).toBe("system");
  });

  it("reloads cross-window appearance and storage clear events", () => {
    const { result } = renderHook(() => useToastTheme());
    act(() => {
      localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme: "light" }));
      window.dispatchEvent(new StorageEvent("storage", { key: APPEARANCE_SETTINGS_STORAGE_KEY }));
    });
    expect(result.current).toBe("light");
    act(() => {
      localStorage.clear();
      window.dispatchEvent(new StorageEvent("storage", { key: null }));
    });
    expect(result.current).toBe("dark");
  });

  it("renders Toaster without crashing", () => {
    const { container } = render(<Toaster />);
    expect(container).toBeDefined();
  });

  it("hides the clear-all control when no toasts are visible", () => {
    const { container } = render(<Toaster />);
    expect(container.querySelector("[data-testid='toast-clear-all']")).toBeNull();
  });

  it("reserves bottom offset for the clear-all row from the very first render in which a toast is shown", async () => {
    render(<Toaster />);

    let firstOffset: string | null = null;
    const observer = new MutationObserver(() => {
      const ol = document.querySelector<HTMLElement>("[data-sonner-toaster]");
      if (ol && firstOffset === null) {
        firstOffset = ol.style.getPropertyValue("--offset-bottom");
        observer.disconnect();
      }
    });
    observer.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["style"],
    });
    try {
      act(() => {
        toast("link actions ready");
      });
      await waitFor(() => expect(firstOffset).not.toBeNull());
      expect(firstOffset).toBe("60px");
    } finally {
      observer.disconnect();
    }
  });

  it("shows the clear-all control while toasts are visible and dismisses all of them on click", async () => {
    const { container } = render(<Toaster />);

    act(() => {
      toast.error("first error", { duration: Infinity });
      toast.error("second error", { duration: Infinity });
    });

    const clearAll = await waitFor(() => {
      expect(container.querySelectorAll("[data-sonner-toast]").length).toBe(2);
      const el = container.querySelector<HTMLButtonElement>("[data-testid='toast-clear-all']");
      if (!el) throw new Error("clear-all control not rendered");
      return el;
    });

    fireEvent.click(clearAll);

    await waitFor(() => {
      expect(container.querySelectorAll("[data-sonner-toast]").length).toBe(0);
      expect(container.querySelector("[data-testid='toast-clear-all']")).toBeNull();
    });
  });

  it("places toasts at the top below the safe area on a phone, clear of the bottom tab bar and composer", async () => {
    const original = window.matchMedia;
    const matchMedia = vi.fn((media: string) =>
      Object.assign(new EventTarget(), {
        media,
        matches: media === "(max-width: 600px)",
        onchange: null,
        addListener() {},
        removeListener() {},
      }),
    );
    Object.defineProperty(window, "matchMedia", { configurable: true, writable: true, value: matchMedia });
    try {
      const { container } = render(<Toaster />);
      act(() => {
        toast.error("This session can't be opened from here right now", { duration: Infinity });
      });
      await waitFor(() => {
        const toaster = document.querySelector<HTMLElement>("[data-sonner-toaster]");
        expect(toaster).toHaveAttribute("data-y-position", "top");
        expect(toaster?.style.getPropertyValue("--mobile-offset-top")).toContain("safe-area-inset-top");
      });
      const clearAll = container.querySelector<HTMLElement>("[data-testid='toast-clear-all']");
      expect(clearAll).toHaveAttribute("data-placement", "phone-top");
      expect(clearAll?.style.bottom).toBe("");
    } finally {
      Object.defineProperty(window, "matchMedia", { configurable: true, writable: true, value: original });
    }
  });

  it("marks success toasts with the drawn success check in the success token", async () => {
    const { container } = render(<Toaster />);
    act(() => {
      toast.success("Saved", { duration: Infinity });
    });
    const icon = await waitFor(() => {
      const el = container.querySelector("[data-sonner-toast][data-type='success'] [data-testid='success-check']");
      if (!el) throw new Error("success check not rendered");
      return el;
    });
    expect(icon).toHaveAttribute("data-animate", "true");
    expect(icon).toHaveClass("text-status-success");
    expect(icon.querySelector("path")).toHaveClass("success-check-draw");
  });

  it("has sonner styles imported in index.css", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const indexCss = fs.readFileSync(path.resolve(__dirname, "../../index.css"), "utf8");
    expect(indexCss).toContain("sonner/dist/styles.css");
  });

  // F_theme r10: the star toast is a role="dialog" card, not a modal; it must not block the
  // Browser-mode tab chords.
  it("the star toast does not block the Browser-mode tab chords", async () => {
    render(<Toaster />);
    act(() => {
      showStarNagToast({ mode: "web", onStar: async () => true, onOpenWeb: async () => true, onDismissed: () => undefined });
    });
    await waitFor(() => expect(document.querySelector('[role="dialog"][aria-label="Star Ferryx on GitHub"]')).not.toBeNull());
    expect(isBrowserModeBlockedByModal()).toBe(false);
  });

  it("keeps terminal yield disabled on the toaster wrapper while marking clear-all as a browser-only rect occluder", async () => {
    const { container } = render(<Toaster />);
    expect(container.querySelector(".ferryx-toaster")).toHaveAttribute("data-native-terminal-yield", "off");

    act(() => {
      toast.error("Undo tab close", { duration: Infinity });
    });

    const clearAll = await waitFor(() => {
      const el = container.querySelector<HTMLButtonElement>("[data-testid='toast-clear-all']");
      if (!el) throw new Error("clear-all control not rendered");
      return el;
    });
    expect(clearAll).toHaveAttribute("data-native-browser-occlusion", "rect");
  });

  it("marks the toaster while a toast that never times out is up", async () => {
    const { container } = render(<Toaster />);
    const wrapper = container.querySelector(".ferryx-toaster")!;

    act(() => {
      toast.info("Saved", { id: "short", duration: 60_000 });
    });
    await waitFor(() => expect(container.querySelector("[data-testid='toast-clear-all']")).not.toBeNull());
    expect(wrapper).not.toHaveAttribute("data-persistent-toasts");

    act(() => {
      toast.loading("Downloading update", { id: "progress" });
    });
    await waitFor(() => expect(wrapper).toHaveAttribute("data-persistent-toasts", "true"));

    act(() => {
      toast.success("Update installed", { id: "progress", duration: 60_000 });
    });
    await waitFor(() => expect(wrapper).not.toHaveAttribute("data-persistent-toasts"));
  });
});
