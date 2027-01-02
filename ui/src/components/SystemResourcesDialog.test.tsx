import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  RESOURCE_SAMPLE_INTERVAL_MS,
  SSH_RESOURCE_SAMPLE_INTERVAL_MS,
  type HostResourceSnapshot,
  type PairedResourceResult,
  type ProcessListSnapshot,
} from "../lib/systemResources";
import * as tauri from "../lib/tauri";
import { remoteHostStore, type HostEndpoint } from "../state/remoteHostStore";

const {
  fetchSystemResources,
  fetchPairedResources,
  fetchSshResources,
  fetchSystemProcesses,
  killSystemProcess,
  fetchPairedProcesses,
  killPairedProcess,
  fetchSshProcesses,
  killSshProcess,
  listSshHosts,
} = vi.hoisted(() => ({
  fetchSystemResources: vi.fn(),
  fetchPairedResources: vi.fn(),
  fetchSshResources: vi.fn(),
  fetchSystemProcesses: vi.fn(),
  killSystemProcess: vi.fn(),
  fetchPairedProcesses: vi.fn(),
  killPairedProcess: vi.fn(),
  fetchSshProcesses: vi.fn(),
  killSshProcess: vi.fn(),
  listSshHosts: vi.fn(),
}));

vi.mock("../lib/systemResources", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/systemResources")>();
  return {
    ...actual,
    fetchSystemResources,
    fetchPairedResources,
    fetchSshResources,
    fetchSystemProcesses,
    killSystemProcess,
    fetchPairedProcesses,
    killPairedProcess,
    fetchSshProcesses,
    killSshProcess,
  };
});

vi.mock("../lib/sshHosts", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/sshHosts")>();
  return { ...actual, listSshHosts };
});

import { resetTailscaleDiscoveryForTests } from "../lib/tailscaleDiscovery";
import { SystemResourcesDialog } from "./SystemResourcesDialog";

const snapshot: HostResourceSnapshot = {
  sampledAtMs: 1_700_000_000_000,
  platform: "macos",
  cpuCount: 12,
  cpuUtilization: 0.42,
  loadAverage1m: 3.5,
  memoryTotalBytes: 32 * 1024 ** 3,
  memoryUsedBytes: 16 * 1024 ** 3,
  swapTotalBytes: 4 * 1024 ** 3,
  swapUsedBytes: 1024 ** 3,
  uptimeSeconds: 3700,
  diskTotalBytes: 1000 * 1024 ** 3,
  diskFreeBytes: 250 * 1024 ** 3,
  processCount: 512,
  sessions: [
    {
      sessionId: "backend-1",
      pid: 4242,
      worktreePath: "/repo/.orca-worktrees/ferryx/pane-liveness",
      cpuPercent: 12.5,
      residentBytes: 512 * 1024 ** 2,
      processCount: 4,
    },
    {
      sessionId: "backend-2",
      pid: null,
      worktreePath: null,
      cpuPercent: null,
      residentBytes: null,
      processCount: null,
    },
  ],
  unavailable: [],
};

beforeEach(() => {
  fetchSystemResources.mockReset();
  fetchPairedResources.mockReset();
  fetchSshResources.mockReset();
  fetchSystemProcesses.mockReset();
  killSystemProcess.mockReset();
  fetchPairedProcesses.mockReset();
  killPairedProcess.mockReset();
  fetchSshProcesses.mockReset();
  killSshProcess.mockReset();
  listSshHosts.mockReset();
  listSshHosts.mockResolvedValue([]);
  remoteHostStore.reset();
  resetTailscaleDiscoveryForTests();
});

afterEach(() => {
  cleanup();
  remoteHostStore.reset();
  resetTailscaleDiscoveryForTests();
});

function pairedHost(hostId: string, name: string, overrides: Partial<HostEndpoint> = {}): HostEndpoint {
  return {
    hostId, name, displayName: name, address: "https://relay.ferryx.dev", transport: "relay",
    authStatus: "paired", online: true, machineId: `m-${hostId}`, generation: "3", grantScope: "machine",
    ...overrides,
  };
}

function withHosts(hosts: HostEndpoint[]) {
  remoteHostStore.setState((prev) => ({ ...prev, hosts: Object.fromEntries(hosts.map((host) => [host.hostId, host])) }));
}

