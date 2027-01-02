import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { AgentAccountProfile } from "../../lib/agentAccounts";
import type { HostResourceSnapshot } from "../../lib/systemResources";
import { PhoneFleetView, type PhoneFleetHost } from "./PhoneFleetView";

afterEach(() => {
  cleanup();
});

const NOW = 1_700_000_000_000;

function sample(overrides: Partial<HostResourceSnapshot> = {}): HostResourceSnapshot {
  return {
    sampledAtMs: NOW,
    platform: "linux",
    cpuCount: 8,
    cpuUtilization: 0.25,
    cpuIdleRatio: 0.75,
    loadAverage1m: 7.5,
    memoryPressure: "Nominal",
    memoryTotalBytes: 32 * 1024 ** 3,
    memoryUsedBytes: 8 * 1024 ** 3,
    swapTotalBytes: null,
    swapUsedBytes: null,
    uptimeSeconds: 100,
    diskTotalBytes: 500 * 1024 ** 3,
    diskFreeBytes: 200 * 1024 ** 3,
    processCount: 10,
    sessions: [],
    unavailable: [],
    heldCores: 0,
    ...overrides,
  };
}

const hosts: PhoneFleetHost[] = [
  { hostId: "h-mac", generation: "1", name: "mac", displayName: "Studio Mac" },
  { hostId: "h-linux", generation: "1", name: "omarchy" },
  { hostId: "h-old", generation: "1", name: "old-box" },
  { hostId: "h-off", generation: "1", name: "offline-box" },
];

const samples: Record<string, HostResourceSnapshot> = {
  "h-mac": sample({ cpuCount: 12, memoryPressure: "Critical", heldCores: 6 }),
  "h-linux": sample(),
  "h-old": sample({ sampledAtMs: NOW - 120_000 }),
};

function pairedCall() {
  return vi.fn(async (_command: "paired_host_operation", args: { request: unknown }) => {
    const { hostId } = args.request as { hostId: string };
    const data = samples[hostId];
    if (!data) throw { code: "HOST_UNREACHABLE", message: "offline" };
    return { hostId, result: { kind: "resources", data } };
  });
}

const account: AgentAccountProfile = {
  id: "work",
  provider: "claude",
  label: "Work",
  enabled: true,
  claudeUsageProbeOptIn: false,
  homeDirName: "work",
  createdAtMs: 1,
  lastQuota: null,
  quotaBlockedUntilMs: null,
};

function hostCard(name: string): HTMLElement {
  return screen.getByRole("region", { name });
}

describe("PhoneFleetView", () => {
  it("shows online, stale and offline hosts with pressure, open seats and the heavy window", async () => {
    const call = pairedCall();
    render(<PhoneFleetView hosts={hosts} call={call} now={() => NOW} />);

    await waitFor(() => expect(hostCard("offline-box")).toHaveAttribute("data-host-state", "offline"));
    await waitFor(() => expect(hostCard("Studio Mac")).toHaveAttribute("data-host-state", "online"));
    expect(hostCard("omarchy")).toHaveAttribute("data-host-state", "online");
    expect(hostCard("old-box")).toHaveAttribute("data-host-state", "stale");
    expect(within(hostCard("old-box")).getByTestId("phone-fleet-state")).toHaveTextContent("Stale");

    const mac = within(hostCard("Studio Mac"));
    expect(mac.getByTestId("memory-pressure")).toHaveTextContent("Memory Critical");
    // seatCap = max(4, floor(1.5 * 12)) = 18 with no working sessions.
    expect(mac.getByTestId("open-seats")).toHaveTextContent("18 open seats");
    expect(mac.getByTestId("heavy-window")).toHaveTextContent("Heavy window");
    expect(mac.getByTestId("placement-reject")).toHaveTextContent("Critical memory pressure");

    const linux = within(hostCard("omarchy"));
    expect(linux.getByTestId("open-seats")).toHaveTextContent("12 open seats");
    // min(8 * 0.75, 8 - 0) + 2 * 12 = 30; the 7.5 load average is never an input.
    expect(linux.getByTestId("placement-score")).toHaveTextContent("Score 30.0");
    expect(linux.queryByTestId("heavy-window")).not.toBeInTheDocument();

    expect(hostCard("offline-box")).toHaveTextContent("Couldn't reach offline-box; its resources are unknown.");
    expect(hostCard("offline-box")).not.toHaveTextContent("%");
    expect(call.mock.calls.map(([, args]) => (args.request as { hostId: string }).hostId).sort()).toEqual([
      "h-linux", "h-mac", "h-off", "h-old",
    ]);
  });

  it("samples again on refresh", async () => {
    const call = pairedCall();
    render(<PhoneFleetView hosts={hosts.slice(0, 1)} call={call} now={() => NOW} />);
    await waitFor(() => expect(call).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: "Refresh fleet" }));
    await waitFor(() => expect(call).toHaveBeenCalledTimes(2));
  });

  it("keeps succeeded hosts toggled and reverts only the offline host with its code", async () => {
    const toggleAccountOnHost = vi.fn(async (hostId: string) => {
      if (hostId === "h-off") throw { code: "OFFLINE", message: "host offline" };
    });
    render(
      <PhoneFleetView
        hosts={hosts}
        call={pairedCall()}
        now={() => NOW}
        accounts={[account]}
        toggleAccountOnHost={toggleAccountOnHost}
      />,
    );
    await waitFor(() => expect(hostCard("offline-box")).toHaveAttribute("data-host-state", "offline"));

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Disable Work on all" }));
    });

    const banner = await screen.findByTestId("fleet-toggle-summary");
    expect(banner).toHaveAttribute("role", "alert");
    const failures = within(banner).getAllByTestId("fleet-toggle-failure");
    expect(failures).toHaveLength(1);
    expect(failures[0]).toHaveAttribute("data-host-id", "h-off");
    expect(failures[0]).toHaveAttribute("data-code", "OFFLINE");
    expect(failures[0]).toHaveTextContent("offline-box: That computer is offline.");
    expect(failures[0]).not.toHaveTextContent("OFFLINE");

    expect(screen.getByRole("switch", { name: "Work on Studio Mac" })).toHaveAttribute("aria-checked", "false");
    expect(screen.getByRole("switch", { name: "Work on omarchy" })).toHaveAttribute("aria-checked", "false");
    expect(screen.getByRole("switch", { name: "Work on old-box" })).toHaveAttribute("aria-checked", "false");
    expect(screen.getByRole("switch", { name: "Work on offline-box" })).toHaveAttribute("aria-checked", "true");
    expect(toggleAccountOnHost).toHaveBeenCalledTimes(4);
  });

  it("refuses an invalid account id before contacting any host", async () => {
    const toggleAccountOnHost = vi.fn(async () => undefined);
    render(
      <PhoneFleetView
        hosts={hosts.slice(0, 2)}
        call={pairedCall()}
        now={() => NOW}
        accounts={[{ ...account, id: "../escape", label: "Escape" }]}
        toggleAccountOnHost={toggleAccountOnHost}
      />,
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Enable Escape on all" }));
    });
    const failures = await screen.findAllByTestId("fleet-toggle-failure");
    expect(failures.map((failure) => failure.getAttribute("data-code"))).toEqual(["INVALID_ACCOUNT_ID", "INVALID_ACCOUNT_ID"]);
    expect(toggleAccountOnHost).not.toHaveBeenCalled();
  });
});
