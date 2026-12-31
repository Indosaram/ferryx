import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

const getRemoteStatus = vi.fn();
const listRemoteDevices = vi.fn();
const enableRemoteGateway = vi.fn();
const disableRemoteGateway = vi.fn();
const getDirectAutoTrustStatus = vi.fn();
const setDirectAutoTrustDisabled = vi.fn();

vi.mock("../../lib/tauri", () => ({
  // Returning null hides the agent-control card; it has its own suite (RemoteAccessSection.agentControl.test.tsx).
  getAgentControlSettings: () => Promise.resolve(null),
  getRemoteStatus: () => getRemoteStatus(),
  listRemoteDevices: () => listRemoteDevices(),
  enableRemoteGateway: (req: unknown) => enableRemoteGateway(req),
  disableRemoteGateway: () => disableRemoteGateway(),
  revokeRemoteDevice: () => Promise.resolve(true),
  getDirectAutoTrustStatus: () => getDirectAutoTrustStatus(),
  setDirectAutoTrustDisabled: (disabled: boolean) => setDirectAutoTrustDisabled(disabled),
}));

const { RemoteAccessSection } = await import("./RemoteAccessSection");
const { resetRemoteAccessStateForTests } = await import("./remote/useRemoteAccessState");
const { userFacingError, userFacingCode } = await import("../../lib/userFacingError");
const { SETTINGS_NAV_SECTIONS } = await import("./sections");

const enabledStatus = {
  enabled: true,
  mode: "localNetwork" as const,
  port: 43821,
  boundAddress: null,
  localIp: "192.168.0.5",
  relayUrl: null,
};
const disabledStatus = { ...enabledStatus, enabled: false, mode: "off" as const };
const trustOn = {
  enabled: true,
  disabledBySetting: false,
  disabledByEnv: false,
  pinnedAccountKey: "MCowBQYDK2VwAyEAq1w2e3r4t5y6u7i8o9p0a1s2d3f4g5h6j7k8l9z0x1c=",
};

describe("RemoteAccessSection pairing discoverability (C4-3)", () => {
  beforeEach(() => {
    resetRemoteAccessStateForTests();
    vi.clearAllMocks();
    listRemoteDevices.mockResolvedValue([]);
    getDirectAutoTrustStatus.mockResolvedValue(trustOn);
    enableRemoteGateway.mockResolvedValue(enabledStatus);
  });

  afterEach(() => {
    cleanup();
    resetRemoteAccessStateForTests();
  });

  it("surfaces pairing and the gateway in the Remote settings search keywords", () => {
    const remote = SETTINGS_NAV_SECTIONS.find((section) => section.id === "remote");
    expect(remote).toBeDefined();
    for (const term of ["pairing", "pair", "phone", "gateway", "relay", "this machine"]) {
      expect(remote?.keywords).toContain(term);
    }
  });

  it("renders the gateway toggle and explains the off state with the next pairing step", async () => {
    getRemoteStatus.mockResolvedValue(disabledStatus);
    render(<RemoteAccessSection />);

    const toggle = await screen.findByRole("switch", { name: "Remote Access" });
    expect(toggle).not.toBeChecked();
    expect(screen.getByText(/Turn this on to pair a phone or another device/i)).toBeInTheDocument();
    expect(screen.getByText(/reachable only from itself/i)).toBeInTheDocument();
  });

  it("explains why the key changes and how to verify it under the pinned account key", async () => {
    getRemoteStatus.mockResolvedValue(enabledStatus);
    render(<RemoteAccessSection view="advanced" />);

    await screen.findByTestId("pinned-account-key");
    const guidance = screen.getByTestId("pinned-account-key-guidance");
    expect(guidance).toHaveTextContent(/identity/i);
    expect(guidance).toHaveTextContent(/reinstalled|reset/i);
    expect(guidance).toHaveTextContent(/approve the new key/i);
    expect(guidance).toHaveTextContent(/matches this one/i);
    expect(guidance).toHaveTextContent(/revoke the device/i);
  });

  it("turns the gateway's not-granted 403 into a next action", () => {
    const error = { code: "SESSION_NOT_GRANTED_TO_DEVICE", message: "Forbidden: session is not granted to this device" };
    expect(userFacingCode(error)).toBe("SESSION_NOT_GRANTED_TO_DEVICE");
    const text = userFacingError(error);
    expect(text).toContain("isn't allowed to open that terminal");
    expect(text).toMatch(/approve this device|open the terminal you want to share/);
    expect(text).not.toContain("SESSION_NOT_GRANTED_TO_DEVICE");
    expect(text).not.toContain("Forbidden:");
  });
});
