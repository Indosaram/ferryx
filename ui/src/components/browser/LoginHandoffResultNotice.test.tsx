import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("sonner", () => ({
  toast: { success: vi.fn(), error: vi.fn(), info: vi.fn(), message: vi.fn() },
}));

import {
  BROWSER_LOGIN_HANDOFF_CAPABILITY,
  listSendLoginTargets,
  type LoginHandoffResult,
} from "../../lib/browserLoginHandoff";
import type { BrowserStoreTab } from "../../state/browserStore";
import type { HostEndpoint } from "../../state/remoteHostStore";
import { LoginHandoffResultNotice } from "./LoginHandoffResultNotice";
import { buildMahoTabContextMenuItems } from "./maho/mahoTabContextMenu";

function makeTab(overrides: Partial<BrowserStoreTab> = {}): BrowserStoreTab {
  return {
    browserId: "tab-1",
    tabId: "tab-1",
    spaceId: "space-default",
    profileId: "default",
    url: "https://app.example.com/dashboard",
    title: "Example App",
    section: "today",
    order: 0,
    lastActiveAt: 1000,
    ...overrides,
  };
}

function makeHost(overrides: Partial<HostEndpoint> = {}): HostEndpoint {
  return {
    hostId: "https://relay.test/host/dev-studio",
    machineId: "dev-studio",
    name: "Mac Studio",
    displayName: "Mac Studio",
    address: "https://relay.test",
    transport: "relay",
    authStatus: "paired",
    grantScope: "machine",
    online: true,
    generation: "1",
    ...overrides,
  };
}

