import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { DEFAULT_RELAY_ORIGIN } from "../../lib/pairedHostInventory";
import type { RemoteGatewayStatus } from "../../lib/tauri";
import { PhoneStep } from "./PhoneStep";

const remoteCalls = vi.hoisted(() => ({
  getRemoteStatus: vi.fn(),
  listRemoteDevices: vi.fn(),
  enableRemoteGateway: vi.fn(),
}));

vi.mock("../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/tauri")>()),
  ...remoteCalls,
}));

const relay = (relayUrl: string): RemoteGatewayStatus => ({
  enabled: true,
  mode: "relay",
  port: 43821,
  boundAddress: null,
  localIp: null,
  relayUrl,
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("PhoneStep", () => {
  it("sends the phone to the app and account sign-in, without a code, QR or address", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue(relay("wss://relay.example.com"));
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} />);

    expect(await screen.findByTestId("onboarding-phone-sign-in")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Pair a device" })).toBeNull();
    expect(screen.queryByTestId("onboarding-phone-qr")).toBeNull();
    expect(screen.queryByTestId("onboarding-phone-url")).toBeNull();
  });

  it("turns remote access on through the default relay when none is configured", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue({
      enabled: false,
      mode: "off",
      port: 43821,
      boundAddress: null,
      localIp: null,
      relayUrl: null,
    });
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} />);

    remoteCalls.enableRemoteGateway.mockResolvedValue(relay(DEFAULT_RELAY_ORIGIN));
    fireEvent.click(await screen.findByTestId("onboarding-phone-enable"));

    expect(await screen.findByTestId("onboarding-phone-sign-in")).toBeInTheDocument();
    expect(remoteCalls.enableRemoteGateway).toHaveBeenCalledWith({ mode: "relay", relayUrl: DEFAULT_RELAY_ORIGIN });
  });

  it("shows connected state when already paired", () => {
    render(<PhoneStep paired onPaired={() => {}} />);

    expect(screen.getByTestId("onboarding-phone-connected")).toBeInTheDocument();
  });
});
