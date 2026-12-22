// The supervisor lease on the remote panel: which machine is the one account supervisor host,
// and the standby cards and lease warnings shown above the shared PanelSurface.
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorHubState, SupervisorSnapshot } from "../../lib/supervisorModel";
import { normalizeUnified } from "../../lib/unifiedSupervisor";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import { accountHost, newHostMemory, panelClaimants, pendingHint, type PhoneSupervisor } from "../home/usePhoneSupervisor";
import type { AdoptArchivedResult } from "../remoteSupervisor";
import { supervisorLeaseCards } from "./leaseCards";
import { unmappedHostsText } from "../../components/supervisorPanel/LeaseStatus";
import { noHubHostMessage, pickSetupHost } from "./panelHost";

afterEach(cleanup);

function snapshot(overrides: Partial<SupervisorSnapshot> = {}): SupervisorSnapshot {
  return { hub: { available: true, running: true }, lanes: [], watched: [], actions: [], ...overrides };
}

function machine(overrides: Partial<SupervisorMachineView> & Pick<SupervisorMachineView, "machineId">): SupervisorMachineView {
  return { label: overrides.machineId, state: "ok", snapshot: snapshot(), error: null, ...overrides };
}

const unifiedWire = {
  identity: { supervisorId: "s-1", ownerPrincipal: "desktop:qa-owner" },
  projects: [{ projectId: "p-1", name: "qa-supervisor" }],
  goals: [{ goalId: "g-1", supervisorId: "s-1", projectId: "p-1", laneKey: "sv-1", title: "Write result.txt", runState: "running",
    stateDetail: null, revision: 2, pendingWaits: [], nextTrigger: null, updatedAt: "", mode: "full", turnLimit: 20, turnsUsed: 1, grant: ["edit"] }],
  health: { state: "ready", generation: 1, pid: 3, capabilities: [], serverVersion: null, fault: null, detail: null, queuedDecisions: 0 },
};
const live = normalizeUnified(unifiedWire)!;
const archived = normalizeUnified({ ...unifiedWire, identity: { supervisorId: "s-old", ownerPrincipal: "desktop:qa-owner" } })!;

// The removed manual move, built by concatenation so a search for it finds only real code.
const MOVE_LABEL = ["Move", "supervisor", "here"].join(" ");
const MOVE_TEST_ID = ["supervisor", "move", "here"].join("-");

const standbyHub = (over: Partial<SupervisorHubState> = {}) =>
  snapshot({ hub: { available: true, running: false, role: "standby", holderMachineId: "studio", holderLabel: "Studio", ...over } });

function renderLease(
  machines: SupervisorMachineView[],
  over: Partial<Pick<PhoneSupervisor, "adoptArchived" | "host">> = {},
) {
  const supervisor = {
    machines,
    host: null,
    adoptArchived: vi.fn(async (): Promise<AdoptArchivedResult> => ({ kind: "ok", adopted: 1 })),
    ...over,
  };
  const node = supervisorLeaseCards(supervisor, true);
  render(<>{node}</>);
  return { supervisor, node };
}

