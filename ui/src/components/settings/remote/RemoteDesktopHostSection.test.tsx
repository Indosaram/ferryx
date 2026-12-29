import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const { invoke, listeners, macHost } = vi.hoisted(() => ({
  invoke: vi.fn(),
  listeners: new Map<string, (event: { payload: unknown }) => void>(),
  macHost: { value: false },
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke, isTauri: () => true, Channel: class {} }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    listeners.set(name, handler);
    return () => listeners.delete(name);
  }),
}));

vi.mock("../../../lib/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/platform")>()),
  isMacHost: () => macHost.value,
}));

import { __resetRdSupportedForTests, type RdHostMicState, type RdHostState } from "../../../lib/remoteDesktop";
import { micDriverSteps, RemoteDesktopConsentDialog, RemoteDesktopHostSection } from "./RemoteDesktopHostSection";
import fixtures from "../../../devtools/fixtures/rd-host-mic-states.json";

const baseState: RdHostState = {
  enabled: false, running: false, allowInput: false, allowClipboard: false, sessions: [], pending: [], error: null,
};

const readyMic: RdHostMicState = {
  sink: "ready",
  activeGuests: [],
  installedVersion: 1,
  bundledVersion: 1,
  installable: true,
  notice: null,
  daemonOutdated: false,
};

/** The backend's answer to each host command; `cmd_rd_host_set` echoes the sent settings. */
function serveHost(state: RdHostState, overrides: Record<string, (args?: Record<string, unknown>) => unknown> = {}) {
  invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
    if (command === "cmd_rd_supported") return true;
    if (command in overrides) return overrides[command](args);
    if (command === "cmd_rd_host_state") return state;
    if (command === "cmd_rd_host_set") return { ...state, ...args };
    if (command === "cmd_remote_devices") return [];
    return undefined;
  });
}

afterEach(() => {
  cleanup();
  invoke.mockReset();
  listeners.clear();
  macHost.value = false;
  __resetRdSupportedForTests();
});

