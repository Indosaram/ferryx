import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserExtensionListing, InstalledExtension } from "../../lib/browserExtensions";
import { BrowserExtensionsPopover } from "./BrowserExtensionsPopover";

const extensionMocks = vi.hoisted(() => ({
  listBrowserExtensions: vi.fn(),
  openBrowserExtensionPage: vi.fn(async () => ({})),
  setBrowserExtensionPinned: vi.fn(),
  setBrowserExtensionEnabled: vi.fn(),
  openBrowserUrlInNewTab: vi.fn(),
  openSettingsSection: vi.fn(),
}));

const tauriMocks = vi.hoisted(() => ({
  focusAppWebview: vi.fn(async () => undefined),
}));

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => true,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => undefined),
}));

vi.mock("../../lib/browserExtensions", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/browserExtensions")>();
  return {
    ...actual,
    ...extensionMocks,
  };
});

vi.mock("../../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/browserTauri")>();
  return {
    ...actual,
    ...tauriMocks,
  };
});

function makeExtension(overrides: Partial<InstalledExtension>): InstalledExtension {
  return {
    id: "ext-default",
    name: "Default Extension",
    version: "1.0.0",
    description: null,
    enabled: true,
    iconDataUrl: null,
    popupUrl: null,
    optionsUrl: null,
    homepageUrl: null,
    fromWebStore: true,
    pinned: false,
    removable: true,
    ...overrides,
  };
}

function makeListing(extensions: InstalledExtension[], profile = "work"): BrowserExtensionListing {
  return {
    profile,
    engineInstalled: true,
    engineRunning: true,
    supported: true,
    extensions,
  };
}

beforeEach(() => {
  extensionMocks.listBrowserExtensions.mockReset();
  extensionMocks.openBrowserExtensionPage.mockClear();
  extensionMocks.setBrowserExtensionPinned.mockReset();
  extensionMocks.setBrowserExtensionEnabled.mockReset();
  extensionMocks.openBrowserUrlInNewTab.mockClear();
  extensionMocks.openSettingsSection.mockClear();
  tauriMocks.focusAppWebview.mockClear();
});

afterEach(cleanup);

describe("BrowserExtensionsPopover", () => {
  it("renders a dialog with native occlusion and sorts pinned and enabled extensions first", async () => {
    const disabledExt = makeExtension({ id: "disabled", name: "Alpha Disabled", enabled: false, pinned: false });
    const enabledExt = makeExtension({ id: "enabled", name: "Beta Enabled", enabled: true, pinned: false });
    const pinnedExt = makeExtension({ id: "pinned", name: "Zeta Pinned", enabled: true, pinned: true });
    extensionMocks.listBrowserExtensions.mockResolvedValue(
      makeListing([disabledExt, enabledExt, pinnedExt]),
    );

    render(<BrowserExtensionsPopover open onClose={vi.fn()} profileId="work" />);

    const dialog = screen.getByRole("dialog", { name: "Extensions" });
    expect(dialog).toHaveAttribute("data-testid", "browser-extensions-popover");
    expect(dialog).toHaveAttribute("data-native-terminal-occlusion", "rect");
    expect(tauriMocks.focusAppWebview).toHaveBeenCalledTimes(1);

    await waitFor(() => {
      expect(screen.getByText("Zeta Pinned")).toBeInTheDocument();
    });

    const rows = screen.getAllByTestId(/^browser-extension-row-/);
    expect(rows.map((row) => row.getAttribute("data-testid"))).toEqual([
      "browser-extension-row-pinned",
      "browser-extension-row-enabled",
      "browser-extension-row-disabled",
    ]);
  });

  it("opens popup, options, or details depending on extension URLs and closes", async () => {
    const popupExt = makeExtension({
      id: "ext-popup",
      name: "Popup Ext",
      popupUrl: "chrome-extension://ext-popup/popup.html",
      optionsUrl: "chrome-extension://ext-popup/options.html",
    });
    const optionsExt = makeExtension({
      id: "ext-options",
      name: "Options Ext",
      popupUrl: null,
      optionsUrl: "chrome-extension://ext-options/options.html",
    });
    const detailsExt = makeExtension({
      id: "ext-details",
      name: "Details Ext",
      popupUrl: null,
      optionsUrl: null,
    });
    extensionMocks.listBrowserExtensions.mockResolvedValue(
      makeListing([popupExt, optionsExt, detailsExt]),
    );

    const onClose = vi.fn();
    render(<BrowserExtensionsPopover open onClose={onClose} profileId="work" />);

    await waitFor(() => {
      expect(screen.getByText("Popup Ext")).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: /^Popup Ext/ }));
    expect(extensionMocks.openBrowserExtensionPage).toHaveBeenCalledWith(
      { kind: "popup", id: "ext-popup" },
      "work",
    );
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByRole("button", { name: /^Options Ext/ }));
    expect(extensionMocks.openBrowserExtensionPage).toHaveBeenCalledWith(
      { kind: "options", id: "ext-options" },
      "work",
    );
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(2));

    fireEvent.click(screen.getByRole("button", { name: /^Details Ext/ }));
    expect(extensionMocks.openBrowserExtensionPage).toHaveBeenCalledWith(
      { kind: "details", id: "ext-details" },
      "work",
    );
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(3));
  });

  it("toggles pin and enabled state via backend helpers", async () => {
    const ext = makeExtension({ id: "ext-1", name: "uBlock", enabled: true, pinned: false });
    const pinnedAfter = { ...ext, pinned: true };
    const disabledAfter = { ...pinnedAfter, enabled: false };

    extensionMocks.listBrowserExtensions.mockResolvedValue(makeListing([ext]));
    extensionMocks.setBrowserExtensionPinned.mockResolvedValue(makeListing([pinnedAfter]));
    extensionMocks.setBrowserExtensionEnabled.mockResolvedValue(makeListing([disabledAfter]));

    render(<BrowserExtensionsPopover open onClose={vi.fn()} profileId="work" />);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Pin uBlock" })).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: "Pin uBlock" }));
    await waitFor(() => {
      expect(extensionMocks.setBrowserExtensionPinned).toHaveBeenCalledWith("ext-1", true, "work");
      expect(screen.getByRole("button", { name: "Unpin uBlock" })).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: "Disable uBlock" }));
    await waitFor(() => {
      expect(extensionMocks.setBrowserExtensionEnabled).toHaveBeenCalledWith("ext-1", false, "work");
      expect(screen.getByRole("button", { name: "Enable uBlock" })).toBeInTheDocument();
    });
  });

  it("closes when Escape is pressed", async () => {
    extensionMocks.listBrowserExtensions.mockResolvedValue(makeListing([]));
    const onClose = vi.fn();

    render(<BrowserExtensionsPopover open onClose={onClose} profileId="work" />);

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("shows a plain sentence on load failure and keeps raw text behind Details", async () => {
    extensionMocks.listBrowserExtensions.mockRejectedValue(new Error("raw extension failure"));

    render(<BrowserExtensionsPopover open onClose={vi.fn()} profileId="work" />);

    const alert = await screen.findByRole("alert");
    expect(alert.querySelector(":scope > span")).toHaveTextContent("Couldn't load extensions.");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("raw extension failure");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("raw extension failure");
    expect(screen.getByTestId("error-detail").closest("details")).not.toHaveAttribute("open");
  });
});