describe("SystemResourcesDialog", () => {
  it("renders host metrics and one row per session", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    render(<SystemResourcesDialog onClose={() => undefined} />);

    expect(await screen.findByRole("dialog", { name: "System resources" })).toBeInTheDocument();
    expect(await screen.findByText(/macos · 12 cores · up 1h 1m/)).toBeInTheDocument();
    expect(screen.getByText("16.0 GB / 32.0 GB")).toBeInTheDocument();
    expect(screen.getByText("1.00 GB / 4.00 GB")).toBeInTheDocument();

    const rows = await screen.findAllByTestId("resource-session-row");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("backend-1");
    expect(rows[0]).toHaveTextContent("4242");
    expect(rows[0]).toHaveTextContent("12.5%");
    expect(rows[1]).toHaveTextContent("backend-2");
    const groups = screen.getAllByTestId("resource-worktree-group");
    expect(groups.map((group) => group.textContent)).toEqual([
      expect.stringContaining("pane-liveness"),
      expect.stringContaining("Other sessions"),
    ]);
  });

  it("shows every machine-granted paired host beside this machine with its own status", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([
      pairedHost("h-omarchy", "omarchy"),
      pairedHost("h-win", "maho-win"),
      pairedHost("h-old", "old-mac"),
      pairedHost("h-mirror", "mirror-only", { grantScope: "mirror" }),
    ]);
    fetchPairedResources.mockImplementation(async (host: { hostId: string }) => {
      if (host.hostId === "h-omarchy") {
        return {
          status: "sampled",
          snapshot: { ...snapshot, platform: "linux", cpuCount: 16, sessions: [
            { sessionId: "remote-1", pid: 77, worktreePath: "feature-x", cpuPercent: 3, residentBytes: 1024 ** 2, processCount: 2 },
          ] },
        };
      }
      if (host.hostId === "h-win") return { status: "unreachable" };
      return { status: "update-required" };
    });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-session-row")).toHaveLength(3));
    const machines = screen.getAllByTestId("resource-machine");
    expect(machines.map((machine) => machine.getAttribute("aria-label"))).toEqual([
      "This machine", "maho-win", "old-mac", "omarchy",
    ]);
    expect(fetchPairedResources.mock.calls.map(([host]) => host.hostId).sort()).toEqual(["h-old", "h-omarchy", "h-win"]);
    expect(machines[1]).toHaveTextContent("Couldn't reach maho-win; its resources are unknown.");
    expect(machines[2]).toHaveTextContent("Update Ferryx on old-mac to see its resources.");
    expect(machines[3]).toHaveTextContent("linux · 16 cores");
    expect(machines[3]).toHaveTextContent("feature-x");
    expect(screen.getByText("4 machines")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Kill session remote-1" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Kill session backend-1" })).toBeInTheDocument();
  });

  it("sorts worktree groups by name, cpu and memory", async () => {
    fetchSystemResources.mockResolvedValue({
      ...snapshot,
      sessions: [
        { sessionId: "a", pid: 1, worktreePath: "/r/zeta", cpuPercent: 50, residentBytes: 10, processCount: 1 },
        { sessionId: "b", pid: 2, worktreePath: "/r/alpha", cpuPercent: 1, residentBytes: 900, processCount: 1 },
        { sessionId: "c", pid: 3, worktreePath: "/r/mid", cpuPercent: 20, residentBytes: 400, processCount: 1 },
      ],
    });
    render(<SystemResourcesDialog onClose={() => undefined} />);
    const labels = () => screen.getAllByTestId("resource-worktree-group").map((group) => group.textContent?.split("·")[0]);

    await waitFor(() => expect(labels()).toEqual(["alpha", "mid", "zeta"]));
    fireEvent.click(screen.getByRole("button", { name: "CPU" }));
    expect(labels()).toEqual(["zeta", "mid", "alpha"]);
    fireEvent.click(screen.getByRole("button", { name: "Name" }));
    expect(labels()).toEqual(["alpha", "mid", "zeta"]);
    fireEvent.click(screen.getByRole("button", { name: "Memory" }));
    expect(labels()).toEqual(["alpha", "mid", "zeta"]);
  });

  it("collapses a machine and a worktree group", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");

    fireEvent.click(screen.getByRole("button", { name: "Collapse pane-liveness" }));
    expect(screen.getAllByTestId("resource-session-row")).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Collapse This machine" }));
    expect(screen.queryAllByTestId("resource-session-row")).toHaveLength(0);
    expect(screen.queryByTestId("meter-cpu")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Expand This machine" }));
    expect(screen.getAllByTestId("resource-session-row")).toHaveLength(1);
  });

  it("offers to open only a session that no tab shows", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    const open = vi.fn();
    const { rerender } = render(<SystemResourcesDialog onClose={() => undefined} openerOf={() => null} />);
    await screen.findAllByTestId("resource-session-row");
    expect(screen.queryByRole("button", { name: /^Open session/ })).not.toBeInTheDocument();

    rerender(<SystemResourcesDialog onClose={() => undefined} openerOf={({ sessionId }) => (sessionId === "backend-1" ? open : null)} />);
    fireEvent.click(await screen.findByRole("button", { name: "Open session backend-1" }));
    expect(open).toHaveBeenCalledOnce();
    expect(screen.getAllByRole("button", { name: /^Open session/ })).toHaveLength(1);
  });

  it("kills a local session only after confirmation", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    const killSession = vi.fn(async () => undefined);
    render(<SystemResourcesDialog onClose={() => undefined} killSession={killSession} />);
    await screen.findAllByTestId("resource-session-row");

    fireEvent.click(screen.getByRole("button", { name: "Kill session backend-1" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill session" });
    expect(confirm).toHaveTextContent("Kill backend-1?");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(killSession).not.toHaveBeenCalled();
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Kill session backend-1" }));
    fireEvent.click(screen.getAllByRole("button", { name: "Kill session" }).at(-1)!);
    await waitFor(() => expect(killSession).toHaveBeenCalledWith("backend-1"));
    await waitFor(() => expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument());
  });

  it("asks for the panes to go when it kills a session on its own", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    const close = vi.spyOn(tauri, "closeTerminal").mockResolvedValue(undefined);
    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");

    fireEvent.click(screen.getByRole("button", { name: "Kill session backend-1" }));
    fireEvent.click(screen.getAllByRole("button", { name: "Kill session" }).at(-1)!);

    await waitFor(() => expect(close).toHaveBeenCalledWith("backend-1", { removePanes: true }));
    close.mockRestore();
  });

  it("keeps Tab inside the session confirmation and returns focus to the button that opened it", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    render(<SystemResourcesDialog onClose={() => undefined} killSession={vi.fn(async () => undefined)} />);
    await screen.findAllByTestId("resource-session-row");

    const opener = screen.getByRole("button", { name: "Kill session backend-1" });
    opener.focus();
    fireEvent.click(opener);
    const confirm = screen.getByRole("alertdialog", { name: "Kill session" });
    const cancel = within(confirm).getByRole("button", { name: "Cancel" });
    fireEvent.keyDown(cancel, { key: "Tab", shiftKey: true });
    expect(within(confirm).getByRole("button", { name: "Kill session" })).toHaveFocus();
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    expect(opener).toHaveFocus();
  });

  it("keeps the confirmation open and shows the failure when the kill is refused", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    const killSession = vi.fn(async () => { throw { code: "SESSION_NOT_FOUND", message: "session already gone" }; });
    render(<SystemResourcesDialog onClose={() => undefined} killSession={killSession} />);
    await screen.findAllByTestId("resource-session-row");

    fireEvent.click(screen.getByRole("button", { name: "Kill session backend-1" }));
    fireEvent.click(screen.getAllByRole("button", { name: "Kill session" }).at(-1)!);
    const confirm = await screen.findByRole("alertdialog", { name: "Kill session" });
    await waitFor(() => expect(confirm).toHaveTextContent("session already gone"));
  });

  it("draws cpu and memory history sparklines once samples arrive", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");
    expect(screen.getByTestId("sparkline-cpu")).toBeInTheDocument();
    expect(screen.getByTestId("sparkline-mem")).toBeInTheDocument();
  });

  it("opens a CPU and memory history chart from the sparklines", async () => {
    // The chart is code-split; load it up front so the assertion waits on rendering, not on a cold import.
    await import("./charts/ResourceHistoryChart");
    fetchSystemResources.mockResolvedValue(snapshot);
    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");
    expect(screen.queryByTestId("resource-history")).not.toBeInTheDocument();

    const toggle = screen.getByRole("button", { name: "Show CPU and memory history for This machine" });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(toggle);

    const region = screen.getByRole("region", { name: "This machine CPU and memory history" });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(toggle).toHaveAttribute("aria-controls", region.id);
    expect(await screen.findByTestId("resource-history-chart")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Hide CPU and memory history for This machine" }));
    expect(screen.queryByTestId("resource-history")).not.toBeInTheDocument();
  });

  it("marks a metric the host could not report instead of showing zero", async () => {
    fetchSystemResources.mockResolvedValue({
      ...snapshot,
      cpuUtilization: null,
      loadAverage1m: null,
      swapTotalBytes: null,
      swapUsedBytes: null,
      unavailable: ["cpuUtilization", "swapTotalBytes"],
    });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await screen.findAllByTestId("resource-session-row");
    expect(screen.getByText("This host could not report: cpuUtilization, swapTotalBytes")).toBeInTheDocument();
    expect(screen.getAllByText("—").length).toBeGreaterThan(0);
  });

  it("shows a reconnecting spinner when the background service is out of touch", async () => {
    fetchSystemResources.mockRejectedValue({ code: "DAEMON_UNAVAILABLE", message: "background service unreachable" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    const status = await screen.findByTestId("supervisor-reconnecting");
    expect(status).toHaveTextContent("Reconnecting…");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(status).not.toHaveTextContent("background service unreachable");
  });

  it("shows a plain error note with details for non-connection resource failures", async () => {
    fetchSystemResources.mockRejectedValue({ code: "PERMISSION_DENIED", message: "raw EACCES detail" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Couldn't read system resources.");
    expect(alert).toHaveTextContent("Ferryx doesn't have permission to do that.");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("PERMISSION_DENIED: raw EACCES detail");
  });

  it("re-asks the daemon on its sample interval while open and stops after unmount", async () => {
    vi.useFakeTimers();
    try {
      fetchSystemResources.mockResolvedValue(snapshot);
      const view = render(<SystemResourcesDialog onClose={() => undefined} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(fetchSystemResources).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(fetchSystemResources).toHaveBeenCalledTimes(2);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(4000);
      });
      expect(fetchSystemResources).toHaveBeenCalledTimes(4);

      view.unmount();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });
      expect(fetchSystemResources).toHaveBeenCalledTimes(4);
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows SSH hosts beside paired machines and reports an unreachable one", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "ssh-mac", label: "maho-mac", hostname: "100.65.239.35", source: "manual", authMethod: "agent" },
      { id: "ssh-off", label: "retired-box", hostname: "10.0.0.9", source: "config", authMethod: "key", disabled: true },
    ]);
    fetchSshResources.mockImplementation(async (host: { id: string }) => {
      if (host.id === "ssh-mac") {
        return {
          status: "sampled",
          snapshot: { ...snapshot, platform: "macos", cpuCount: 14, sessions: [
            { sessionId: "ssh-session-1", pid: 91, worktreePath: "/Users/i552267/code/ferryx", cpuPercent: 7, residentBytes: 2048, processCount: 3 },
          ] },
        };
      }
      return { status: "unreachable" };
    });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    const machines = screen.getAllByTestId("resource-machine");
    expect(machines.map((machine) => machine.getAttribute("aria-label"))).toEqual(["This machine", "maho-mac"]);
    expect(machines[1]).toHaveTextContent("macos · 14 cores");
    expect(machines[1]).toHaveTextContent("ssh-session-1");
    expect(fetchSshResources.mock.calls.map(([host]) => host.id)).toEqual(["ssh-mac"]);
    expect(screen.getByText("2 machines")).toBeInTheDocument();
  });

  it("shows one machine for several SSH aliases on one host and samples it once", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "win", label: "maho-win", hostname: "100.70.1.5", source: "manual", authMethod: "agent" },
      { id: "scalper", label: "maho-scalper", hostname: "100.70.1.5", source: "manual", authMethod: "agent" },
      { id: "steam", label: "maho-steam", hostname: "100.70.1.5", source: "manual", authMethod: "agent" },
    ]);
    fetchSshResources.mockImplementation(async (host: { id: string }) => {
      if (host.id === "win") {
        return {
          status: "sampled",
          snapshot: { ...snapshot, platform: "windows", cpuCount: 24, sessions: [
            { sessionId: "win-session", pid: 7, worktreePath: "C:/work", cpuPercent: 4, residentBytes: 1024, processCount: 2 },
          ] },
        };
      }
      return { status: "unreachable" };
    });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    const machines = screen.getAllByTestId("resource-machine");
    expect(machines.map((machine) => machine.getAttribute("aria-label"))).toEqual(["This machine", "maho-win"]);
    expect(machines[1]).toHaveTextContent("windows · 24 cores");
    const aliases = within(machines[1]!).getByTestId("resource-machine-aliases");
    expect(aliases).toHaveTextContent("maho-scalper");
    expect(aliases).toHaveTextContent("maho-steam");
    // Only the first alias is dialed; the other logins ride on its connection.
    expect(fetchSshResources.mock.calls.map(([host]) => host.id)).toEqual(["win"]);
    expect(screen.getByText("2 machines")).toBeInTheDocument();
  });

  it("shows a machine once when it is both paired and an SSH host", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([pairedHost("h-maho-mac", "maho-mac")]);
    listSshHosts.mockResolvedValue([
      { id: "ssh-mac", label: "Maho-Mac", hostname: "100.65.239.35", source: "manual", authMethod: "agent" },
    ]);
    fetchPairedResources.mockResolvedValue({ status: "update-required" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    const machines = screen.getAllByTestId("resource-machine");
    expect(machines.map((machine) => machine.getAttribute("aria-label"))).toEqual(["This machine", "maho-mac"]);
    // The paired path owns the row; the SSH alias is listed as secondary text, not sampled.
    expect(within(machines[1]!).getByTestId("resource-machine-aliases")).toHaveTextContent("Maho-Mac");
    expect(fetchSshResources).not.toHaveBeenCalled();
    expect(screen.getByText("2 machines")).toBeInTheDocument();
  });

  it("samples each SSH host once and never re-arms itself on its own state", async () => {
    // A memo keyed on the derived host array re-armed the sampling effect on every render, so the
    // dialog spun without ever settling. A re-render must not call the sampler again: bounding the
    // mock means a regression fails here instead of spinning the worker forever.
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "ssh-mac", label: "maho-mac", hostname: "100.65.239.35", source: "manual", authMethod: "agent" },
    ]);
    fetchSshResources.mockImplementation(async () => {
      if (fetchSshResources.mock.calls.length > 5) throw new Error("the SSH sampler re-armed itself");
      return { status: "unreachable" };
    });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    expect(fetchSshResources).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: /Collapse maho-mac/ }));
    expect(fetchSshResources).toHaveBeenCalledTimes(1);
  });

  it("keeps a stale paired machine in the collapsed Offline section and never samples it", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([
      pairedHost("h-live", "live-box"),
      pairedHost("h-stale", "dead-box", { online: false }),
    ]);
    fetchPairedResources.mockResolvedValue({ status: "unreachable" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    // The live machines render; the stale one does not join the fleet and is not sampled.
    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    expect(fetchPairedResources.mock.calls.map(([host]) => host.hostId)).toEqual(["h-live"]);
    expect(screen.getByText("3 machines")).toBeInTheDocument();

    // It sits behind the collapsed Offline section instead.
    const offlineToggle = screen.getByRole("button", { name: /Offline \(1\)/ });
    expect(offlineToggle).toHaveTextContent("dead-box");
    expect(screen.queryByTestId("resource-machine-aliases")).toBeNull();

    fireEvent.click(offlineToggle);
    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(3));
    const staleRow = screen.getAllByTestId("resource-machine").find((el) => el.getAttribute("aria-label") === "dead-box");
    expect(staleRow).toBeTruthy();
    expect(staleRow!).toHaveTextContent("Offline");
    // Still never sampled.
    expect(fetchPairedResources.mock.calls.map(([host]) => host.hostId)).toEqual(["h-live"]);
  });

  it("moves a paired machine that comes back online out of the Offline section and samples it", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([
      pairedHost("h-live", "live-box"),
      pairedHost("h-back", "back-box", { online: false }),
    ]);
    fetchPairedResources.mockResolvedValue({ status: "unreachable" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    expect(screen.getByRole("button", { name: /Offline \(1\)/ })).toBeInTheDocument();
    expect(fetchPairedResources.mock.calls.map(([host]) => host.hostId)).toEqual(["h-live"]);

    // Same hostId and generation; only `online` flips.
    act(() => {
      withHosts([pairedHost("h-live", "live-box"), pairedHost("h-back", "back-box")]);
    });

    await waitFor(() =>
      expect(fetchPairedResources.mock.calls.map(([host]) => host.hostId)).toContain("h-back"),
    );
    expect(screen.queryByRole("button", { name: /Offline \(/ })).toBeNull();
    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(3));
    expect(
      screen.getAllByTestId("resource-machine").some((el) => el.getAttribute("aria-label") === "back-box"),
    ).toBe(true);

    // Flipping `online` back to false returns the machine to Offline and stops dialing it.
    fetchPairedResources.mockClear();
    act(() => {
      withHosts([
        pairedHost("h-live", "live-box"),
        pairedHost("h-back", "back-box", { online: false }),
      ]);
    });

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    expect(screen.getByRole("button", { name: /Offline \(1\)/ })).toBeInTheDocument();
    await waitFor(() =>
      expect(fetchPairedResources.mock.calls.map(([host]) => host.hostId)).toEqual(["h-live"]),
    );
  });

  it("says an SSH host it could not sample is unknown rather than idle", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "ssh-mac", label: "maho-mac", hostname: "100.65.239.35", source: "manual", authMethod: "agent" },
    ]);
    fetchSshResources.mockResolvedValue({ status: "unreachable" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    const machine = screen.getAllByTestId("resource-machine")[1]!;
    expect(machine).toHaveAttribute("aria-label", "maho-mac");
    expect(machine).toHaveTextContent("Couldn't sample maho-mac over SSH; its resources are unknown.");
    expect(machine).not.toHaveTextContent("No terminal sessions are running on this machine.");
    expect(machine).not.toHaveTextContent("%");
  });

  it("keeps the pane usable when the SSH host store cannot be read", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockRejectedValue({ code: "IO_ERROR", message: "no store" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await screen.findAllByTestId("resource-session-row");
    expect(screen.getAllByTestId("resource-machine")).toHaveLength(1);
    expect(fetchSshResources).not.toHaveBeenCalled();
  });

  it("closes on Escape and on a backdrop press, but not on a press inside the panel", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    const onClose = vi.fn();
    render(<SystemResourcesDialog onClose={onClose} />);
    const dialog = await screen.findByRole("dialog", { name: "System resources" });

    fireEvent.mouseDown(dialog);
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.mouseDown(dialog.parentElement!);
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(2));
  });

  it("focuses a single machine from the fleet rail and returns to all machines", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([pairedHost("h-omarchy", "omarchy"), pairedHost("h-win", "maho-win")]);
    fetchPairedResources.mockImplementation(async (host: { hostId: string }) =>
      host.hostId === "h-omarchy"
        ? {
            status: "sampled",
            snapshot: {
              ...snapshot,
              platform: "linux",
              cpuCount: 16,
              sessions: [
                { sessionId: "remote-1", pid: 77, worktreePath: "/code/feature-x", cpuPercent: 18, residentBytes: 2048, processCount: 2 },
              ],
            },
          }
        : { status: "unreachable" },
    );
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(3));
    const navItems = screen.getAllByTestId("resource-machine-nav-item");
    expect(navItems.map((el) => el.dataset.machineKey)).toEqual(["local", "h-win", "h-omarchy"]);

    fireEvent.click(navItems[2]!);
    expect(screen.getAllByTestId("resource-machine")).toHaveLength(1);
    expect(screen.getByTestId("resource-machine")).toHaveAttribute("aria-label", "omarchy");

    fireEvent.click(screen.getByRole("button", { name: "Show all" }));
    expect(screen.getAllByTestId("resource-machine")).toHaveLength(3);
  });

  it("filters a large machine fleet in the rail and clears filter on Escape before closing", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([
      pairedHost("h-1", "alpha-box"),
      pairedHost("h-2", "beta-box"),
      pairedHost("h-3", "gamma-box"),
      pairedHost("h-4", "delta-box"),
    ]);
    fetchPairedResources.mockResolvedValue({ status: "unreachable" });
    const onClose = vi.fn();
    render(<SystemResourcesDialog onClose={onClose} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine-nav-item")).toHaveLength(5));
    const search = screen.getByRole("searchbox", { name: "Filter machines" });
    fireEvent.change(search, { target: { value: "gamma" } });
    expect(screen.getAllByTestId("resource-machine-nav-item")).toHaveLength(1);
    expect(screen.getByTestId("resource-machine-nav-item")).toHaveAttribute("data-machine-key", "h-3");

    fireEvent.keyDown(search, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getAllByTestId("resource-machine-nav-item")).toHaveLength(5);

    fireEvent.click(screen.getByRole("button", { name: "Close system resources" }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("encodes meter severity by utilization threshold and supports collapse all / expand all", async () => {
    fetchSystemResources.mockResolvedValue({
      ...snapshot,
      cpuUtilization: 0.94,
      memoryUsedBytes: 26 * 1024 ** 3,
      memoryTotalBytes: 32 * 1024 ** 3,
      swapUsedBytes: 512 * 1024 ** 2,
      swapTotalBytes: 4 * 1024 ** 3,
    });
    withHosts([pairedHost("h-omarchy", "omarchy")]);
    fetchPairedResources.mockResolvedValue({ status: "unreachable" });
    render(<SystemResourcesDialog onClose={() => undefined} />);

    await screen.findByTestId("meter-cpu");
    expect(screen.getByTestId("meter-cpu").className).toContain("bg-destructive");
    expect(screen.getByTestId("meter-memory").className).toContain("bg-status-warning");
    expect(screen.getByTestId("meter-swap").className).toContain("bg-status-success");

    fireEvent.click(screen.getByRole("button", { name: "Collapse all" }));
    expect(screen.queryByTestId("meter-cpu")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Expand all" }));
    expect(screen.getByTestId("meter-cpu")).toBeInTheDocument();
  });
});

describe("SystemResourcesDialog placement metrics", () => {
  const NOW = snapshot.sampledAtMs;
  const placed: HostResourceSnapshot = {
    ...snapshot,
    cpuIdleRatio: 0.5,
    memoryPressure: "Warning",
    heldCores: 6,
  };

  it("shows idle CPU, memory pressure, disk vs floor, seats, score and the heavy window", async () => {
    fetchSystemResources.mockResolvedValue(placed);
    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);

    const strip = await screen.findByTestId("resource-placement");
    expect(strip).toHaveTextContent("CPU idle50%");
    expect(screen.getByTestId("memory-pressure")).toHaveTextContent("Warning");
    expect(screen.getByTestId("disk-vs-floor")).toHaveTextContent("250 GB / floor 50.0 GB");
    // seatCap = max(4, floor(1.5 * 12)) = 18; two sessions are working.
    expect(screen.getByTestId("placement-seats")).toHaveTextContent("2 / 18");
    // min(12 * 0.5, 12 - 6) + 2 * (18 - 2) = 38
    expect(screen.getByTestId("placement-score")).toHaveTextContent("38.0");
    expect(screen.getByTestId("heavy-window")).toHaveTextContent("Heavy window · 6 cores held");
    expect(screen.queryByTestId("stale-sample")).not.toBeInTheDocument();
    expect(screen.queryByTestId("placement-reject")).not.toBeInTheDocument();
  });

  it("demotes the load average to a diagnostic-only tooltip", async () => {
    fetchSystemResources.mockResolvedValue(placed);
    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);

    const hint = await screen.findByTestId("meter-hint-cpu");
    expect(hint).toHaveAttribute("title", expect.stringContaining("diagnostic only — not used for placement"));
    expect(hint).toHaveAttribute("title", expect.stringContaining("3.50"));
    expect(screen.queryByText(/^load /)).not.toBeInTheDocument();
  });

  it("flags a sample older than 90 s as stale and gives it no score", async () => {
    fetchSystemResources.mockResolvedValue(placed);
    const view = render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW + 90_000} />);
    await screen.findByTestId("resource-placement");
    expect(screen.queryByTestId("stale-sample")).not.toBeInTheDocument();
    view.unmount();

    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW + 90_001} />);
    expect(await screen.findByTestId("stale-sample")).toHaveTextContent("Stale · 90 s old");
    expect(screen.getByTestId("placement-score")).toHaveTextContent("—");
    expect(screen.getByTestId("placement-reject")).toHaveTextContent("Stale sample");
  });

  it("names unavailable memory pressure and a disk under the floor instead of guessing", async () => {
    fetchSystemResources.mockResolvedValue({ ...snapshot, diskFreeBytes: 10 * 1024 ** 3 });
    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} diskFreeMinGb={20} />);

    await screen.findByTestId("resource-placement");
    expect(screen.getByTestId("memory-pressure")).toHaveTextContent("Unavailable");
    expect(screen.getByTestId("disk-vs-floor")).toHaveTextContent("10.0 GB / floor 20.0 GB");
    expect(screen.getByTestId("placement-reject")).toHaveTextContent("Disk below floor");
    expect(screen.queryByTestId("heavy-window")).not.toBeInTheDocument();
  });

  it("keeps succeeded hosts toggled and reverts only the host that failed", async () => {
    fetchSystemResources.mockResolvedValue(placed);
    withHosts([pairedHost("h-omarchy", "omarchy"), pairedHost("h-win", "maho-win")]);
    fetchPairedResources.mockImplementation(async () => ({ status: "sampled", snapshot: placed }));
    let failWin: (reason: unknown) => void = () => undefined;
    const toggleAccountOnHost = vi.fn((hostId: string) =>
      hostId === "h-win"
        ? new Promise<void>((_, reject) => {
            failWin = reject;
          })
        : Promise.resolve(),
    );
    const account = {
      id: "work", provider: "codex" as const, label: "Work", enabled: true, claudeUsageProbeOptIn: false,
      homeDirName: "work", createdAtMs: 1, lastQuota: null, quotaBlockedUntilMs: null,
    };
    render(
      <SystemResourcesDialog
        onClose={() => undefined}
        now={() => NOW}
        accounts={[account]}
        toggleAccountOnHost={toggleAccountOnHost}
      />,
    );

    const local = await screen.findByRole("switch", { name: "Work on This machine" });
    const omarchy = await screen.findByRole("switch", { name: "Work on omarchy" });
    const win = await screen.findByRole("switch", { name: "Work on maho-win" });
    [local, omarchy, win].forEach((control) => expect(control).toHaveAttribute("aria-checked", "true"));

    fireEvent.click(screen.getByRole("button", { name: "Disable Work on all" }));
    [local, omarchy, win].forEach((control) => expect(control).toHaveAttribute("aria-checked", "false"));
    expect(toggleAccountOnHost.mock.calls.map(([hostId]) => hostId).sort()).toEqual(["h-omarchy", "h-win", "local"]);
    expect(toggleAccountOnHost).toHaveBeenCalledWith("h-win", "codex", "work", false);

    await act(async () => {
      failWin({ code: "INTERNAL_ERROR", message: "host offline", details: { code: "OFFLINE" } });
    });

    const summary = await screen.findByTestId("fleet-toggle-summary");
    const failures = screen.getAllByTestId("fleet-toggle-failure");
    expect(failures).toHaveLength(1);
    expect(failures[0]).toHaveAttribute("data-host-id", "h-win");
    expect(failures[0]).toHaveAttribute("data-code", "OFFLINE");
    expect(failures[0]).toHaveTextContent("maho-win: That computer is offline.");
    expect(failures[0]).not.toHaveTextContent("OFFLINE");
    expect(summary).toHaveTextContent("Updated: This machine, omarchy");
    expect(summary).not.toHaveTextContent("host offline");
    expect(win).toHaveAttribute("aria-checked", "true");
    expect(local).toHaveAttribute("aria-checked", "false");
    expect(omarchy).toHaveAttribute("aria-checked", "false");
  });

  it("renders no account switches unless a host toggle is supplied", async () => {
    fetchSystemResources.mockResolvedValue(placed);
    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);
    await screen.findByTestId("resource-placement");
    expect(screen.queryByTestId("host-account-switches")).not.toBeInTheDocument();
    expect(screen.queryByTestId("fleet-accounts")).not.toBeInTheDocument();
    expect(screen.queryByTestId("cloud-pool")).not.toBeInTheDocument();
  });

  it("shows the active cloud-host pool read-only with control characters stripped", async () => {
    fetchSystemResources.mockResolvedValue(placed);
    render(
      <SystemResourcesDialog
        onClose={() => undefined}
        now={() => NOW}
        cloudPool={[{ leaseId: "l-1", machine: "vultr-1\u202e\u001b", ownerPid: 42, taskId: "t-9", acquiredAt: 1 }]}
      />,
    );
    const pool = await screen.findByTestId("cloud-pool");
    expect(pool).toHaveTextContent("1 active cloud host · read-only");
    expect(screen.getByTestId("cloud-pool-lease").textContent).toBe("vultr-1 · t-9");
    expect(pool.querySelector("button")).toBeNull();
  });

  it("shows session process names, expands child process breakdown, and renders sortable host top processes", async () => {
    fetchSystemResources.mockResolvedValue({
      ...snapshot,
      sessions: [
        {
          sessionId: "backend-1",
          pid: 4242,
          worktreePath: "/repo/.ferryx-worktrees/ferryx/pane-liveness",
          cpuPercent: 92.4,
          residentBytes: 1024 ** 3,
          processCount: 3,
          processName: "rustc",
          processes: [
            { pid: 4244, name: "rustc", cpuPercent: 90.0, residentBytes: 800 * 1024 ** 2 },
            { pid: 4243, name: "cargo", cpuPercent: 2.4, residentBytes: 200 * 1024 ** 2 },
            { pid: 4242, name: "zsh", cpuPercent: 0.0, residentBytes: 4 * 1024 ** 2 },
          ],
        },
      ],
      topProcesses: [
        { pid: 4244, name: "rustc", cpuPercent: 90.0, residentBytes: 800 * 1024 ** 2 },
        { pid: 500, name: "ferryx", cpuPercent: 4.5, residentBytes: 1200 * 1024 ** 2 },
      ],
    });
    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);

    const procName = await screen.findByTestId("resource-session-process-name");
    expect(procName).toHaveTextContent("rustc");
    expect(procName).toHaveTextContent("+ cargo, zsh");
    expect(screen.queryByTestId("resource-session-processes")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Show processes for rustc" }));
    const childRows = screen.getAllByTestId("resource-session-process");
    expect(childRows).toHaveLength(3);
    expect(childRows[0]).toHaveTextContent("rustc");
    expect(childRows[0]).toHaveTextContent("pid 4244");
    expect(childRows[1]).toHaveTextContent("cargo");

    // Host top processes start sorted by memory (ferryx > rustc), then re-sort by CPU (rustc > ferryx).
    const topRows = () => screen.getAllByTestId("resource-top-process-row");
    expect(topRows().map((el) => el.textContent)).toEqual([
      expect.stringContaining("ferryx"),
      expect.stringContaining("rustc"),
    ]);
    fireEvent.click(screen.getByRole("button", { name: "CPU" }));
    expect(topRows().map((el) => el.textContent)).toEqual([
      expect.stringContaining("rustc"),
      expect.stringContaining("ferryx"),
    ]);
  });

  it("shows top processes on an SSH host without terminal sessions", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "ssh-omarchy", label: "omarchy", hostname: "100.91.254.71", source: "config", authMethod: "agent" },
    ]);
    fetchSshResources.mockResolvedValue({
      status: "sampled",
      snapshot: {
        ...snapshot,
        platform: "posix",
        sessions: [],
        topProcesses: [
          { pid: 88, name: "cargo", cpuPercent: 55.0, residentBytes: 900 * 1024 ** 2 },
        ],
      },
    });
    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);

    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));
    const sshCard = screen.getAllByTestId("resource-machine")[1]!;
    expect(within(sshCard).getByTestId("resource-top-processes")).toHaveTextContent("cargo");
    expect(sshCard).not.toHaveTextContent("No terminal sessions are running on this machine.");
  });

  it("excludes unprovisioned Tailscale peers and deduplicates SSH rows via live paired/local addresses and dynamic host link updates", async () => {
    fetchSystemResources.mockResolvedValue({
      ...snapshot,
      hostAddresses: ["100.78.73.127"],
      hostName: "Indoui-MacBookPro-3.local",
    });
    withHosts([
      pairedHost("h-air", "Indo MacBook Air"),
      pairedHost("h-box", "bb0cbcf0d1d3"),
      pairedHost("h-custom", "Custom Name"),
    ]);
    listSshHosts.mockResolvedValue([
      // Unprovisioned Tailscale peer duplicating paired MacBook Air (and unrelated discovered peer)
      { id: "tailscale:air", label: "indos-macbook-air.taila0cef2.ts.net", hostname: "100.90.254.115", source: "tailscale", authMethod: "agent" },
      { id: "tailscale:dots", label: "dots", hostname: "100.74.232.69", source: "tailscale", authMethod: "agent" },
      // Manual SSH alias pointing at paired container by IP (different name)
      { id: "ssh-box", label: "instabox", hostname: "100.95.52.109", source: "config", authMethod: "agent" },
      // Manual SSH alias pointing at this machine itself
      { id: "ssh-self", label: "my-mac", hostname: "100.78.73.127", source: "config", authMethod: "agent" },
      // Manual SSH alias that will later be linked via sshHostId without changing generation/online
      { id: "ssh-custom", label: "work-box", hostname: "10.0.0.50", source: "config", authMethod: "agent" },
    ]);
    fetchPairedResources.mockImplementation(async (host: { hostId: string }) => {
      if (host.hostId === "h-box") {
        return {
          status: "sampled",
          snapshot: { ...snapshot, sessions: [], hostAddresses: ["100.95.52.109"] },
        };
      }
      return { status: "sampled", snapshot: { ...snapshot, sessions: [] } };
    });
    fetchSshResources.mockResolvedValue({ status: "unreachable" });

    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);

    // After snapshots arrive: local (ssh-self dropped), h-air (tailscale:air dropped), h-box (ssh-box merged by hostAddresses),
    // h-custom, and ssh-custom (not yet linked). Unprovisioned tailscale:dots is excluded.
    await waitFor(() =>
      expect(
        screen.getAllByTestId("resource-machine").map((el) => el.getAttribute("aria-label")),
      ).toEqual(["This machine", "bb0cbcf0d1d3", "Custom Name", "Indo MacBook Air", "work-box"]),
    );
    const boxCard = screen.getAllByTestId("resource-machine").find((el) => el.getAttribute("aria-label") === "bb0cbcf0d1d3")!;
    expect(within(boxCard).getByTestId("resource-machine-aliases")).toHaveTextContent("instabox");

    // Dynamic sshHostId update with same hostId/generation/online must recompute groups and merge work-box under Custom Name.
    act(() => {
      withHosts([
        pairedHost("h-air", "Indo MacBook Air"),
        pairedHost("h-box", "bb0cbcf0d1d3"),
        pairedHost("h-custom", "Custom Name", { sshHostId: "ssh-custom" }),
      ]);
    });

    await waitFor(() =>
      expect(
        screen.getAllByTestId("resource-machine").map((el) => el.getAttribute("aria-label")),
      ).toEqual(["This machine", "bb0cbcf0d1d3", "Custom Name", "Indo MacBook Air"]),
    );
    const customCard = screen.getAllByTestId("resource-machine").find((el) => el.getAttribute("aria-label") === "Custom Name")!;
    expect(within(customCard).getByTestId("resource-machine-aliases")).toHaveTextContent("work-box");
  });

  it("keeps surviving SSH samples intact without redialing when unrelated paired/local identities update", async () => {
    let resolveLocal!: (value: HostResourceSnapshot) => void;
    fetchSystemResources.mockReturnValue(
      new Promise<HostResourceSnapshot>((resolve) => {
        resolveLocal = resolve;
      }),
    );
    withHosts([pairedHost("h-box", "bb0cbcf0d1d3")]);
    listSshHosts.mockResolvedValue([
      { id: "ssh-omarchy", label: "omarchy", hostname: "100.91.254.71", source: "config", authMethod: "agent" },
      { id: "ssh-box", label: "instabox", hostname: "100.95.52.109", source: "config", authMethod: "agent" },
    ]);
    let resolvePaired!: (value: PairedResourceResult) => void;
    fetchPairedResources.mockReturnValue(
      new Promise<PairedResourceResult>((resolve) => {
        resolvePaired = resolve;
      }),
    );
    fetchSshResources.mockImplementation(async (host: { id: string }) => {
      if (host.id === "ssh-omarchy") {
        return {
          status: "sampled",
          snapshot: {
            ...snapshot,
            platform: "posix",
            sessions: [],
            topProcesses: [{ pid: 88, name: "cargo", cpuPercent: 45.0, residentBytes: 512 * 1024 ** 2 }],
          },
        };
      }
      return { status: "unreachable" };
    });

    render(<SystemResourcesDialog onClose={() => undefined} now={() => NOW} />);

    // Wait for omarchy SSH sample to arrive before local/paired snapshots settle.
    await waitFor(() => {
      const omarchyCard = screen
        .getAllByTestId("resource-machine")
        .find((el) => el.getAttribute("aria-label") === "omarchy");
      expect(omarchyCard).toBeDefined();
      expect(within(omarchyCard!).getByTestId("resource-top-processes")).toHaveTextContent("cargo");
    });
    const omarchyCallsBefore = fetchSshResources.mock.calls.filter(([h]) => h.id === "ssh-omarchy").length;
    expect(omarchyCallsBefore).toBe(1);

    // Local and paired snapshots now settle, merging ssh-box into h-box.
    act(() => {
      resolveLocal({ ...snapshot, hostAddresses: ["100.78.73.127"], hostName: "my-mac" });
      resolvePaired({
        status: "sampled",
        snapshot: { ...snapshot, sessions: [], hostAddresses: ["100.95.52.109"] },
      });
    });

    await waitFor(() =>
      expect(
        screen.getAllByTestId("resource-machine").map((el) => el.getAttribute("aria-label")),
      ).toEqual(["This machine", "bb0cbcf0d1d3", "omarchy"]),
    );

    // Surviving omarchy card must keep its sampled top processes and must NOT be redialed.
    const omarchyCard = screen
      .getAllByTestId("resource-machine")
      .find((el) => el.getAttribute("aria-label") === "omarchy")!;
    expect(within(omarchyCard).getByTestId("resource-top-processes")).toHaveTextContent("cargo");
    expect(fetchSshResources.mock.calls.filter(([h]) => h.id === "ssh-omarchy")).toHaveLength(1);
  });
});