describe("the account supervisor host", () => {
  it("picks the lease holder as the one account supervisor, not a standby's own hub", () => {
    const memory = newHostMemory();
    const machines = [
      machine({ machineId: "laptop", label: "Laptop", snapshot: snapshot({ hub: { available: true, running: false, role: "standby", holderMachineId: "studio", holderLabel: "Studio" }, supervisor: archived }) }),
      machine({ machineId: "studio", label: "Studio", snapshot: snapshot({ hub: { available: true, running: true, role: "holder" }, supervisor: live }) }),
    ];
    const host = accountHost(machines, memory, () => null);
    expect(host).toMatchObject({ machineId: "studio", label: "Studio", connection: "live" });
    expect(host!.view.identity?.supervisorId).toBe("s-1");
    // The panel pins the holder alone: the standby's archived supervisor never claims it.
    expect(panelClaimants(machines, host).map((claimant) => claimant.machineId)).toEqual(["studio"]);
    // The holder drops off: the last known holder stays, disconnected; the standby never replaces it.
    const gone = [machines[0]!, machine({ machineId: "studio", label: "Studio", state: "offline", snapshot: null })];
    expect(accountHost(gone, memory, () => null)).toMatchObject({ machineId: "studio", connection: "disconnected" });
  });

  it("lets every older daemon naming a supervisor claim the panel, so two of them pin nothing", () => {
    const machines = [
      machine({ machineId: "studio", snapshot: snapshot({ supervisor: live }) }),
      machine({ machineId: "laptop", snapshot: snapshot({ supervisor: live }) }),
    ];
    const host = accountHost(machines, newHostMemory(), () => null);
    expect(panelClaimants(machines, host).map((claimant) => claimant.machineId).sort()).toEqual(["laptop", "studio"]);
    expect(panelClaimants(machines, null)).toEqual([]);
  });

  it("follows the holder a SUPERVISOR_STANDBY refusal named", () => {
    const memory = newHostMemory();
    const machines = [
      machine({ machineId: "laptop", snapshot: snapshot({ hub: { available: true, running: true, role: "holder" }, supervisor: live }) }),
      machine({ machineId: "studio", label: "Studio", snapshot: snapshot({ hub: { available: true, running: true }, supervisor: live }) }),
    ];
    expect(accountHost(machines, memory, () => null)?.machineId).toBe("laptop");
    const stale = [machine({ machineId: "laptop", snapshot: snapshot({ hub: { available: true, running: true }, supervisor: live }) }), machines[1]!];
    expect(accountHost(stale, newHostMemory(), () => null)?.machineId).toBe("laptop");
    expect(accountHost(stale, memory, () => null, "studio")?.machineId).toBe("studio");
  });

  it("never takes a standby's archived supervisor as the account view, even when a hint or the last holder names it", () => {
    const machines = [machine({ machineId: "laptop", snapshot: snapshot({ hub: { available: true, running: false, role: "standby" }, supervisor: archived }) })];
    const hinted = newHostMemory();
    expect(accountHost(machines, hinted, () => null, "laptop")).toBeNull();
    expect(hinted.lastSeen.has("laptop")).toBe(false);
    const remembered = newHostMemory();
    remembered.lastHolder = "laptop";
    expect(accountHost(machines, remembered, () => null)).toBeNull();
  });

  it("drops the holder hint once any snapshot reports a holder", () => {
    const standbyOnly = [machine({ machineId: "laptop", snapshot: snapshot({ hub: { available: true, running: false, role: "standby" } }) })];
    expect(pendingHint(standbyOnly, "studio")).toBe("studio");
    expect(pendingHint([], "studio")).toBe("studio");
    const holder = [...standbyOnly, machine({ machineId: "desk", snapshot: snapshot({ hub: { available: true, running: true, role: "holder" } }) })];
    expect(pendingHint(holder, "studio")).toBeNull();
    const provisional = [machine({ machineId: "desk", snapshot: snapshot({ hub: { available: true, running: true, role: "provisional" } }) })];
    expect(pendingHint(provisional, "studio")).toBeNull();
  });

  it("never turns a standby on: setup goes to a stopped computer that is not on standby", () => {
    const stoppedStandby = machine({ machineId: "laptop", snapshot: standbyHub() });
    expect(pickSetupHost(null, [stoppedStandby])).toEqual({ kind: "none" });
    const stopped = machine({ machineId: "desk", label: "Desk", snapshot: snapshot({ hub: { available: true, running: false } }) });
    expect(pickSetupHost(null, [stoppedStandby, stopped])).toEqual({ kind: "host", machineId: "desk", label: "Desk" });
  });

  it("names the computer that runs the supervisor when it does not answer", () => {
    expect(noHubHostMessage(null, [machine({ machineId: "laptop", snapshot: standbyHub() })])).toContain("The supervisor runs on Studio,");
    expect(noHubHostMessage(null, [])).toContain("No computer is ready");
  });
});