describe("RemoteDesktopHostSection", () => {
  it("keeps the microphone switch on and says why when turning it off failed", async () => {
    serveHost({ ...baseState, enabled: true, running: true, allowMicrophone: true, mic: readyMic }, {
      cmd_rd_host_set: () => {
        throw { code: "RD_HOST_MIC_REVOKE_FAILED", message: "The microphone was not turned off.", details: {} };
      },
    });
    render(<RemoteDesktopHostSection />);
    const microphone = await screen.findByRole("switch", { name: "Allow microphone" });
    fireEvent.click(microphone);
    expect(await screen.findByRole("alert")).toHaveTextContent("The microphone was not turned off.");
    expect(microphone).toBeChecked();
  });

  it("does not grant the microphone again when another switch changes after turning it off failed", async () => {
    let state: RdHostState = { ...baseState, enabled: true, running: true, allowMicrophone: true, mic: readyMic };
    serveHost(state, {
      cmd_rd_host_state: () => state,
      cmd_rd_host_set: (args) => {
        // The host saves the change, but its service keeps the microphone on.
        state = { ...state, ...args, allowMicrophone: true };
        throw { code: "RD_HOST_MIC_REVOKE_FAILED", message: "The microphone was not turned off.", details: {} };
      },
    });
    render(<RemoteDesktopHostSection />);
    fireEvent.click(await screen.findByRole("switch", { name: "Allow microphone" }));
    await screen.findByRole("alert");
    const input = screen.getByRole("switch", { name: "Allow input" });
    await waitFor(() => expect(input).toBeEnabled());
    fireEvent.click(input);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: true,
        allowClipboard: false,
        allowMicrophone: false,
      }),
    );
    // The input change was saved, so its switch follows even though the call failed.
    await waitFor(() => expect(input).toBeChecked());
    expect(screen.getByRole("switch", { name: "Allow microphone" })).toBeChecked();
    expect(screen.getByRole("alert")).toHaveTextContent("The microphone was not turned off.");
  });

  it("does not bring back a microphone revoked in another copy of the card", async () => {
    let state: RdHostState = { ...baseState, enabled: true, running: true, allowMicrophone: true, mic: readyMic };
    serveHost(state, {
      cmd_rd_host_state: () => state,
      cmd_rd_host_set: (args) => (state = { ...state, ...args }),
    });
    render(<><RemoteDesktopHostSection /><RemoteDesktopHostSection /></>);
    await waitFor(() => expect(screen.getAllByRole("switch", { name: "Allow microphone" })).toHaveLength(2));
    fireEvent.click(screen.getAllByRole("switch", { name: "Allow microphone" })[0]);
    await waitFor(() => expect(screen.getAllByRole("switch", { name: "Allow microphone" })[0]).not.toBeChecked());
    // Nothing told the second card.
    expect(screen.getAllByRole("switch", { name: "Allow microphone" })[1]).toBeChecked();
    fireEvent.click(screen.getAllByRole("switch", { name: "Allow input" })[1]);
    await waitFor(() => expect(state.allowInput).toBe(true));
    expect(state.allowMicrophone).toBe(false);
    await waitFor(() => expect(screen.getAllByRole("switch", { name: "Allow microphone" })[1]).not.toBeChecked());
  });

  it.each([
    ["off", true],
    ["on", false],
  ])("turning the microphone %s keeps input off when another copy of the card turned it off", async (_name, granted) => {
    let state: RdHostState = {
      ...baseState, enabled: true, running: true, allowInput: true, allowMicrophone: granted, mic: readyMic,
    };
    serveHost(state, {
      cmd_rd_host_state: () => state,
      cmd_rd_host_set: (args) => (state = { ...state, ...args }),
    });
    render(<><RemoteDesktopHostSection /><RemoteDesktopHostSection /></>);
    await waitFor(() => expect(screen.getAllByRole("switch", { name: "Allow input" })).toHaveLength(2));
    fireEvent.click(screen.getAllByRole("switch", { name: "Allow input" })[0]);
    await waitFor(() => expect(state.allowInput).toBe(false));
    // Nothing told the second card.
    expect(screen.getAllByRole("switch", { name: "Allow input" })[1]).toBeChecked();
    fireEvent.click(screen.getAllByRole("switch", { name: "Allow microphone" })[1]);
    await waitFor(() => expect(state.allowMicrophone).toBe(!granted));
    expect(state.allowInput).toBe(false);
  });

  it("turns the microphone off even when the host's state does not arrive", async () => {
    const state: RdHostState = { ...baseState, enabled: true, running: true, allowMicrophone: true, mic: readyMic };
    let answers = true;
    serveHost(state, { cmd_rd_host_state: () => (answers ? state : new Promise(() => undefined)) });
    render(<RemoteDesktopHostSection />);
    const microphone = await screen.findByRole("switch", { name: "Allow microphone" });
    answers = false;
    vi.useFakeTimers();
    try {
      fireEvent.click(microphone);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_000);
      });
    } finally {
      vi.useRealTimers();
    }
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: false,
        allowClipboard: false,
        allowMicrophone: false,
      }),
    );
  });

  it("keeps a microphone granted elsewhere after it was turned off here", async () => {
    let state: RdHostState = { ...baseState, enabled: true, running: true, allowMicrophone: true, mic: readyMic };
    serveHost(state, {
      cmd_rd_host_state: () => state,
      cmd_rd_host_set: (args) => (state = { ...state, ...args }),
    });
    render(<RemoteDesktopHostSection />);
    const microphone = await screen.findByRole("switch", { name: "Allow microphone" });
    await waitFor(() => expect(listeners.has("rd-host-mic")).toBe(true));
    fireEvent.click(microphone);
    await waitFor(() => expect(microphone).not.toBeChecked());
    state = { ...state, allowMicrophone: true };
    act(() => listeners.get("rd-host-mic")?.({ payload: { activeGuests: [] } }));
    await waitFor(() => expect(microphone).toBeChecked());
    const input = screen.getByRole("switch", { name: "Allow input" });
    await waitFor(() => expect(input).toBeEnabled());
    fireEvent.click(input);
    await waitFor(() => expect(state.allowInput).toBe(true));
    expect(state.allowMicrophone).toBe(true);
  });

  it("renders nothing when the build does not support remote desktop", async () => {
    invoke.mockImplementation(async (command: string) => (command === "cmd_rd_supported" ? false : baseState));
    render(<RemoteDesktopHostSection />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_supported"));
    expect(screen.queryByTestId("remote-desktop-host-section")).toBeNull();
  });

  it("shows toggles and sessions, and sends the full settings on change", async () => {
    invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "cmd_rd_supported") return true;
      if (command === "cmd_rd_host_state") return { ...baseState, sessions: [{ sessionId: "s1", clientName: "Laptop" }] };
      if (command === "cmd_rd_host_set") return { ...baseState, ...args, running: true };
      return undefined;
    });
    render(<RemoteDesktopHostSection />);
    expect(await screen.findByText("Laptop")).toBeInTheDocument();
    // Dependent switches stay collapsed while hosting is off.
    expect(screen.queryByRole("switch", { name: "Allow input" })).toBeNull();
    fireEvent.click(screen.getByRole("switch", { name: "Allow remote desktop" }));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: false,
        allowClipboard: false,
        allowMicrophone: false,
      }),
    );
    expect(await screen.findByText("Hosting is running.")).toBeInTheDocument();
    expect(screen.getByRole("switch", { name: "Allow input" })).toBeEnabled();
  });
});

