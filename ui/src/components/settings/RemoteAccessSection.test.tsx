import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// The vitest config supplies a jsdom environment; `bun test` does not. Install one here so a
// single test file is runnable by either runner instead of silently failing on `document`.
if (typeof globalThis.document === "undefined") {
  const { JSDOM } = await import("jsdom");
  const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "http://localhost/" });
  const globals = globalThis as unknown as Record<string, unknown>;
  const domWindow = dom.window as unknown as Record<string, unknown>;
  globals.window = dom.window;
  globals.document = dom.window.document;
  for (const key of Object.getOwnPropertyNames(dom.window)) {
    if (key in globals) continue;
    const value = domWindow[key];
    globals[key] = typeof value === "function" ? value.bind(dom.window) : value;
  }
  globals.navigator = dom.window.navigator;
  globals.PointerEvent = dom.window.MouseEvent;
  globals.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
}

const { act, cleanup, fireEvent, render, screen, waitFor, within } = await import("@testing-library/react");
await import("@testing-library/jest-dom/vitest");

const getRemoteStatus = vi.fn();
const listRemoteDevices = vi.fn();
const getTailscaleStatus = vi.fn();
const enableRemoteGateway = vi.fn();
const disableRemoteGateway = vi.fn();
const revokeRemoteDevice = vi.fn();
const setRemoteDevicePermission = vi.fn();

vi.mock("../../lib/tauri", () => ({
  getRemoteStatus: () => getRemoteStatus(),
  listRemoteDevices: () => listRemoteDevices(),
  getTailscaleStatus: () => getTailscaleStatus(),
  enableRemoteGateway: (req: unknown) => enableRemoteGateway(req),
  disableRemoteGateway: () => disableRemoteGateway(),
  revokeRemoteDevice: (id: string) => revokeRemoteDevice(id),
  listRemoteGrants: () => Promise.resolve([]),
  setRemoteDevicePermission: (id: string, permission: "view" | "control") => setRemoteDevicePermission(id, permission),
  // The agent-control card is covered by RemoteAccessSection.agentControl.test.tsx; null hides it here.
  getAgentControlSettings: () => Promise.resolve(null),
  setAgentControlSettings: vi.fn(),
}));

const { RemoteAccessSection } = await import("./RemoteAccessSection");
const { refreshStatus, resetRemoteAccessStateForTests, useRemoteAccessState } = await import("./remote/useRemoteAccessState");
import type { RemoteGatewayStatus } from "../../lib/tauri";

function deferred<T>() {
  let resolve: (value: T) => void = () => { throw new Error("Deferred promise not initialized"); };
  const promise = new Promise<T>((complete) => { resolve = complete; });
  return { promise, resolve };
}

function GatewayProbe() {
  const state = useRemoteAccessState();
  return <output data-testid="gateway-probe" data-mode={state.status?.mode} data-devices={state.devices.length} data-trust={state.autoTrust?.enabled} />;
}

const enabledStatus = {
  enabled: true,
  mode: "localNetwork" as const,
  port: 43821,
  boundAddress: null,
  localIp: "192.168.0.5",
  relayUrl: null,
};

const disabledStatus = { ...enabledStatus, enabled: false, mode: "off" as const };

const relayStatus = {
  ...enabledStatus,
  mode: "relay" as const,
  relayUrl: "https://relay.ferryx.dev",
  machineId: "desktop-1",
  relayConnected: true,
  controlChannelConnected: true,
};