describe("SystemResourcesDialog process viewer and kill", () => {
  const localProcs: ProcessListSnapshot = {
    sampledAtMs: 1_700_000_000_000,
    platform: "macos",
    totalCount: 4,
    truncated: false,
    processes: [
      { pid: 1, parentPid: 0, name: "launchd", startedAt: 10, cpuPercent: 0.2, residentBytes: 10 * 1024 ** 2, protected: true },
      { pid: 4242, parentPid: 1, name: "zsh", startedAt: 100, cpuPercent: 0.5, residentBytes: 16 * 1024 ** 2, sessionId: "backend-1" },
      { pid: 4299, parentPid: 4242, name: "cargo", startedAt: 101, cpuPercent: 85.0, residentBytes: 512 * 1024 ** 2, sessionId: "backend-1" },
      { pid: 9001, parentPid: 1, name: "worker-daemon", startedAt: 102, cpuPercent: 2.0, residentBytes: 64 * 1024 ** 2 },
    ],
    unavailable: [],
  };

  it("makes zero process requests while on the default Sessions tab and polls Processes only while open", async () => {
    vi.useFakeTimers();
    try {
      fetchSystemResources.mockResolvedValue(snapshot);
      fetchSystemProcesses.mockResolvedValue(localProcs);
      const view = render(<SystemResourcesDialog onClose={() => undefined} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(fetchSystemProcesses).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole("tab", { name: /Processes/ }));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(fetchSystemProcesses).toHaveBeenCalledTimes(1);
      expect(fetchSystemProcesses).toHaveBeenCalledWith(null);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(fetchSystemProcesses).toHaveBeenCalledTimes(2);

      fireEvent.click(screen.getByRole("tab", { name: /Sessions/ }));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(6000);
      });
      expect(fetchSystemProcesses).toHaveBeenCalledTimes(2);

      view.unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("filters, protects system PIDs, confirms kill, handles structured errors, and refreshes on success", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    fetchSystemProcesses.mockResolvedValue(localProcs);
    killSystemProcess
      .mockRejectedValueOnce({ code: "PERMISSION_DENIED", message: "EPERM" })
      .mockResolvedValueOnce(undefined);

    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");

    fireEvent.click(screen.getByRole("tab", { name: /Processes/ }));
    const rows = await screen.findAllByTestId("resource-process-row");
    expect(rows).toHaveLength(4);

    expect(screen.getByTestId("process-protected-badge")).toHaveTextContent("Protected");
    expect(screen.getByRole("button", { name: "Kill process launchd (1)" })).toBeDisabled();

    const search = screen.getByRole("searchbox", { name: "Filter processes" });
    fireEvent.change(search, { target: { value: "cargo" } });
    expect(screen.getAllByTestId("resource-process-row")).toHaveLength(1);
    fireEvent.keyDown(search, { key: "Escape" });
    expect(screen.getAllByTestId("resource-process-row")).toHaveLength(4);

    fireEvent.click(screen.getByRole("button", { name: "Kill process cargo (4299)" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    expect(confirm).toHaveTextContent("Kill cargo (PID 4299)?");
    expect(confirm).toHaveTextContent("backend-1");
    fireEvent.click(within(confirm).getByRole("button", { name: "Cancel" }));
    expect(killSystemProcess).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Kill process cargo (4299)" }));
    const confirm2 = screen.getByRole("alertdialog", { name: "Kill process" });
    fireEvent.click(within(confirm2).getByRole("button", { name: "Kill process" }));
    await waitFor(() => expect(killSystemProcess).toHaveBeenCalledWith(4299, 101));
    expect(await within(confirm2).findByRole("alert")).toHaveTextContent("Permission denied");

    const callsBefore = fetchSystemProcesses.mock.calls.length;
    fireEvent.click(within(confirm2).getByRole("button", { name: "Kill process" }));
    await waitFor(() => expect(screen.queryByRole("alertdialog", { name: "Kill process" })).not.toBeInTheDocument());
    await waitFor(() => expect(fetchSystemProcesses.mock.calls.length).toBeGreaterThan(callsBefore));
  });

  it("expands a session's child process tree on demand and kills a child process", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    fetchSystemProcesses.mockResolvedValue({
      ...localProcs,
      totalCount: 2,
      processes: localProcs.processes.filter((p) => p.sessionId === "backend-1"),
    });
    killSystemProcess.mockResolvedValue(undefined);

    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");
    expect(fetchSystemProcesses).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Show processes for backend-1" }));
    await waitFor(() => expect(fetchSystemProcesses).toHaveBeenCalledWith("backend-1"));
    const treeRows = await screen.findAllByTestId("resource-session-process");
    expect(treeRows.map((row) => row.textContent)).toEqual([
      expect.stringContaining("zsh"),
      expect.stringContaining("cargo"),
    ]);

    fireEvent.click(screen.getByRole("button", { name: "Kill process cargo (4299)" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    fireEvent.click(within(confirm).getByRole("button", { name: "Kill process" }));
    await waitFor(() => expect(killSystemProcess).toHaveBeenCalledWith(4299, 101));
  });

  it.each([
    ["the Processes tab", { name: /Processes/ }, "tab"],
    ["an expanded session", { name: "Show processes for backend-1" }, "button"],
  ] as const)("keeps asking an update-required host for processes in %s, but less often", async (_where, query, role) => {
    vi.useFakeTimers();
    try {
      fetchSystemResources.mockResolvedValue(snapshot);
      withHosts([pairedHost("h-old", "old-box")]);
      fetchPairedResources.mockResolvedValue({ status: "sampled", snapshot });
      fetchPairedProcesses.mockResolvedValueOnce({ status: "update-required" });
      fetchPairedProcesses.mockResolvedValue({ status: "sampled", snapshot: localProcs });

      render(<SystemResourcesDialog onClose={() => undefined} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      const machine = screen.getAllByTestId("resource-machine")[1]!;
      fireEvent.click(within(machine).getByRole(role, query));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(fetchPairedProcesses).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(SSH_RESOURCE_SAMPLE_INTERVAL_MS - 1);
      });
      expect(fetchPairedProcesses).toHaveBeenCalledTimes(1);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1);
      });
      expect(fetchPairedProcesses).toHaveBeenCalledTimes(2);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(RESOURCE_SAMPLE_INTERVAL_MS);
      });
      expect(fetchPairedProcesses).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("handles paired update-required, repair-required, and remote process kill while keeping session kill hidden", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    withHosts([
      pairedHost("h-e2e", "box-e2e"),
      pairedHost("h-oldproc", "box-oldproc"),
      pairedHost("h-legacy", "box-legacy"),
    ]);
    fetchPairedResources.mockImplementation(async (host: { hostId: string }) => ({
      status: "sampled",
      snapshot: {
        ...snapshot,
        platform: "linux",
        sessions: [
          { sessionId: `remote-${host.hostId}`, pid: 500, worktreePath: "proj", cpuPercent: 5, residentBytes: 1024 ** 2, processCount: 2 },
        ],
      },
    }));
    fetchPairedProcesses.mockImplementation(async (host: { hostId: string }) => {
      if (host.hostId === "h-oldproc") return { status: "update-required" };
      if (host.hostId === "h-legacy") return { status: "repair-required" };
      return {
        status: "sampled",
        snapshot: {
          sampledAtMs: 1,
          platform: "linux",
          totalCount: 1,
          truncated: false,
          processes: [{ pid: 777, parentPid: 500, name: "rustc", startedAt: 888, cpuPercent: 99, residentBytes: 1024 ** 3 }],
          unavailable: [],
        },
      };
    });
    killPairedProcess.mockResolvedValue(undefined);

    render(<SystemResourcesDialog onClose={() => undefined} />);
    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(4));

    const byLabel = (label: string) =>
      screen.getAllByTestId("resource-machine").find((el) => el.getAttribute("aria-label") === label)!;

    expect(within(byLabel("box-e2e")).queryByRole("button", { name: /Kill session/ })).not.toBeInTheDocument();

    fireEvent.click(within(byLabel("box-oldproc")).getByRole("tab", { name: /Processes/ }));
    expect(await within(byLabel("box-oldproc")).findByTestId("process-list-notice")).toHaveTextContent(
      "Update Ferryx on box-oldproc to inspect and terminate processes.",
    );

    fireEvent.click(within(byLabel("box-legacy")).getByRole("tab", { name: /Processes/ }));
    expect(await within(byLabel("box-legacy")).findByTestId("process-list-notice")).toHaveTextContent(
      "box-legacy was added with a method Ferryx no longer supports. Add it again with your Ferryx account.",
    );

    fireEvent.click(within(byLabel("box-e2e")).getByRole("tab", { name: /Processes/ }));
    await within(byLabel("box-e2e")).findByTestId("resource-process-row");
    fireEvent.click(within(byLabel("box-e2e")).getByRole("button", { name: "Kill process rustc (777)" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    expect(confirm).toHaveTextContent("Host: box-e2e");
    fireEvent.click(within(confirm).getByRole("button", { name: "Kill process" }));
    await waitFor(() =>
      expect(killPairedProcess).toHaveBeenCalledWith({ hostId: "h-e2e", generation: "3" }, 777, 888),
    );
  });

  it("samples and kills processes on an SSH host", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "ssh-box", label: "build-ssh", hostname: "100.65.1.1", source: "manual", authMethod: "agent" },
    ]);
    fetchSshResources.mockResolvedValue({
      status: "sampled",
      snapshot: { ...snapshot, platform: "posix", sessions: [] },
    });
    fetchSshProcesses.mockResolvedValue({
      status: "sampled",
      snapshot: {
        sampledAtMs: 1,
        platform: "posix",
        totalCount: 1,
        truncated: false,
        processes: [{ pid: 333, parentPid: 1, name: "python3", startedAt: 20261223120000, cpuPercent: 12, residentBytes: 50 * 1024 ** 2 }],
        unavailable: [],
      },
    });
    killSshProcess.mockResolvedValue(undefined);

    render(<SystemResourcesDialog onClose={() => undefined} />);
    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));

    const sshCard = screen.getAllByTestId("resource-machine")[1]!;
    fireEvent.click(within(sshCard).getByRole("tab", { name: /Processes/ }));
    await within(sshCard).findByTestId("resource-process-row");

    fireEvent.click(within(sshCard).getByRole("button", { name: "Kill process python3 (333)" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    expect(confirm).toHaveTextContent("Host: build-ssh");
    fireEvent.click(within(confirm).getByRole("button", { name: "Kill process" }));
    await waitFor(() =>
      expect(killSshProcess).toHaveBeenCalledWith({ id: "ssh-box" }, 333, 20261223120000),
    );
  });

  it("guards backdrop, deduplicates rapid kill clicks, prioritizes modal Escape over search input, and refreshes processes on Refresh now", async () => {
    let finishKill!: () => void;
    fetchSystemResources.mockResolvedValue(snapshot);
    fetchSystemProcesses.mockResolvedValue(localProcs);
    killSystemProcess.mockImplementation(
      () => new Promise<void>((resolve) => {
        finishKill = resolve;
      }),
    );
    const onClose = vi.fn();
    render(<SystemResourcesDialog onClose={onClose} />);
    await screen.findAllByTestId("resource-session-row");

    fireEvent.click(screen.getByRole("tab", { name: /Processes/ }));
    await screen.findAllByTestId("resource-process-row");

    // Header "Refresh now" must refresh the active Processes tab too.
    const processCallsBeforeRefresh = fetchSystemProcesses.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Refresh now" }));
    await waitFor(() => expect(fetchSystemProcesses.mock.calls.length).toBeGreaterThan(processCallsBeforeRefresh));

    // Type into process search, then open Kill process modal and press Escape from the search input.
    const search = screen.getByRole("searchbox", { name: "Filter processes" }) as HTMLInputElement;
    fireEvent.change(search, { target: { value: "cargo" } });
    fireEvent.click(screen.getByRole("button", { name: "Kill process cargo (4299)" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    expect(document.activeElement).toBe(within(confirm).getByRole("button", { name: "Cancel" }));

    // Clicking the outer backdrop while modal is open dismisses ONLY the modal, not the parent dialog.
    const dialog = screen.getByRole("dialog", { name: "System resources" });
    fireEvent.mouseDown(dialog.parentElement!);
    expect(screen.queryByRole("alertdialog", { name: "Kill process" })).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();

    // Open modal again, dispatch Escape targeting the non-empty search box: modal must close first.
    fireEvent.click(screen.getByRole("button", { name: "Kill process cargo (4299)" }));
    expect(screen.getByRole("alertdialog", { name: "Kill process" })).toBeInTheDocument();
    fireEvent.keyDown(search, { key: "Escape" });
    expect(screen.queryByRole("alertdialog", { name: "Kill process" })).not.toBeInTheDocument();
    expect(search.value).toBe("cargo");
    expect(onClose).not.toHaveBeenCalled();

    // Rapid double-click on confirm must only invoke killSystemProcess once, and backdrop is ignored while killing.
    fireEvent.click(screen.getByRole("button", { name: "Kill process cargo (4299)" }));
    const confirm2 = screen.getByRole("alertdialog", { name: "Kill process" });
    const confirmButton = within(confirm2).getByRole("button", { name: "Kill process" });
    fireEvent.click(confirmButton);
    fireEvent.click(confirmButton);
    expect(killSystemProcess).toHaveBeenCalledTimes(1);

    fireEvent.mouseDown(dialog.parentElement!);
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("alertdialog", { name: "Kill process" })).toBeInTheDocument();

    await act(async () => {
      finishKill();
    });
    await waitFor(() => expect(screen.queryByRole("alertdialog", { name: "Kill process" })).not.toBeInTheDocument());
  });

  it("keeps Tab inside the process confirmation and returns focus to the button that opened it", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    fetchSystemProcesses.mockResolvedValue(localProcs);
    let finishKill!: () => void;
    killSystemProcess.mockImplementation(
      () => new Promise<void>((resolve) => {
        finishKill = resolve;
      }),
    );
    render(<SystemResourcesDialog onClose={() => undefined} />);
    await screen.findAllByTestId("resource-session-row");
    fireEvent.click(screen.getByRole("tab", { name: /Processes/ }));
    await screen.findAllByTestId("resource-process-row");

    const opener = screen.getByRole("button", { name: "Kill process cargo (4299)" });
    opener.focus();
    fireEvent.click(opener);
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    const cancel = within(confirm).getByRole("button", { name: "Cancel" });
    const kill = within(confirm).getByRole("button", { name: "Kill process" });
    expect(cancel).toHaveFocus();
    fireEvent.keyDown(cancel, { key: "Tab", shiftKey: true });
    expect(kill).toHaveFocus();
    fireEvent.keyDown(kill, { key: "Tab" });
    expect(cancel).toHaveFocus();
    fireEvent.click(cancel);
    expect(opener).toHaveFocus();

    // While the kill runs, both buttons are disabled and another row cannot take over the confirmation.
    fireEvent.click(opener);
    const pending = screen.getByRole("alertdialog", { name: "Kill process" });
    fireEvent.click(within(pending).getByRole("button", { name: "Kill process" }));
    fireEvent.keyDown(document.body, { key: "Tab" });
    expect(pending).toHaveFocus();
    fireEvent.click(screen.getByRole("button", { name: "Kill process worker-daemon (9001)" }));
    expect(pending).toHaveTextContent("Kill cargo (PID 4299)?");

    // The killed row leaves the list, so focus lands on the dialog.
    await act(async () => {
      finishKill();
    });
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "System resources" })).toHaveFocus();
  });

  it("shows repair-required notice for paired hosts and polls them less often", async () => {
    vi.useFakeTimers();
    try {
      fetchSystemResources.mockResolvedValue(snapshot);
      withHosts([pairedHost("h-legacy", "legacy-box")]);
      fetchPairedResources.mockResolvedValue({ status: "repair-required" });

      render(<SystemResourcesDialog onClose={() => undefined} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });

      const machines = screen.getAllByTestId("resource-machine");
      expect(machines[1]).toHaveTextContent(
        "legacy-box was added with a method Ferryx no longer supports. Add it again with your Ferryx account.",
      );
      expect(fetchPairedResources).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(6000);
      });
      expect(fetchPairedResources).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("resumes normal sampling of an update-required host once it has been updated", async () => {
    vi.useFakeTimers();
    try {
      fetchSystemResources.mockResolvedValue(snapshot);
      withHosts([pairedHost("h-old", "old-box")]);
      fetchPairedResources.mockResolvedValueOnce({ status: "update-required" });
      fetchPairedResources.mockResolvedValue({ status: "sampled", snapshot });

      render(<SystemResourcesDialog onClose={() => undefined} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      const notice = "Update Ferryx on old-box to see its resources.";
      expect(screen.getAllByTestId("resource-machine")[1]).toHaveTextContent(notice);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(SSH_RESOURCE_SAMPLE_INTERVAL_MS);
      });
      expect(screen.getAllByTestId("resource-machine")[1]).not.toHaveTextContent(notice);
      expect(fetchPairedResources).toHaveBeenCalledTimes(2);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(RESOURCE_SAMPLE_INTERVAL_MS);
      });
      expect(fetchPairedResources).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("attributes SSH session tree kills to the owning terminal session", async () => {
    fetchSystemResources.mockResolvedValue(snapshot);
    listSshHosts.mockResolvedValue([
      { id: "ssh-box", label: "build-ssh", hostname: "100.65.1.1", source: "manual", authMethod: "agent" },
    ]);
    fetchSshResources.mockResolvedValue({
      status: "sampled",
      snapshot: {
        ...snapshot,
        platform: "posix",
        sessions: [
          {
            sessionId: "ssh-sess-1",
            pid: 500,
            worktreePath: "/home/dev/repo",
            cpuPercent: 25,
            residentBytes: 100 * 1024 ** 2,
            processCount: 2,
            processName: "cargo",
          },
        ],
      },
    });
    fetchSshProcesses.mockResolvedValue({
      status: "sampled",
      snapshot: {
        sampledAtMs: 1,
        platform: "posix",
        totalCount: 2,
        truncated: false,
        processes: [
          { pid: 500, parentPid: 1, name: "bash", startedAt: 10, cpuPercent: 0.1, residentBytes: 10 * 1024 ** 2 },
          { pid: 501, parentPid: 500, name: "cargo", startedAt: 11, cpuPercent: 24.9, residentBytes: 90 * 1024 ** 2 },
        ],
        unavailable: [],
      },
    });

    render(<SystemResourcesDialog onClose={() => undefined} />);
    await waitFor(() => expect(screen.getAllByTestId("resource-machine")).toHaveLength(2));

    const sshCard = screen.getAllByTestId("resource-machine")[1]!;
    fireEvent.click(within(sshCard).getByRole("button", { name: "Show processes for cargo" }));
    await within(sshCard).findAllByTestId("resource-session-process");

    fireEvent.click(within(sshCard).getByRole("button", { name: "Kill process cargo (501)" }));
    const confirm = screen.getByRole("alertdialog", { name: "Kill process" });
    expect(confirm).toHaveTextContent("Belongs to terminal session ssh-sess-1.");
  });
});