describe("RemoteDesktopHostSection microphone", () => {
  it("keeps the microphone grant off by default and sends it only when the owner turns it on", async () => {
    serveHost({ ...baseState, enabled: true, running: true, allowMicrophone: false, mic: readyMic });
    render(<RemoteDesktopHostSection />);
    const grant = await screen.findByRole("switch", { name: "Allow microphone" });
    await waitFor(() => expect(grant).toBeEnabled());
    expect(grant).not.toBeChecked();
    expect(screen.getByText("Viewers cannot talk into this machine until you allow the microphone.")).toBeInTheDocument();
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_host_set", expect.anything());
    fireEvent.click(grant);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: false,
        allowClipboard: false,
        allowMicrophone: true,
      }),
    );
    await waitFor(() => expect(screen.getByRole("switch", { name: "Allow microphone" })).toBeChecked());
  });

  it("treats a backend without the grant field as microphone off", async () => {
    serveHost({ ...baseState, enabled: true, running: true, mic: readyMic });
    render(<RemoteDesktopHostSection />);
    fireEvent.click(await screen.findByRole("switch", { name: "Allow input" }));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: true,
        allowClipboard: false,
        allowMicrophone: false,
      }),
    );
  });

  it("disables the grant and asks for a service update when the daemon predates microphones", async () => {
    serveHost({
      ...baseState,
      enabled: true,
      running: true,
      mic: {
        ...readyMic,
        sink: "unsupported",
        installedVersion: null,
        bundledVersion: null,
        installable: false,
        notice: "Update the Ferryx background service to enable host microphone settings",
        daemonOutdated: true,
      },
    });
    render(<RemoteDesktopHostSection />);
    expect(
      await screen.findByText("Update the Ferryx background service to enable host microphone settings"),
    ).toBeInTheDocument();
    expect(screen.getByRole("switch", { name: "Allow microphone" })).toBeDisabled();
    expect(screen.queryByRole("button", { name: "Install" })).toBeNull();
  });

  const noSink: RdHostMicState = {
    ...readyMic, sink: "unsupported", installedVersion: null, bundledVersion: null, installable: false,
  };

  it("does not let an unsupported host grant the microphone or ask for the grant", async () => {
    serveHost({ ...baseState, enabled: true, running: true, allowMicrophone: false, mic: noSink });
    render(<RemoteDesktopHostSection />);
    await screen.findByTestId("rd-host-microphone");
    expect(screen.getByRole("switch", { name: "Allow input" })).toBeEnabled();
    expect(screen.getByRole("switch", { name: "Allow microphone" })).toBeDisabled();
    expect(screen.queryByTestId("rd-host-mic-grant-hint")).toBeNull();
  });

  it("keeps a saved grant on an unsupported host and still lets the owner revoke it", async () => {
    let state: RdHostState = { ...baseState, enabled: true, running: true, allowMicrophone: true, mic: noSink };
    serveHost(state, {
      cmd_rd_host_set: (args) => (state = { ...state, ...args }),
    });
    render(<RemoteDesktopHostSection />);
    await screen.findByTestId("rd-host-microphone");
    fireEvent.click(screen.getByRole("switch", { name: "Allow input" }));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: true,
        allowClipboard: false,
        allowMicrophone: true,
      }),
    );
    const grant = screen.getByRole("switch", { name: "Allow microphone" });
    await waitFor(() => expect(grant).toBeEnabled());
    expect(grant).toBeChecked();
    fireEvent.click(grant);
    await waitFor(() => expect(grant).not.toBeChecked());
    expect(grant).toBeDisabled();
  });

  it("keeps the grant and the install path on a supported host without the driver", async () => {
    const missing: RdHostMicState = { ...readyMic, sink: "notInstalled", installedVersion: null };
    serveHost({ ...baseState, enabled: true, running: true, allowMicrophone: false, mic: missing });
    render(<RemoteDesktopHostSection />);
    expect(await screen.findByRole("button", { name: "Install" })).toBeEnabled();
    expect(screen.getByRole("switch", { name: "Allow microphone" })).toBeEnabled();
    expect(screen.getByTestId("rd-host-mic-grant-hint")).toBeInTheDocument();
  });

  it("shows who is talking into the microphone and follows rd-host-mic", async () => {
    let state: RdHostState = { ...baseState, enabled: true, running: true, allowMicrophone: true, mic: readyMic };
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_supported") return true;
      if (command === "cmd_rd_host_state") return state;
      return undefined;
    });
    render(<RemoteDesktopHostSection />);
    await screen.findByText("Ferryx Microphone is installed.");
    expect(screen.queryByTestId("rd-host-mic-in-use")).toBeNull();
    await waitFor(() => expect(listeners.has("rd-host-mic")).toBe(true));
    state = { ...state, mic: { ...readyMic, activeGuests: ["MacBook Air"] } };
    act(() => listeners.get("rd-host-mic")?.({ payload: { activeGuests: ["MacBook Air"] } }));
    expect(await screen.findByTestId("rd-host-mic-in-use")).toHaveTextContent("Microphone in use by MacBook Air");
  });

  it("offers Install while the driver is missing and installs through cmd_rd_host_mic_driver", async () => {
    const missing: RdHostMicState = { ...readyMic, sink: "notInstalled", installedVersion: null };
    serveHost(
      { ...baseState, enabled: true, running: true, mic: missing },
      { cmd_rd_host_mic_driver: () => ({ ...baseState, enabled: true, running: true, mic: readyMic }) },
    );
    render(<RemoteDesktopHostSection />);
    expect(await screen.findByText("Ferryx Microphone is not installed.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Uninstall" })).toBeNull();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Install" }));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_mic_driver", { action: "install" });
    expect(await screen.findByText("Ferryx Microphone is installed.")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Uninstall" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Install" })).toBeNull();
  });

  it("moves the status line and the driver buttons together when the host is read again", async () => {
    let state: RdHostState = {
      ...baseState,
      enabled: true,
      running: true,
      mic: { ...readyMic, sink: "notInstalled", installedVersion: null },
    };
    serveHost(state, { cmd_rd_host_state: () => state });
    render(<RemoteDesktopHostSection />);
    expect(await screen.findByRole("button", { name: "Install" })).toBeEnabled();
    await waitFor(() => expect(listeners.has("rd-host-mic")).toBe(true));
    // Installed outside the app: the host's read probes again, so both halves are current.
    state = { ...state, mic: readyMic };
    act(() => listeners.get("rd-host-mic")?.({ payload: { activeGuests: [] } }));
    expect(await screen.findByRole("button", { name: "Uninstall" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Install" })).toBeNull();
    expect(screen.getByTestId("rd-host-mic-sink")).toHaveAttribute("data-sink", "ready");
  });

  it("shows the typed error and stays NotInstalled when the admin prompt is dismissed", async () => {
    const missing: RdHostMicState = { ...readyMic, sink: "notInstalled", installedVersion: null };
    serveHost(
      { ...baseState, enabled: true, running: true, mic: missing },
      {
        cmd_rd_host_mic_driver: () => {
          throw {
            code: "MIC_INSTALL_CANCELLED",
            message: "The administrator prompt was dismissed, so the virtual microphone was not changed.",
          };
        },
      },
    );
    render(<RemoteDesktopHostSection />);
    const install = await screen.findByRole("button", { name: "Install" });
    await act(async () => {
      fireEvent.click(install);
    });
    const alert = await screen.findByTestId("rd-host-mic-error");
    expect(alert).toHaveAttribute("data-code", "MIC_INSTALL_CANCELLED");
    expect(alert).toHaveTextContent("The administrator prompt was dismissed");
    expect(screen.getByTestId("rd-host-mic-sink")).toHaveAttribute("data-sink", "notInstalled");
    expect(screen.getByRole("button", { name: "Install" })).toBeEnabled();
  });

  const SUBTITLE = "Viewers can talk into this machine's apps through Ferryx Microphone.";
  const STORE = "Host microphone needs the standalone Ferryx installer";
  const NO_DRIVER = "This Ferryx build does not include the virtual microphone driver";
  const OUTDATED = "Update the Ferryx background service to enable host microphone settings";

  it.each([
    ["a Store install once a driver ships", false, "notInstalled", STORE, false, STORE, true],
    ["a Store install without a driver", false, "unsupported", STORE, false, NO_DRIVER, false],
    ["a Windows build without a driver", false, "unsupported", NO_DRIVER, false, NO_DRIVER, false],
    ["an outdated background service", false, "unsupported", OUTDATED, true, OUTDATED, true],
    ["a Linux host without a microphone", false, "unsupported", null, false, null, true],
    ["a ready Linux host", false, "ready", null, false, null, true],
    ["a macOS build without a driver", true, "unsupported", NO_DRIVER, false, NO_DRIVER, true],
    ["a macOS host with a driver to install", true, "notInstalled", null, false, null, true],
  ] as const)("words the card truthfully on %s", async (_case, mac, sink, notice, daemonOutdated, shown, subtitle) => {
    macHost.value = mac;
    serveHost({
      ...baseState,
      enabled: true,
      running: true,
      mic: { ...readyMic, sink, installedVersion: null, installable: false, notice, daemonOutdated },
    });
    render(<RemoteDesktopHostSection />);
    await screen.findByRole("switch", { name: "Allow microphone" });
    await waitFor(() => expect(screen.getByRole("switch", { name: "Allow remote desktop" })).toBeChecked());
    expect(screen.queryByTestId("rd-host-mic-notice")?.textContent ?? null).toBe(shown);
    expect(screen.queryByText(SUBTITLE) !== null).toBe(subtitle);
    expect(screen.queryByTestId("rd-host-mic-sink")?.getAttribute("data-sink") ?? null).toBe(
      sink === "unsupported" && notice ? null : sink,
    );
    expect(screen.queryByRole("button", { name: "Install" })).toBeNull();
  });

  it("asks before a macOS driver change, and Cancel changes nothing", async () => {
    macHost.value = true;
    const missing: RdHostMicState = { ...readyMic, sink: "notInstalled", installedVersion: null };
    serveHost(
      { ...baseState, enabled: true, running: true, mic: missing },
      { cmd_rd_host_mic_driver: () => ({ ...baseState, enabled: true, running: true, mic: readyMic }) },
    );
    render(<RemoteDesktopHostSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Install" }));
    await screen.findByTestId("rd-host-mic-confirm");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByTestId("rd-host-mic-confirm")).toBeNull());
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_host_mic_driver", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "Install" }));
    const dialog = await screen.findByTestId("rd-host-mic-confirm");
    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: "Install" }));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_mic_driver", { action: "install" });
  });

  it("renders the QA page fixture states the backend contract test pins", async () => {
    const cases: Array<[RdHostState, (view: typeof screen) => void]> = [
      [fixtures.grantOff as RdHostState, (view) => {
        expect(view.getByRole("switch", { name: "Allow microphone" })).not.toBeChecked();
        expect(view.getByTestId("rd-host-mic-sink")).toHaveAttribute("data-sink", "ready");
      }],
      [fixtures.grantOn as RdHostState, (view) => {
        expect(view.getByRole("switch", { name: "Allow microphone" })).toBeChecked();
        expect(view.queryByTestId("rd-host-mic-in-use")).toBeNull();
      }],
      [fixtures.notInstalled as RdHostState, (view) => {
        expect(view.getByRole("button", { name: "Install" })).toBeEnabled();
        expect(view.getByTestId("rd-host-mic-sink")).toHaveAttribute("data-sink", "notInstalled");
      }],
      [fixtures.inUse as RdHostState, (view) => {
        expect(view.getByTestId("rd-host-mic-in-use")).toHaveTextContent("Microphone in use by MacBook Air");
      }],
    ];
    for (const [state, check] of cases) {
      serveHost(state);
      render(<RemoteDesktopHostSection />);
      await screen.findByTestId("rd-host-microphone");
      check(screen);
      cleanup();
      __resetRdSupportedForTests();
    }
  });

  it("picks Install, Update or Uninstall from the driver state", () => {
    expect(micDriverSteps({ ...readyMic, sink: "notInstalled", installedVersion: null })).toMatchObject({
      primary: { action: "install", label: "Install" },
      uninstall: false,
    });
    expect(micDriverSteps({ ...readyMic, sink: "needsUpdate", installedVersion: 0 })).toMatchObject({
      primary: { action: "install", label: "Update" },
      uninstall: true,
    });
    expect(micDriverSteps(readyMic)).toEqual({ primary: null, uninstall: true });
    expect(micDriverSteps({ ...readyMic, installable: false })).toEqual({ primary: null, uninstall: false });
  });
});

