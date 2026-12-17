import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { isBrowserReaderOpen, setBrowserReaderOpen } from "../lib/browserReader";
import type { BrowserTab } from "../lib/types";
import { browserStore } from "../state/browserStore";
import type { BrowserPaneOverflowItem } from "./browser/BrowserPaneOverflow";
import { BrowserPane } from "./BrowserPane";

const browserMocks = vi.hoisted(() => ({
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  ensureBrowser: vi.fn(async (request: { browserId: string }) => ({ browserId: request.browserId })),
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserChallengeBar", () => ({ BrowserChallengeBar: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));
// The reader overlay reads the page over IPC; this file only checks how it is opened.
vi.mock("./browser/BrowserReaderView", () => ({ BrowserReaderView: () => <div data-testid="browser-reader-view" /> }));
// Stands in for the overflow: renders the pane's extra items so their wiring can be driven.
vi.mock("./browser/BrowserEngineChromeTools", () => ({
  BrowserEngineChromeTools: ({ extraItems = [] }: { extraItems?: readonly BrowserPaneOverflowItem[] }) => (
    <div data-testid="browser-engine-chrome-tools">
      {extraItems.map((item) => (
        <button key={item.id} type="button" data-overflow-item={item.id} aria-pressed={item.pressed ?? false} onClick={item.onSelect}>
          {item.label}
        </button>
      ))}
    </div>
  ),
}));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-browser",
  label: "Browser",
  browserId: "browser-1",
  url: "https://example.test/",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

function readerItem(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[data-overflow-item="reader-view"]');
}

afterEach(() => {
  cleanup();
  setBrowserReaderOpen("browser-1", false);
});
beforeEach(() => {
  window.localStorage.clear();
  browserStore.reset();
});

describe("BrowserPane reader entry in the Chromium overflow", () => {
  it("offers Reader view on a Chromium tab, toggles this tab's reader and shows it pressed while open", () => {
    render(<BrowserPane tab={{ ...tab, engine: "chromium" }} onNavigate={() => undefined} onReload={() => undefined} />);
    const item = readerItem();
    expect(item).not.toBeNull();
    expect(item).toHaveAttribute("aria-pressed", "false");

    act(() => fireEvent.click(item!));
    expect(isBrowserReaderOpen("browser-1")).toBe(true);
    expect(readerItem()).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("browser-reader-view")).toBeInTheDocument();

    act(() => fireEvent.click(readerItem()!));
    expect(isBrowserReaderOpen("browser-1")).toBe(false);
    expect(readerItem()).toHaveAttribute("aria-pressed", "false");
  });

  it("reflects a reader opened from another entry point (the shortcut)", () => {
    render(<BrowserPane tab={{ ...tab, engine: "chromium" }} onNavigate={() => undefined} onReload={() => undefined} />);
    act(() => setBrowserReaderOpen("browser-1", true));
    expect(readerItem()).toHaveAttribute("aria-pressed", "true");
  });

  it("adds no overflow entry on a system-webview tab, whose toolbar already has Reader view", () => {
    render(<BrowserPane tab={{ ...tab, engine: "system" }} onNavigate={() => undefined} onReload={() => undefined} />);
    expect(screen.getByTestId("browser-toolbar")).toBeInTheDocument();
    expect(screen.queryByTestId("browser-engine-chrome-tools")).toBeNull();
    expect(readerItem()).toBeNull();
  });
});