describe("LoginHandoffResultNotice and context menu wiring", () => {
  afterEach(() => {
    cleanup();
  });

  it("renders 'Use this login on <machine>' in context menu for normal tabs and hides it for private tabs", () => {
    const onSendLogin = vi.fn();
    const targets = [
      { machineId: "dev-studio", machineName: "Mac Studio", hostId: "https://relay.test/host/dev-studio" },
      { machineId: "dev-linux", machineName: "Omarchy Box", hostId: "https://relay.test/host/dev-linux" },
    ];

    const normalItems = buildMahoTabContextMenuItems({
      tab: makeTab(),
      attachment: null,
      syncedActions: {
        sendLoginTargets: targets,
        onSendLoginToMachine: onSendLogin,
      },
    });
    expect(
      normalItems.some(
        (item) => item.kind === "item" && item.label === "Use this login on Mac Studio",
      ),
    ).toBe(true);
    expect(
      normalItems.some(
        (item) => item.kind === "item" && item.label === "Use this login on Omarchy Box",
      ),
    ).toBe(true);

    // Private flag hides send-login menu entries.
    const privateFlagItems = buildMahoTabContextMenuItems({
      tab: makeTab({ private: true }),
      attachment: null,
      syncedActions: {
        sendLoginTargets: targets,
        onSendLoginToMachine: onSendLogin,
      },
    });
    expect(
      privateFlagItems.some(
        (item) => item.kind === "item" && item.label.startsWith("Use this login on"),
      ),
    ).toBe(false);

    // Private profileId also hides send-login menu entries even when `private` is unset.
    const privateProfileItems = buildMahoTabContextMenuItems({
      tab: makeTab({ private: undefined, profileId: "private" }),
      attachment: null,
      syncedActions: {
        sendLoginTargets: targets,
        onSendLoginToMachine: onSendLogin,
      },
    });
    expect(
      privateProfileItems.some(
        (item) => item.kind === "item" && item.label.startsWith("Use this login on"),
      ),
    ).toBe(false);
  });

  it("renders refused outcome with both 'View live on <machine>' and 'Sign in with Vault' buttons and invokes handlers", () => {
    const onViewLive = vi.fn();
    const onSignInWithVault = vi.fn();
    const onDismiss = vi.fn();

    const refusedResult: LoginHandoffResult = {
      outcome: "refused",
      registrableDomain: "example.com",
      profileId: "work",
      tabId: "tab-1",
      browserId: "remote-tab-7",
      message: "Target could not reuse this login (device-bound or rejected session)",
      offerLiveView: true,
      offerVaultSignIn: true,
    };

    render(
      <LoginHandoffResultNotice
        machineName="Mac Studio"
        result={refusedResult}
        onViewLiveOnMachine={onViewLive}
        onSignInWithVault={onSignInWithVault}
        onDismiss={onDismiss}
      />,
    );

    const notice = screen.getByTestId("login-handoff-result-notice");
    expect(notice).toHaveAttribute("data-outcome", "refused");
    expect(notice).toHaveTextContent(
      "Mac Studio could not reuse this login (device-bound session)",
    );

    const viewLiveBtn = screen.getByTestId("login-handoff-view-live");
    expect(viewLiveBtn).toHaveTextContent("View live on Mac Studio");
    fireEvent.click(viewLiveBtn);
    expect(onViewLive).toHaveBeenCalledTimes(1);

    const vaultBtn = screen.getByTestId("login-handoff-sign-in-vault");
    expect(vaultBtn).toHaveTextContent("Sign in with Vault");
    fireEvent.click(vaultBtn);
    expect(onSignInWithVault).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByTestId("login-handoff-dismiss"));
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("renders works and unknown outcomes cleanly without refusal buttons", () => {
    const worksResult: LoginHandoffResult = {
      outcome: "works",
      registrableDomain: "example.com",
      profileId: "default",
      message: "Login transferred and active on target",
      offerLiveView: false,
      offerVaultSignIn: false,
    };
    const { rerender } = render(
      <LoginHandoffResultNotice
        machineName="Mac Studio"
        result={worksResult}
        onViewLiveOnMachine={vi.fn()}
        onSignInWithVault={vi.fn()}
      />,
    );

    expect(screen.getByTestId("login-handoff-result-notice")).toHaveTextContent(
      "Login sent to Mac Studio and active",
    );
    expect(screen.queryByTestId("login-handoff-view-live")).toBeNull();
    expect(screen.queryByTestId("login-handoff-sign-in-vault")).toBeNull();

    const unknownResult: LoginHandoffResult = {
      outcome: "unknown",
      registrableDomain: "example.com",
      profileId: "default",
      message: "Login transferred; target sign-in status could not be confirmed",
      offerLiveView: false,
      offerVaultSignIn: false,
    };
    rerender(
      <LoginHandoffResultNotice
        machineName="Mac Studio"
        result={unknownResult}
        onViewLiveOnMachine={vi.fn()}
        onSignInWithVault={vi.fn()}
      />,
    );
    expect(screen.getByTestId("login-handoff-result-notice")).toHaveTextContent(
      "Login sent to Mac Studio (status unknown)",
    );
    expect(screen.queryByTestId("login-handoff-view-live")).toBeNull();
    expect(screen.queryByTestId("login-handoff-sign-in-vault")).toBeNull();
  });

  it("listSendLoginTargets filters to online paired machine hosts advertising browserLoginHandoffV1", async () => {
    const hosts: HostEndpoint[] = [
      makeHost({
        hostId: "https://relay.test/host/studio",
        machineId: "studio",
        displayName: "Mac Studio",
        name: "Mac Studio",
        online: true,
        grantScope: "machine",
      }),
      makeHost({
        hostId: "https://relay.test/host/legacy",
        machineId: "legacy",
        displayName: "Old Linux",
        name: "Old Linux",
        online: true,
        grantScope: "machine",
      }),
      makeHost({
        hostId: "https://relay.test/host/offline",
        machineId: "offline",
        displayName: "Offline Box",
        name: "Offline Box",
        online: false,
        grantScope: "machine",
      }),
      makeHost({
        hostId: "https://relay.test/host/phone",
        machineId: "phone",
        displayName: "iPhone",
        name: "iPhone",
        online: true,
        grantScope: "mirror",
      }),
    ];

    const getCapabilities = vi.fn(async (host: HostEndpoint) => {
      if (host.machineId === "studio") {
        return ["browserRemoteV1", BROWSER_LOGIN_HANDOFF_CAPABILITY];
      }
      return ["browserRemoteV1"];
    });

    const targets = await listSendLoginTargets(hosts, { getCapabilities });
    expect(targets).toEqual([
      {
        machineId: "studio",
        machineName: "Mac Studio",
        hostId: "https://relay.test/host/studio",
      },
    ]);
    expect(getCapabilities).toHaveBeenCalledTimes(2);
  });
});