describe("RemoteDesktopHostSection agent control", () => {
  it("renders Allow agent control checked by default and persists toggles via cmd_rd_host_set", async () => {
    let state: RdHostState = {
      ...baseState,
      enabled: true,
      running: true,
      allowInput: true,
      allowClipboard: true,
      allowAgentControl: true,
      allowMicrophone: true,
      mic: readyMic,
    };
    serveHost(state, {
      cmd_rd_host_state: () => state,
      cmd_rd_host_set: (args) => (state = { ...state, ...args }),
    });
    render(<RemoteDesktopHostSection />);
    const agentSwitch = await screen.findByRole("switch", { name: "Allow agent control" });
    expect(agentSwitch).toBeChecked();
    fireEvent.click(agentSwitch);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", {
        enabled: true,
        allowInput: true,
        allowClipboard: true,
        allowMicrophone: true,
        allowAgentControl: false,
      }),
    );
    await waitFor(() => expect(agentSwitch).not.toBeChecked());
  });

  it("shows the active agent lease banner and stops control via cmd_rd_host_kick_agent", async () => {
    const initial: RdHostState = {
      ...baseState,
      enabled: true,
      running: true,
      allowAgentControl: true,
      agentLease: {
        controllerId: "agent-1",
        label: "Claude Code",
        claimedAtMs: 1_000,
        expiresAtMs: 31_000,
      },
    };
    serveHost(initial, {
      cmd_rd_host_kick_agent: () => ({ ...initial, agentLease: null }),
    });
    render(<RemoteDesktopHostSection />);
    const banner = await screen.findByTestId("rd-host-agent-lease");
    expect(banner).toHaveTextContent("Agent controlling desktop: Claude Code");
    await act(async () => {
      fireEvent.click(within(banner).getByRole("button", { name: "Stop agent" }));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_kick_agent", undefined);
    await waitFor(() => expect(screen.queryByTestId("rd-host-agent-lease")).toBeNull());
  });

  it("renders a pending RD human handoff card and resolves it via cmd_rd_host_resolve_handoff", async () => {
    const initial: RdHostState = {
      ...baseState,
      enabled: true,
      running: true,
      allowAgentControl: true,
      agentHandoff: {
        requestId: "hoff-1",
        status: "pending",
        reason: "Enter the macOS Keychain password",
        controllerId: "agent-1",
        requestedAtMs: 1_000,
        updatedAtMs: 1_000,
      },
    };
    serveHost(initial, {
      cmd_rd_host_resolve_handoff: (args) => ({
        ...initial,
        agentHandoff: {
          ...initial.agentHandoff!,
          status: args?.outcome === "cancelled" ? "cancelled" : "completed",
        },
      }),
    });
    render(<RemoteDesktopHostSection />);
    const card = await screen.findByTestId("rd-host-agent-handoff");
    expect(card).toHaveTextContent("Enter the macOS Keychain password");
    await act(async () => {
      fireEvent.click(within(card).getByRole("button", { name: "Done (return control)" }));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_resolve_handoff", {
      requestId: "hoff-1",
      outcome: "completed",
    });
    await waitFor(() => expect(screen.queryByTestId("rd-host-agent-handoff")).toBeNull());
  });
});

