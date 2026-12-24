import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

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
  it("shows app pairing instructions and no QR or pairing URL when remote access is enabled", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue(relay("wss://relay.example.com"));
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} />);

    expect(
      await screen.findByText(/Open the Ferryx app on your phone and sign in with the same email, or enter this 6-digit code/i),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Pair a device" })).toBeInTheDocument();
    expect(screen.queryByTestId("onboarding-phone-qr")).toBeNull();
    expect(screen.queryByTestId("onboarding-phone-url")).toBeNull();
  });

  it("offers to turn on remote access when it is disabled", async () => {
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

    expect(await screen.findByTestId("onboarding-phone-enable")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Pair a device" })).toBeNull();
  });

  it("shows connected state when already paired", () => {
    render(<PhoneStep paired onPaired={() => {}} />);

    expect(screen.getByTestId("onboarding-phone-connected")).toBeInTheDocument();
  });
});