describe("RemoteAccessSection", () => {
  beforeEach(() => {
    resetRemoteAccessStateForTests();
    vi.clearAllMocks();
    getRemoteStatus.mockResolvedValue(enabledStatus);
    listRemoteDevices.mockResolvedValue([]);
    getTailscaleStatus.mockResolvedValue({
      running: false,
      installed: false,
      selfDns: null,
      tailnetName: null,
    });
    enableRemoteGateway.mockResolvedValue(enabledStatus);
    disableRemoteGateway.mockResolvedValue(disabledStatus);
    revokeRemoteDevice.mockResolvedValue(true);
  });

  afterEach(() => {
    cleanup();
    resetRemoteAccessStateForTests();
    vi.useRealTimers();
  });

  it("offers no pairing code or QR and names the account way to add a phone", async () => {
    getRemoteStatus.mockResolvedValue(relayStatus);
    await act(async () => { render(<RemoteAccessSection />); });
    expect(screen.queryByRole("button", { name: /generate qr|regenerate|pair a device/i })).toBeNull();
    expect(screen.queryByAltText(/pairing qr code/i)).toBeNull();
    expect(screen.getByText(/open the Ferryx app on it and sign in with the same email/i)).toBeInTheDocument();
  });

  it.each([
    ["localNetwork", null, "https://relay.ferryx.dev"],
    ["tailscale", "https://relay.example.com", "https://relay.example.com"],
  ] as const)("in %s mode asks for the relay before a phone is added and switches only on a click", async (mode, saved, target) => {
    getRemoteStatus.mockResolvedValue({ ...enabledStatus, mode, relayUrl: saved });
    enableRemoteGateway.mockResolvedValue({ ...relayStatus, relayUrl: target });
    await act(async () => { render(<RemoteAccessSection />); });
    expect(screen.getByTestId("phone-relay-notice")).toBeInTheDocument();
    expect(screen.queryByTestId("phone-sign-in-hint")).toBeNull();
    expect(enableRemoteGateway).not.toHaveBeenCalled();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /^Switch to/ })); });
    expect(enableRemoteGateway).toHaveBeenCalledTimes(1);
    expect(enableRemoteGateway).toHaveBeenCalledWith({ mode: "relay", relayUrl: target });
    expect(screen.queryByTestId("phone-relay-notice")).toBeNull();
    expect(screen.getByTestId("phone-sign-in-hint")).toBeInTheDocument();
  });

  it("asks for the relay after access was turned on without a relay URL", async () => {
    getRemoteStatus.mockResolvedValue(disabledStatus);
    await act(async () => { render(<RemoteAccessSection />); });
    expect(screen.getByTestId("phone-sign-in-hint")).toHaveTextContent("turn on remote access");
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Remote Access" })); });
    expect(screen.getByTestId("phone-relay-notice")).toBeInTheDocument();
    expect(screen.queryByTestId("phone-sign-in-hint")).toBeNull();
  });

  it("never exposes a manual machine secret or token input", async () => {
    const view = await act(async () => render(<><RemoteAccessSection /><RemoteAccessSection view="advanced" /></>));
    expect(view.container.querySelectorAll("input")).toHaveLength(1);
    expect(view.container.querySelector('input[type="password"], input[name*="secret"], input[name*="token"]')).toBeNull();
    expect(screen.queryByLabelText(/secret|token/i)).toBeNull();
  });

  it("reports local readiness and only reports relay readiness with an active control channel", async () => {
    const local = await act(async () => render(<RemoteAccessSection />));
    expect(screen.getByRole("status")).toHaveTextContent("Local Ready");
    local.unmount();

    getRemoteStatus.mockResolvedValue({ ...relayStatus, controlChannelConnected: false });
    const connecting = await act(async () => render(<RemoteAccessSection />));
    expect(screen.getByRole("status")).toHaveClass("text-status-warning");
    expect(screen.getByRole("status")).not.toHaveClass("text-status-success");
    connecting.unmount();

    getRemoteStatus.mockResolvedValue(relayStatus);
    await act(async () => { render(<RemoteAccessSection />); });
    expect(screen.getByRole("status")).toHaveTextContent("Relay Ready");
  });

  it("does not probe for or display Tailscale detection", async () => {
    render(<RemoteAccessSection />);

    expect(getTailscaleStatus).not.toHaveBeenCalled();
    expect(screen.queryByText("Tailscale Status")).toBeNull();
    expect(screen.queryByText(/not installed/i)).toBeNull();
  });

  it("exposes a single Remote Access master switch with no per-mode selector", async () => {
    render(<RemoteAccessSection />);

    const switches = await screen.findAllByRole("switch");
    expect(switches).toHaveLength(1);
    expect(switches[0]).toHaveAccessibleName("Remote Access");
    expect(screen.queryByRole("radiogroup")).toBeNull();
    expect(screen.queryByRole("radio", { name: "Tailscale" })).toBeNull();
  });

  it("renders a relay / signaling server URL field with the default relay placeholder", async () => {
    render(<RemoteAccessSection view="advanced" />);

    const field = await screen.findByLabelText("Relay / Signaling Server URL");
    expect(field).toHaveAttribute("placeholder", "https://relay.ferryx.dev");

    fireEvent.change(field, { target: { value: "https://relay.example.com" } });
    expect(field).toHaveValue("https://relay.example.com");
  });

  it("sends the typed relay URL when applying a relay URL from Advanced", async () => {
    getRemoteStatus.mockResolvedValue(disabledStatus);

    render(<RemoteAccessSection view="advanced" />);

    const field = await screen.findByLabelText("Relay / Signaling Server URL");
    fireEvent.change(field, { target: { value: "https://relay.example.com" } });
    fireEvent.click(screen.getByRole("button", { name: "Apply relay URL" }));

    await waitFor(() => {
      expect(enableRemoteGateway).toHaveBeenCalledWith({
        mode: "relay",
        relayUrl: "https://relay.example.com",
      });
    });
  });

  it("applies a new relay origin while access is already enabled and restores it on reopen", async () => {
    getRemoteStatus.mockResolvedValue(relayStatus);
    const custom = { ...relayStatus, relayUrl: "https://relay.my-domain.example" };
    enableRemoteGateway.mockResolvedValue(custom);

    const view = render(<RemoteAccessSection view="advanced" />);
    const field = await screen.findByLabelText("Relay / Signaling Server URL");
    fireEvent.change(field, { target: { value: custom.relayUrl } });
    fireEvent.click(screen.getByRole("button", { name: "Apply relay URL" }));

    await waitFor(() => expect(enableRemoteGateway).toHaveBeenCalledWith({
      mode: "relay",
      relayUrl: custom.relayUrl,
    }));
    getRemoteStatus.mockResolvedValue(custom);
    view.unmount();
    render(<RemoteAccessSection view="advanced" />);
    expect(await screen.findByLabelText("Relay / Signaling Server URL")).toHaveValue(custom.relayUrl);
  });

  it("keeps the saved relay unchanged when applying an invalid origin fails", async () => {
    getRemoteStatus.mockResolvedValue(relayStatus);
    enableRemoteGateway.mockRejectedValue(new Error("Insecure public relay forbidden"));
    render(<><RemoteAccessSection /><RemoteAccessSection view="advanced" /></>);
    fireEvent.change(await screen.findByLabelText("Relay / Signaling Server URL"), {
      target: { value: "http://relay.my-domain.example" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Apply relay URL" }));
    const alerts = await screen.findAllByRole("alert");
    expect(alerts).not.toHaveLength(0);
    expect(alerts[0]).toHaveTextContent("Couldn't apply the relay URL.");
    expect(within(alerts[0]).getByTestId("error-detail")).toHaveTextContent("Insecure public relay forbidden");
    expect(screen.getByRole("switch", { name: "Remote Access" })).toBeChecked();
    expect(enableRemoteGateway).toHaveBeenCalledTimes(1);
  });

  it("enables local-network mode when the relay URL is left empty", async () => {
    getRemoteStatus.mockResolvedValue(disabledStatus);

    render(<RemoteAccessSection />);

    fireEvent.click(await screen.findByRole("switch", { name: "Remote Access" }));

    await waitFor(() => {
      expect(enableRemoteGateway).toHaveBeenCalledWith({
        mode: "localNetwork",
      });
    });
  });

  // Test C (C8a): make enableRemoteGateway reject with new Error("gateway boom"), start from a disabled status, toggle the Remote Access switch on, and assert a node with role="alert" containing "gateway boom" appears.
  it("displays an alert when enabling the remote gateway fails", async () => {
    getRemoteStatus.mockResolvedValue(disabledStatus);
    enableRemoteGateway.mockRejectedValue(new Error("gateway boom"));

    render(<RemoteAccessSection />);

    const toggle = await screen.findByRole("switch", { name: "Remote Access" });
    expect(toggle).not.toBeChecked();

    fireEvent.click(toggle);

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Couldn't update remote access.");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("gateway boom");
  });

  it("displays an alert when revoking a device fails", async () => {
    listRemoteDevices.mockResolvedValue([
      {
        id: "dev-test-1",
        name: "Test Phone",
        permission: "control",
        createdAt: Date.now(),
        lastSeenAt: Date.now(),
        revoked: false,
      },
    ]);
    revokeRemoteDevice.mockRejectedValue(new Error("revoke boom"));

    render(<RemoteAccessSection />);

    const revokeBtn = await screen.findByRole("button", { name: "Revoke device Test Phone" });
    fireEvent.click(revokeBtn);

    const confirmBtn = await screen.findByRole("button", { name: "Confirm revoke Test Phone" });
    fireEvent.click(confirmBtn);

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Couldn't revoke the device.");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("revoke boom");
  });

  it("revokes a paired device after confirmation", async () => {
    listRemoteDevices.mockResolvedValue([
      {
        id: "dev-test-2",
        name: "Kitchen iPad",
        permission: "view",
        createdAt: Date.now(),
        lastSeenAt: 0,
        revoked: false,
      },
    ]);

    render(<RemoteAccessSection />);

    fireEvent.click(await screen.findByRole("button", { name: "Revoke device Kitchen iPad" }));
    fireEvent.click(await screen.findByRole("button", { name: "Confirm revoke Kitchen iPad" }));

    await waitFor(() => expect(revokeRemoteDevice).toHaveBeenCalledWith("dev-test-2"));
  });

  it("states loopback reach and relay exposure in the Access card", async () => {
    getRemoteStatus.mockResolvedValue({ ...enabledStatus, boundAddress: "127.0.0.1:43821", bindScope: "loopback", publicExposure: false });
    render(<RemoteAccessSection view="advanced" />);
    const reach = await screen.findByTestId("access-fact-reach");
    await waitFor(() => expect(reach).toHaveAttribute("data-scope", "loopback"));
    expect(reach).toHaveTextContent("this computer only");
    cleanup();

    getRemoteStatus.mockResolvedValue({ ...relayStatus, bindScope: "relay", publicExposure: true });
    render(<RemoteAccessSection view="advanced" />);
    const exposure = await screen.findByTestId("access-fact-exposure");
    await waitFor(() => expect(exposure).toHaveAttribute("data-exposed", "true"));
    expect(exposure).toHaveTextContent("via relay");
  });

  it("changes a paired device to Watch only from its role control", async () => {
    const phone = { id: "dev-phone", name: "Phone", permission: "control", accessScope: "mirror", createdAt: 0, lastSeenAt: 0, revoked: false };
    listRemoteDevices.mockResolvedValue([phone]);
    setRemoteDevicePermission.mockResolvedValue({ ...phone, permission: "view" });
    render(<RemoteAccessSection />);

    const watchOnly = await screen.findByRole("tab", { name: "Watch only for Phone" });
    expect(screen.getByRole("tab", { name: "Can type for Phone" })).toHaveAttribute("aria-selected", "true");
    fireEvent.click(watchOnly);

    await waitFor(() => expect(setRemoteDevicePermission).toHaveBeenCalledWith("dev-phone", "view"));
    await waitFor(() => expect(screen.getByRole("tab", { name: "Watch only for Phone" })).toHaveAttribute("aria-selected", "true"));
    expect(screen.getByTestId("device-access-scope")).toHaveAttribute("data-scope", "mirror");
  });

  it("shares one initial fetch and synchronizes diagnostics when the gateway changes", async () => {
    // Given two consumers sharing the same gateway.
    getRemoteStatus.mockResolvedValue(disabledStatus);
    const view = await act(async () => render(<><RemoteAccessSection /><RemoteAccessSection detailsOnly /><GatewayProbe /></>));
    expect(getRemoteStatus).toHaveBeenCalledTimes(1);
    expect(listRemoteDevices).toHaveBeenCalledTimes(1);
    // When the full section enables access.
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Remote Access" })); });
    // Then the diagnostics view observes the same snapshot without duplicating the Access card on This machine.
    expect(screen.getByRole("switch", { name: "Remote Access" })).toBeChecked();
    expect(screen.getByTestId("gateway-probe")).toHaveAttribute("data-mode", "localNetwork");
    expect(view.container.querySelectorAll('[data-scope="loopback"]')).toHaveLength(1);
  });

  it("deduplicates focus refreshes and removes the focus listener when the last consumer unmounts", async () => {
    // Given two mounted consumers and a deferred focus response.
    const view = await act(async () => render(<><RemoteAccessSection /><RemoteAccessSection detailsOnly /></>));
    const response = deferred<RemoteGatewayStatus>();
    getRemoteStatus.mockReturnValue(response.promise);
    // When focus fires twice before the response completes.
    await act(async () => { window.dispatchEvent(new Event("focus")); window.dispatchEvent(new Event("focus")); });
    // Then there is one focus request, and none after teardown.
    expect(getRemoteStatus).toHaveBeenCalledTimes(2);
    await act(async () => { response.resolve(enabledStatus); await response.promise; });
    view.unmount();
    window.dispatchEvent(new Event("focus"));
    expect(getRemoteStatus).toHaveBeenCalledTimes(2);
  });

  it("keeps a newer gateway mutation when an older focus refresh resolves", async () => {
    // Given a disabled gateway with an older refresh in flight.
    getRemoteStatus.mockResolvedValue(disabledStatus);
    await act(async () => { render(<><RemoteAccessSection /><GatewayProbe /></>); });
    const stale = deferred<RemoteGatewayStatus>();
    getRemoteStatus.mockReturnValueOnce(stale.promise);
    let pending: Promise<void> = Promise.resolve();
    act(() => { pending = refreshStatus(); });
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Remote Access" })); });
    // When the older disabled response arrives after the enable mutation.
    await act(async () => { stale.resolve(disabledStatus); await pending; });
    // Then neither consumer rolls back to off.
    expect(screen.getByRole("switch", { name: "Remote Access" })).toBeChecked();
    expect(screen.getByTestId("gateway-probe")).toHaveAttribute("data-mode", "localNetwork");
  });

  it.each(["", "https://draft.example"])("preserves the relay draft %j when a background refresh changes the saved URL", async (draft) => {
    // Given an edited (including cleared) relay field.
    getRemoteStatus.mockResolvedValue(relayStatus);
    await act(async () => { render(<RemoteAccessSection view="advanced" />); });
    fireEvent.change(screen.getByLabelText("Relay / Signaling Server URL"), { target: { value: draft } });
    getRemoteStatus.mockResolvedValue({ ...relayStatus, relayUrl: "https://elsewhere.example" });
    // When a focus refresh completes.
    await act(async () => { await refreshStatus(); });
    // Then the local draft is unchanged.
    expect(screen.getByLabelText("Relay / Signaling Server URL")).toHaveValue(draft);
  });

  it("keeps local-network mode on re-enable when a saved relay URL remains", async () => {
    // Given a relay gateway explicitly switched to local access.
    getRemoteStatus.mockResolvedValue(relayStatus);
    enableRemoteGateway.mockResolvedValue({ ...enabledStatus, relayUrl: relayStatus.relayUrl });
    await act(async () => { render(<RemoteAccessSection />); });
    await act(async () => { fireEvent.click(screen.getByRole("tab", { name: "Local network" })); });
    expect(enableRemoteGateway).toHaveBeenLastCalledWith({ mode: "localNetwork" });
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Remote Access" })); });
    enableRemoteGateway.mockClear();
    // When access is re-enabled with the saved URL still displayed.
    await act(async () => { fireEvent.click(screen.getByRole("switch", { name: "Remote Access" })); });
    // Then the selected mode remains localNetwork, not relay.
    expect(enableRemoteGateway).toHaveBeenCalledWith(expect.objectContaining({ mode: "localNetwork" }));
  });

  it.each(["status", "devices"])("retries a failed %s request inline", async (failure) => {
    // Given one failed gateway query.
    if (failure === "status") getRemoteStatus.mockRejectedValueOnce(new Error("offline"));
    else listRemoteDevices.mockRejectedValueOnce(new Error("offline"));
    await act(async () => { render(<RemoteAccessSection />); });
    expect(screen.getByRole("alert")).toBeInTheDocument();
    // When Retry is clicked.
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Retry" })); });
    // Then both queries refresh and the error clears without reopening Settings.
    expect(getRemoteStatus).toHaveBeenCalledTimes(2);
    expect(listRemoteDevices).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("does not poll without a focus event", async () => {
    // Given a mounted section.
    vi.useFakeTimers();
    await act(async () => { render(<RemoteAccessSection />); });
    // When time advances without a focus event.
    await act(async () => { await vi.advanceTimersByTimeAsync(9000); });
    // Then only the initial fetch ran.
    expect(listRemoteDevices).toHaveBeenCalledTimes(1);
  });
});
