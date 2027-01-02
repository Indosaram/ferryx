import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => false),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriMocks.invoke,
  isTauri: tauriMocks.isTauri,
}));

vi.mock("../../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserTauri")>()),
  focusAppWebview: vi.fn(async () => {}),
}));

import {
  BROWSER_PARITY_COMMANDS,
  getBrowserAdblockStatus,
  getBrowserContextAwarenessStatus,
  searchBrowserContextHistory,
  setBrowserAdblockEnabled,
  setBrowserAdblockSiteException,
  setBrowserContextAwarenessEnabled,
  type BrowserAdblockStatus,
} from "../../../lib/browserParityIpc";
import { MahoAdblockPopover } from "./MahoAdblockPopover";

const sampleStatus: BrowserAdblockStatus = {
  enabled: true,
  browserId: "tab-1",
  host: "news.example.com",
  siteAllowed: false,
  blockedCount: 7,
  totalBlockedCount: 42,
  blockedDomains: [
    { domain: "ads.tracker.test", count: 5 },
    { domain: "pixel.metrics.test", count: 2 },
  ],
  allowedSites: [],
};

beforeEach(() => {
  window.localStorage.clear();
  tauriMocks.invoke.mockReset();
  tauriMocks.isTauri.mockReturnValue(false);
});

afterEach(() => {
  cleanup();
});

describe("MahoAdblockPopover", () => {
  it("shows blocked badge, portals role=dialog with rect occlusion to document.body, forwards browserId, and closes on click-outside and Escape", async () => {
    const getStatus = vi.fn(async () => sampleStatus);
    const setEnabled = vi.fn(async (enabled: boolean, _browserId?: string | null) => ({
      ...sampleStatus,
      enabled,
    }));
    const setSiteException = vi.fn(
      async (host: string, allowed: boolean, _browserId?: string | null) => ({
        ...sampleStatus,
        host,
        siteAllowed: allowed,
        allowedSites: allowed ? [host] : [],
      }),
    );

    render(
      <div data-testid="clipped-sidebar" style={{ overflow: "hidden", width: 220 }}>
        <MahoAdblockPopover
          browserId="tab-1"
          url="https://news.example.com/article"
          getStatus={getStatus}
          setEnabled={setEnabled}
          setSiteException={setSiteException}
        />
      </div>,
    );

    expect(await screen.findByTestId("maho-adblock-badge")).toHaveTextContent("7");
    expect(screen.queryByRole("dialog", { name: "Adblock" })).toBeNull();

    const trigger = screen.getByTestId("maho-adblock-trigger");
    trigger.getBoundingClientRect = () =>
      ({ left: 16, top: 40, right: 48, bottom: 64, width: 32, height: 24, x: 16, y: 40, toJSON: () => ({}) }) as DOMRect;

    fireEvent.click(trigger);
    const dialog = screen.getByRole("dialog", { name: "Adblock" });
    expect(dialog).toBeInTheDocument();
    expect(dialog.parentElement).toBe(document.body);
    expect(screen.getByTestId("clipped-sidebar").contains(dialog)).toBe(false);
    expect(dialog).toHaveAttribute("data-native-terminal-occlusion", "rect");
    expect(dialog.style.position).toBe("fixed");
    expect(screen.getByText("ads.tracker.test")).toBeInTheDocument();
    expect(screen.getByText("pixel.metrics.test")).toBeInTheDocument();

    // Pause Adblock on current site (passes active browserId for non-default profile targeting).
    fireEvent.click(screen.getByTestId("maho-adblock-site-toggle"));
    await waitFor(() =>
      expect(setSiteException).toHaveBeenCalledWith("news.example.com", true, "tab-1"),
    );
    expect(screen.getByTestId("maho-adblock-state-badge")).toHaveTextContent("Paused on site");

    // Disable global Adblock (passes active browserId).
    fireEvent.click(screen.getByTestId("maho-adblock-global-toggle"));
    await waitFor(() => expect(setEnabled).toHaveBeenCalledWith(false, "tab-1"));
    expect(screen.getByTestId("maho-adblock-state-badge")).toHaveTextContent("Off");

    // Clicking outside closes the portaled dialog.
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("dialog", { name: "Adblock" })).toBeNull();

    // Reopen and verify Escape closes dialog and restores native surface occlusion.
    fireEvent.click(trigger);
    expect(screen.getByRole("dialog", { name: "Adblock" })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Adblock" })).toBeNull();
  });

  it("displays structured error message when toggle fails", async () => {
    render(
      <MahoAdblockPopover
        browserId="tab-1"
        url="https://news.example.com/"
        getStatus={async () => sampleStatus}
        setEnabled={async () => {
          throw { code: "PERMISSION_DENIED", message: "Adblock policy is locked." };
        }}
      />,
    );

    fireEvent.click(screen.getByTestId("maho-adblock-trigger"));
    fireEvent.click(screen.getByTestId("maho-adblock-global-toggle"));

    expect(await screen.findByTestId("maho-adblock-error")).toHaveTextContent(
      "Adblock policy is locked.",
    );
  });
});

describe("browserParityIpc adblock & context awareness", () => {
  it("invokes exact Tauri adblock commands when inside Tauri", async () => {
    tauriMocks.isTauri.mockReturnValue(true);
    tauriMocks.invoke.mockResolvedValue(sampleStatus);

    const status = await getBrowserAdblockStatus("tab-1");
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.adblockStatus, {
      browserId: "tab-1",
    });
    expect(status.blockedCount).toBe(7);

    await setBrowserAdblockEnabled(false, "tab-1");
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.adblockSetEnabled, {
      enabled: false,
      browserId: "tab-1",
    });

    await setBrowserAdblockSiteException("https://News.Example.com/path", true, "tab-1");
    expect(tauriMocks.invoke).toHaveBeenCalledWith(
      BROWSER_PARITY_COMMANDS.adblockSetSiteException,
      { host: "news.example.com", allowed: true, browserId: "tab-1" },
    );
  });

  it("falls back locally outside Tauri and rejects empty host with INVALID_ARGUMENT", async () => {
    const toggled = await setBrowserAdblockEnabled(false);
    expect(toggled.enabled).toBe(false);

    const allowed = await setBrowserAdblockSiteException("docs.example.com", true);
    expect(allowed.allowedSites).toContain("docs.example.com");

    await expect(setBrowserAdblockSiteException("   ", true)).rejects.toMatchObject({
      code: "INVALID_ARGUMENT",
    });
  });

  it("invokes context awareness commands in Tauri and handles fallback cleanly", async () => {
    const initial = await getBrowserContextAwarenessStatus();
    expect(initial.enabled).toBe(false);
    expect(initial.excludesPrivateTabs).toBe(true);

    const enabled = await setBrowserContextAwarenessEnabled(true);
    expect(enabled.enabled).toBe(true);

    tauriMocks.isTauri.mockReturnValue(true);
    tauriMocks.invoke.mockResolvedValueOnce([
      {
        id: "hit-1",
        url: "https://ferryx.dev/docs",
        title: "Ferryx Docs",
        snippet: "Context awareness guide",
        visitedAtMs: 1_700_000_000_000,
        score: 0.92,
      },
    ]);
    const hits = await searchBrowserContextHistory("context", 5);
    expect(tauriMocks.invoke).toHaveBeenCalledWith(
      BROWSER_PARITY_COMMANDS.contextAwarenessSearch,
      { query: "context", limit: 5 },
    );
    expect(hits).toHaveLength(1);
    expect(hits[0]?.title).toBe("Ferryx Docs");
  });
});
