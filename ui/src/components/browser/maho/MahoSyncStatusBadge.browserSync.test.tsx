import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { BrowserSyncStatus } from "../../../lib/browserSync";
import { createBrowserStore, DEFAULT_SPACE_ID } from "../../../state/browserStore";
import { MahoBrowserSidebar } from "./MahoBrowserSidebar";
import { MahoLibraryMode } from "./MahoLibraryMode";
import { MahoSyncStatusBadge } from "./MahoSyncStatusBadge";

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => false,
  invoke: vi.fn().mockResolvedValue(null),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn().mockResolvedValue(() => undefined),
}));

vi.mock("../../../lib/nativeMenu", () => ({
  openNativePopupMenu: vi.fn().mockResolvedValue(() => undefined),
}));

const syncedStatus: BrowserSyncStatus = {
  signedIn: true,
  enabled: true,
  hasKey: true,
  accountId: "acct-1",
  deviceId: "dev-1",
  deviceName: "Laptop",
  lastSyncAt: 1_700_000_000_000,
  lastError: null,
  state: "synced",
};

describe("MahoSyncStatusBadge and sidebar sync attention", () => {
  afterEach(cleanup);

  it("renders nothing when sync is synced or intentionally disabled", () => {
    const { container, rerender } = render(<MahoSyncStatusBadge status={syncedStatus} />);
    expect(container.firstChild).toBeNull();

    rerender(<MahoSyncStatusBadge status={{ ...syncedStatus, enabled: false, state: "disabled", optedOut: true }} />);
    expect(container.firstChild).toBeNull();

    rerender(<MahoSyncStatusBadge status={null} />);
    expect(container.firstChild).toBeNull();
  });

  it("renders compact attention status when signedOut, needsKey, or offline and opens settings on click", () => {
    const onOpenSettings = vi.fn();
    const { rerender } = render(
      <MahoSyncStatusBadge
        status={{ ...syncedStatus, signedIn: false, enabled: false, hasKey: false, state: "signedOut" }}
        onOpenSettings={onOpenSettings}
      />,
    );
    const signedOutBtn = screen.getByTestId("maho-sync-status");
    expect(signedOutBtn).toHaveAttribute("data-sync-attention", "signedOut");
    expect(signedOutBtn).toHaveTextContent("Not signed in");
    fireEvent.click(signedOutBtn);
    expect(onOpenSettings).toHaveBeenCalledWith("account");

    rerender(
      <MahoSyncStatusBadge
        status={{ ...syncedStatus, enabled: false, hasKey: false, state: "needsKey" }}
        onOpenSettings={onOpenSettings}
      />,
    );
    const needsKeyBtn = screen.getByTestId("maho-sync-status");
    expect(needsKeyBtn).toHaveAttribute("data-sync-attention", "needsKey");
    expect(needsKeyBtn).toHaveTextContent("Sync needs key");
    fireEvent.click(needsKeyBtn);
    expect(onOpenSettings).toHaveBeenCalledWith("browser");

    rerender(
      <MahoSyncStatusBadge
        status={{ ...syncedStatus, state: "offline" }}
        onOpenSettings={onOpenSettings}
      />,
    );
    const offlineBtn = screen.getByTestId("maho-sync-status");
    expect(offlineBtn).toHaveAttribute("data-sync-attention", "offline");
    expect(offlineBtn).toHaveTextContent("Sync offline");
  });

  it("integrates into MahoBrowserSidebar (hidden when synced, visible when attention needed) and renders registry refusal + device-local Agents group", () => {
    const store = createBrowserStore({ storage: null, now: () => 1_700_000_000_000 });
    store.setState((prev) => ({
      ...prev,
      lastRegistryError: { code: "TAB_CLOSED", message: "That tab was already closed.", at: 1_700_000_000_000 },
      agentTabs: [
        {
          tabId: "agent-1",
          browserId: "headless-1",
          owner: "headless",
          state: "live",
          url: "https://ci.example/run/42",
          title: "CI Run 42",
          updatedAt: 1_700_000_000_000,
        },
      ],
    }));

    const { rerender } = render(<MahoBrowserSidebar store={store} scheme="dark" syncStatus={syncedStatus} />);
    expect(screen.queryByTestId("maho-sync-status")).toBeNull();
    expect(screen.getByTestId("maho-agent-tabs-group")).toHaveTextContent("CI Run 42");
    expect(screen.getByTestId("maho-registry-error")).toHaveTextContent("That tab was already closed.");

    fireEvent.click(screen.getByRole("button", { name: "Dismiss sync error" }));
    expect(screen.queryByTestId("maho-registry-error")).toBeNull();

    rerender(
      <MahoBrowserSidebar
        store={store}
        scheme="dark"
        syncStatus={{ ...syncedStatus, state: "offline" }}
      />,
    );
    expect(screen.getByTestId("maho-sync-status")).toHaveAttribute("data-sync-attention", "offline");
  });

  it("labels remotely closed archive rows with 'Closed on <machine>' in MahoLibraryMode", () => {
    const store = createBrowserStore({ storage: null, now: () => 1_700_000_000_000 });
    store.setState((prev) => ({
      ...prev,
      archive: [
        {
          tab: {
            browserId: "tab-remote",
            tabId: "tab-remote",
            spaceId: DEFAULT_SPACE_ID,
            url: "https://docs.example.com/guide",
            title: "Sync Guide",
            section: "today",
            order: 0,
            lastActiveAt: 1_700_000_000_000,
          },
          archivedAt: 1_700_000_000_000,
          reason: "remote-closed",
          closedOnMachine: "Mac Studio",
        },
      ],
    }));

    render(<MahoLibraryMode store={store} defaultCategory="archive" />);
    expect(screen.getByText(/Closed on Mac Studio/)).toBeInTheDocument();
  });
});
