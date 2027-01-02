import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import {
  PANE_CHAT_ANNOUNCE_LEVEL_STORAGE_KEY,
  PANE_CHAT_RENDER_MATH_STORAGE_KEY,
  PANE_CHAT_PREFERENCES_EVENT,
  loadRenderMath,
  saveRenderMath,
  PANE_CHAT_TOOL_CALL_VISIBILITY_STORAGE_KEY,
  saveAnnounceLevel,
  saveToolCallVisibility,
  loadAnnounceLevel,
  loadToolCallVisibility,
  DEFAULT_ANNOUNCE_LEVEL,
} from "../../lib/paneChatPreferences";
import { ChatSection } from "./ChatSection";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
});

describe("Settings -> Chat", () => {
  it("persists math toggles and restores the saved value on remount", () => {
    const view = render(<ChatSection />);
    fireEvent.click(screen.getByRole("checkbox", { name: "Render math in chat" }));
    expect(loadRenderMath()).toBe(false);
    expect(window.localStorage.getItem(PANE_CHAT_RENDER_MATH_STORAGE_KEY)).toBe("false");
    view.unmount();
    render(<ChatSection />);
    expect(screen.getByRole("checkbox", { name: "Render math in chat" })).not.toBeChecked();
    fireEvent.click(screen.getByRole("checkbox", { name: "Render math in chat" }));
    expect(loadRenderMath()).toBe(true);
  });

  it("tracks same-window saves and cross-window storage changes without stale state", () => {
    render(<ChatSection />);
    const checkbox = screen.getByRole("checkbox", { name: "Render math in chat" });
    act(() => saveRenderMath(false));
    expect(checkbox).not.toBeChecked();
    act(() => {
      window.localStorage.setItem(PANE_CHAT_RENDER_MATH_STORAGE_KEY, "true");
      window.dispatchEvent(new StorageEvent("storage", { key: PANE_CHAT_RENDER_MATH_STORAGE_KEY }));
    });
    expect(checkbox).toBeChecked();
  });

  it.each(["{broken", "null", "0", "\"false\""])("defaults corrupt math storage %s to enabled", (raw) => {
    window.localStorage.setItem(PANE_CHAT_RENDER_MATH_STORAGE_KEY, raw);
    expect(loadRenderMath()).toBe(true);
    render(<ChatSection />);
    expect(screen.getByRole("checkbox", { name: "Render math in chat" })).toBeChecked();
  });

  it("saves the tool-call visibility the user picks under its ferryx key", () => {
    render(<ChatSection />);
    fireEvent.click(screen.getByTestId("pane-chat-tool-call-visibility-hide-all"));

    expect(window.localStorage.getItem(PANE_CHAT_TOOL_CALL_VISIBILITY_STORAGE_KEY)).toBe("hide-all");
    expect(loadToolCallVisibility()).toBe("hide-all");
    expect(screen.getByTestId("pane-chat-tool-call-visibility-hide-all")).toBeChecked();
  });

  it("saves the announcement level and shows the reference's default as checked", () => {
    render(<ChatSection />);
    // An untouched install reads the reference's default, so the control must agree with it.
    expect(screen.getByTestId(`pane-chat-announce-level-${DEFAULT_ANNOUNCE_LEVEL}`)).toBeChecked();

    fireEvent.click(screen.getByTestId("pane-chat-announce-level-status-only"));

    expect(window.localStorage.getItem(PANE_CHAT_ANNOUNCE_LEVEL_STORAGE_KEY)).toBe("status-only");
    expect(loadAnnounceLevel()).toBe("status-only");
    expect(screen.getByTestId("pane-chat-announce-level-status-only")).toBeChecked();
  });

  it("tells a mounted pane the moment a preference changes", () => {
    const listener = vi.fn();
    window.addEventListener(PANE_CHAT_PREFERENCES_EVENT, listener);
    saveToolCallVisibility("zen");
    saveAnnounceLevel("everything");
    saveRenderMath(false);
    expect(listener).toHaveBeenCalledTimes(3);
    window.removeEventListener(PANE_CHAT_PREFERENCES_EVENT, listener);
  });

  it("exposes a Link Routing shortcut jumping to Settings -> Browser -> Link Routing", () => {
    const events: Array<{ section?: string; anchor?: string }> = [];
    const onOpen = (e: Event) => events.push((e as CustomEvent<{ section?: string; anchor?: string }>).detail);
    window.addEventListener("ferryx:open-settings", onOpen);
    try {
      render(<ChatSection />);
      fireEvent.click(screen.getByRole("button", { name: "Open Link Routing" }));
      expect(events).toEqual([
        expect.objectContaining({ section: "browser", anchor: "browser-link-routing" }),
      ]);
    } finally {
      window.removeEventListener("ferryx:open-settings", onOpen);
    }
  });
});
