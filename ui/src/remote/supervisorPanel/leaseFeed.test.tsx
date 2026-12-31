// The supervisor lease on the phone as chat messages: what each computer reports becomes a
// supervisor message, and where the supervisor runs or what it cannot reach says nothing.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorHubState, SupervisorSnapshot } from "../../lib/supervisorModel";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { PhoneSupervisor } from "../home/usePhoneSupervisor";
import type { AdoptArchivedResult } from "../remoteSupervisor";
import { supervisorLeaseNotices } from "./leaseFeed";

afterEach(cleanup);

const PRO = "79b83fa8-0f6d-4f0c-9a59-0d2b6f0b8a11";
const AIR = "7e0e383d-3528-4466-acb3-d7263f47963c";

function snapshot(hub: SupervisorHubState): SupervisorSnapshot {
  return { hub, lanes: [], watched: [], actions: [] };
}

function machine(machineId: string, label: string, hub: SupervisorHubState, state: SupervisorMachineView["state"] = "ok"): SupervisorMachineView {
  return { machineId, label, state, snapshot: snapshot(hub), error: null };
}

const holder = (over: Partial<SupervisorHubState> = {}): SupervisorHubState => ({ available: true, running: true, role: "holder", ...over });
const standby = (over: Partial<SupervisorHubState> = {}): SupervisorHubState => ({
  available: true,
  running: false,
  role: "standby",
  holderMachineId: PRO,
  holderLabel: "MacBook Pro",
  holderPaired: true,
  holderView: { reachedAtMs: 1, error: null },
  ...over,
});

function notices(machines: SupervisorMachineView[], over: Partial<Pick<PhoneSupervisor, "adoptArchived">> = {}) {
  const supervisor = {
    machines,
    adoptArchived: vi.fn(async (): Promise<AdoptArchivedResult> => ({ kind: "ok", adopted: 1 })),
    ...over,
  };
  return { supervisor, list: supervisorLeaseNotices(supervisor) };
}

function renderNotices(list: ReturnType<typeof supervisorLeaseNotices>) {
  render(<>{list.map((notice) => <div key={notice.key}>{notice.body}</div>)}</>);
}

describe("supervisor lease news on the phone", () => {
  it("says nothing on a healthy first connect: a holder and a standby whose holder answers", () => {
    const { list } = notices([
      machine(PRO, "MacBook Pro", holder({ observeDropped: 0, unreachableHosts: [] })),
      machine(AIR, "MacBook Air", standby({
        observeDropped: 5,
        promotionBlockCode: "CHECKPOINT_STALE",
        promotionBlockReason: "this machine's checkpoint cp-1 is stale; the lease records cp-9",
        unmappedHosts: ["host-9"],
      })),
    ]);
    expect(list).toEqual([]);
  });

  it("never says where the supervisor runs or what is out of reach", () => {
    const { list } = notices([
      machine(PRO, "MacBook Pro", holder({ unreachableHosts: ["MacBook Air"], unmappedHosts: ["host-9"] }), "offline"),
      machine(AIR, "MacBook Air", standby({
        holderPaired: false,
        holderPairingReason: "pair it from MacBook Pro",
        holderView: { reachedAtMs: 1, error: { code: "HOST_UNAVAILABLE", message: "offline" } },
        promotionBlockReason: "this machine has no checkpoint",
      })),
    ]);
    expect(list).toEqual([]);
  });

  it("asks to adopt archived goals inline", async () => {
    const adoptArchived = vi.fn(async (): Promise<AdoptArchivedResult> => ({ kind: "ok", adopted: 1 }));
    const { list } = notices(
      [
        machine(PRO, "MacBook Pro", holder()),
        machine(AIR, "MacBook Air", standby({
          adoptable: [{ goalId: "old-1", title: "Fix the flaky test", supervisorId: "s-old", fromMachine: AIR }],
        })),
      ],
      { adoptArchived },
    );
    renderNotices(list);
    expect(screen.getByTestId("supervisor-adoptable")).toHaveTextContent("A goal from an earlier supervisor is still open.");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Adopt Fix the flaky test" }));
    });
    expect(adoptArchived).toHaveBeenCalledWith(AIR, ["old-1"]);
  });

});
