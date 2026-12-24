import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { RemoteGatewayStatus } from "../../lib/tauri";
import { PhoneStep, remoteAccessUrl } from "./PhoneStep";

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

describe("remoteAccessUrl", () => {
  it("turns a wss:// relay into the https page a phone can open", () => {
    expect(remoteAccessUrl(relay("wss://relay.example.com/"))).toBe("https://relay.example.com/");
  });

  it("turns a ws:// relay into an http page", () => {
    expect(remoteAccessUrl(relay("ws://127.0.0.1:9000"))).toBe("http://127.0.0.1:9000/");
  });

  it("keeps an https relay as is", () => {
    expect(remoteAccessUrl(relay("https://relay.example.com"))).toBe("https://relay.example.com/");
  });
});

describe("PhoneStep", () => {
  it("sends the phone to account sign-in through a relay and offers no code", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue(relay("wss://relay.example.com"));
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} />);

    expect((await screen.findByTestId("onboarding-phone-url")).textContent).toBe("https://relay.example.com/");
    expect(screen.getByTestId("onboarding-phone-sign-in")).toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Pair a device" })).toBeNull();
  });

  it("offers the local address and a code on the local network", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue({ ...relay("wss://relay.example.com"), mode: "localNetwork", relayUrl: null, localIp: "192.168.0.5" });
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} />);

    expect((await screen.findByTestId("onboarding-phone-url")).textContent).toBe("http://192.168.0.5:43821/pair");
    expect(screen.getByRole("region", { name: "Pair a device" })).toBeInTheDocument();
    expect(screen.queryByTestId("onboarding-phone-sign-in")).toBeNull();
  });
});