describe("RemoteDesktopConsentDialog", () => {
  it("answers a consent prompt with cmd_rd_host_respond", async () => {
    invoke.mockImplementation(async (command: string) => (command === "cmd_rd_supported" ? true : undefined));
    render(<RemoteDesktopConsentDialog />);
    await waitFor(() => expect(listeners.has("rd-host-consent")).toBe(true));
    act(() => listeners.get("rd-host-consent")?.({ payload: { requestId: "req-1", clientName: "Phone" } }));
    expect(await screen.findByText(/Phone wants to view this machine/)).toBeInTheDocument();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Allow" })); });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_respond", { requestId: "req-1", approve: true });
    await waitFor(() => expect(screen.queryByText(/Phone wants/)).toBeNull());
  });

  it("shows and resolves an incoming rd-host-handoff-changed prompt", async () => {
    invoke.mockImplementation(async (command: string) => (command === "cmd_rd_supported" ? true : undefined));
    render(<RemoteDesktopConsentDialog />);
    await waitFor(() => expect(listeners.has("rd-host-handoff-changed")).toBe(true));
    act(() =>
      listeners.get("rd-host-handoff-changed")?.({
        payload: {
          requestId: "hoff-2",
          status: "pending",
          reason: "Approve macOS Screen Recording prompt",
          requestedAtMs: 1_000,
          updatedAtMs: 1_000,
        },
      }),
    );
    const dialog = await screen.findByTestId("remote-desktop-handoff-dialog");
    expect(dialog).toHaveTextContent("Approve macOS Screen Recording prompt");
    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: "Done (return control)" }));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_resolve_handoff", {
      requestId: "hoff-2",
      outcome: "completed",
    });
    await waitFor(() => expect(screen.queryByTestId("remote-desktop-handoff-dialog")).toBeNull());
  });

  it("hydrates an already-pending handoff on mount via cmd_rd_host_state", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_supported") return true;
      if (command === "cmd_rd_host_state") {
        return {
          ...baseState,
          enabled: true,
          running: true,
          allowAgentControl: true,
          agentHandoff: {
            requestId: "hoff-preexisting",
            status: "pending",
            reason: "Complete OS UAC prompt",
            requestedAtMs: 500,
            updatedAtMs: 500,
          },
        };
      }
      return undefined;
    });
    render(<RemoteDesktopConsentDialog />);
    const dialog = await screen.findByTestId("remote-desktop-handoff-dialog");
    expect(dialog).toHaveTextContent("Complete OS UAC prompt");
  });
});