describe("supervisor lease cards", () => {
  it("shows nothing when no computer is on standby or has a lease warning", () => {
    const { node } = renderLease([machine({ machineId: "studio", snapshot: snapshot({ hub: { available: true, running: true, role: "holder" } }) })]);
    expect(node).toBeNull();
  });

  it("shows standby for that computer with neither a move nor Turn on", () => {
    renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: standbyHub() })]);
    expect(screen.getByTestId("supervisor-standby-text")).toHaveTextContent("Supervisor runs on Studio.");
    expect(screen.queryByRole("button", { name: "Turn on" })).toBeNull();
    expect(screen.queryByRole("button", { name: MOVE_LABEL })).toBeNull();
    expect(screen.queryByTestId(MOVE_TEST_ID)).toBeNull();
  });

  it("lists archived goals as adoptable and adopts one on request", async () => {
    const snap = standbyHub({ adoptable: [{ goalId: "old-1", title: "Fix the flaky test", supervisorId: "s-old", fromMachine: "Laptop" }] });
    const { supervisor } = renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: snap })]);
    const goal = screen.getByTestId("supervisor-adoptable-goal");
    expect(goal).toHaveTextContent("Fix the flaky test");
    expect(goal).toHaveTextContent("Adoptable from Laptop");
    await act(async () => fireEvent.click(within(goal).getByRole("button", { name: "Adopt Fix the flaky test" })));
    expect(supervisor.adoptArchived).toHaveBeenCalledWith("laptop", ["old-1"]);
  });

  it("says when the standby is not paired to the holder and when goals name an unmapped host", () => {
    renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: standbyHub({ holderPaired: false, unmappedHosts: ["host-9"] }) })]);
    expect(screen.getByTestId("supervisor-standby-unpaired")).toHaveTextContent("Laptop is not paired to Studio");
    expect(screen.getByTestId("supervisor-standby-unmapped")).toHaveTextContent("host-9");
  });

  it("never prints raw relay host keys or ids: unmapped ones are counted, an opaque source is another computer", () => {
    const snap = standbyHub({
      unmappedHosts: [
        "unmapped:https://relay.ferryx.dev/host/144b31e7-c956-4819-ac1f-a27fa89bcd77",
        "unmapped:https://relay.ferryx.dev/host/36b219b4-88e1-4612-9ac2-d41bd4830064",
      ],
      adoptable: [{ goalId: "g", title: "Ship it", supervisorId: "s", fromMachine: "7e0e383d-3528-4466-acb3-d7263f47963c" }],
    });
    renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: snap })]);
    const unmapped = screen.getByTestId("supervisor-standby-unmapped");
    expect(unmapped).toHaveTextContent("Some goals name 2 computers Laptop does not know.");
    expect(unmapped.textContent).not.toMatch(/relay\.ferryx\.dev|unmapped:/);
    expect(screen.getByTestId("supervisor-adoptable-goal")).toHaveTextContent("Adoptable from another computer");
  });

  it("names readable unmapped hosts and counts the rest", () => {
    expect(unmappedHostsText(["host-9", "unmapped:https://relay.ferryx.dev/host/a"])).toBe("computers (host-9, 1 other)");
    expect(unmappedHostsText(["unmapped:https://relay.ferryx.dev/host/a"])).toBe("a computer");
    expect(unmappedHostsText(["host-9"])).toBe("a computer (host-9)");
  });

  it("keeps a healthy standby quiet: a live holder's lease and the dropped-update history are no warning", () => {
    const snap = standbyHub({
      observeDropped: 2,
      holderView: { reachedAtMs: 1, error: null },
      promotionBlockReason: "this machine's checkpoint cp-1 is stale; the lease records cp-9",
      promotionBlockCode: "CHECKPOINT_STALE",
    });
    renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: snap })]);
    expect(screen.queryByTestId("supervisor-lease-notice")).toBeNull();
  });

  it("warns about a blocked takeover on a standby that cannot read the holder", () => {
    const snap = standbyHub({
      observeDropped: 2,
      holderView: { reachedAtMs: 1, error: { code: "HOST_UNAVAILABLE", message: "offline" } },
      promotionBlockReason: "this machine has no checkpoint; the lease records cp-9",
    });
    renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: snap })]);
    const notices = screen.getAllByTestId("supervisor-lease-notice");
    expect(notices.map((notice) => notice.dataset.kind)).toEqual(["promotion-blocked"]);
    expect(notices[0]).toHaveTextContent("this machine has no checkpoint; the lease records cp-9");
    expect(notices[0]).toHaveTextContent('Run "ferryx hub move-here" on the machine that should take over.');
  });

  it("suppresses HUB_STOPPED, unpaired observe-dropped, and unnamed account machine count noise", () => {
    const snap = standbyHub({
      holderPaired: false,
      observeDropped: 66,
      promotionBlockCode: "HUB_STOPPED",
      promotionBlockReason: "the hub is stopped on this machine, so it does not take over",
      machinesWithoutLease: ["7 unpaired machines"],
    });
    renderLease([machine({ machineId: "laptop", label: "Laptop", snapshot: snap })]);
    expect(screen.queryByTestId("supervisor-lease-notice")).toBeNull();
    expect(screen.getByTestId("supervisor-standby-unpaired")).toBeInTheDocument();
  });

  it("warns on the holder about hosts its fence cannot reach and offers no move there", () => {
    const snap = snapshot({ hub: { available: true, running: true, role: "holder", unreachableHosts: ["Laptop"], observeDropped: 0 } });
    renderLease([machine({ machineId: "studio", label: "Studio", snapshot: snap })]);
    const notice = screen.getByTestId("supervisor-lease-notice");
    expect(notice.dataset.kind).toBe("unreachable-hosts");
    expect(notice).toHaveTextContent("The supervisor cannot reach Laptop.");
    expect(screen.queryByTestId("supervisor-standby")).toBeNull();
    expect(screen.queryByTestId(MOVE_TEST_ID)).toBeNull();
  });
});
