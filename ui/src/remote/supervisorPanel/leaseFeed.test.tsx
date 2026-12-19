// The supervisor lease on the phone as chat messages: what each computer reports becomes a
// supervisor message with readable machine names, and a healthy first connect says nothing.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorHubState, SupervisorSnapshot } from "../../lib/supervisorModel";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { PhoneSupervisor } from "../home/usePhoneSupervisor";
import type { AdoptArchivedResult } from "../remoteSupervisor";
import { accountHostNamer, supervisorLeaseNotices } from "./leaseFeed";

afterEach(cleanup);

const PRO = "79b83fa8-0f6d-4f0c-9a59-0d2b6f0b8a11";
const AIR = "7e0e383d-3528-4466-acb3-d7263f47963c";
const GONE = "44a142c3-1111-4222-8333-944455556666";
const url = (machineId: string) => `https://relay.ferryx.dev/host/${machineId}`;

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
    host: { machineId: PRO, label: "MacBook Pro" } as PhoneSupervisor["host"],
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
        unmappedHosts: [`unmapped:${url(AIR)}`],
      })),
    ]);
    expect(list).toEqual([]);
  });

  it("names unreachable hosts by the account machine their relay URL names, never the URL", () => {
    const { list } = notices([
      machine(PRO, "MacBook Pro", holder({ unreachableHosts: [url(AIR), url(GONE)] })),
      machine(AIR, "MacBook Air", standby()),
    ]);
    renderNotices(list);
    const notice = screen.getByTestId("supervisor-lease-notice");
    expect(notice.dataset.kind).toBe("unreachable-hosts");
    expect(notice).toHaveTextContent("The supervisor cannot reach MacBook Air and 1 other computer. Sessions there wait until they are reachable again.");
    expect(notice.textContent).not.toMatch(/relay\.ferryx\.dev|unmapped:/);
  });

  it("tells about goals held on an unpaired computer only from the holder, by name", () => {
    const { list } = notices([
      machine(PRO, "MacBook Pro", holder({ unmappedHosts: [`unmapped:${url(GONE)}`] })),
      machine(AIR, "MacBook Air", standby({ unmappedHosts: [`unmapped:${url(GONE)}`] })),
    ]);
    renderNotices(list);
    const notice = screen.getByTestId("supervisor-lease-notice");
    expect(notice.dataset.kind).toBe("unmapped");
    expect(notice).toHaveTextContent("Some goals run on a computer, which MacBook Pro is not paired to. I'm holding those goals until it is paired.");
  });

  it("says once that the holder is offline, as a message", () => {
    const { list } = notices([machine(PRO, "MacBook Pro", holder(), "offline"), machine(AIR, "MacBook Air", standby())]);
    renderNotices(list);
    expect(screen.getByTestId("supervisor-lease-notice")).toHaveTextContent("I run on MacBook Pro, and it is offline right now.");
  });

  it("asks to pair an unpaired standby and to adopt archived goals inline", async () => {
    const adoptArchived = vi.fn(async (): Promise<AdoptArchivedResult> => ({ kind: "ok", adopted: 1 }));
    const { list } = notices(
      [
        machine(PRO, "MacBook Pro", holder()),
        machine(AIR, "MacBook Air", standby({
          holderPaired: false,
          holderPairingReason: "pair it from MacBook Pro",
          adoptable: [{ goalId: "old-1", title: "Fix the flaky test", supervisorId: "s-old", fromMachine: AIR }],
        })),
      ],
      { adoptArchived },
    );
    renderNotices(list);
    expect(screen.getByTestId("supervisor-lease-notice")).toHaveTextContent(
      "MacBook Air is not paired to MacBook Pro, so I can't supervise its sessions. To fix: pair it from MacBook Pro.",
    );
    expect(screen.getByTestId("supervisor-adoptable")).toHaveTextContent("A goal from an earlier supervisor is still open.");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Adopt Fix the flaky test" }));
    });
    expect(adoptArchived).toHaveBeenCalledWith(AIR, ["old-1"]);
  });

  it("names a host by its account label and hides one it cannot name", () => {
    const name = accountHostNamer([{ machineId: AIR, label: "MacBook Air" }]);
    expect(name(`unmapped:${url(AIR)}`)).toBe("MacBook Air");
    expect(name(url(encodeURIComponent(AIR)))).toBe("MacBook Air");
    expect(name(url(GONE))).toBeNull();
    expect(name("Desk")).toBe("Desk");
  });
});
