import { ConnectionError } from "../../connection/faults";
import { createLink } from "../../connection/link";
import { fakeApp, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import type { AccountSession, Target } from "../../connection/types";
import type { Entitlement } from "../account/service";
import { openComputer } from "../testing/phone";
import { createRoster, type RosterPorts } from "./roster";

function makeRoster() {
  const clock = manualClock();
  const network = fakeNetwork();
  const app = fakeApp();
  const listeners = new Set<() => void>();
  let current: AccountSession | null = { token: "t1", origin: "https://relay.ferryx.dev", installationId: "p1", deviceName: "Phone" };
  const data: RosterPorts["data"] = {
    session: () => current,
    hosts: () => [],
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    forgetHost: async () => undefined,
    setActiveHost: async () => undefined,
    seen: () => null,
    keepSeen: () => undefined,
  };
  const take = jest.fn((target: Target) => {
    const link = createLink(async () => openComputer().connection, target.kind === "account", {
      clock,
      network: network.port,
      app: app.port,
      access: { session: () => current, sessionEnded: () => {} } as never,
      random: () => 0,
      warn: () => {},
    });
    return { link, update: () => {}, release: () => link.dispose() };
  });
  const engine = { take, forget: jest.fn(async () => undefined), app: app.port, network: network.port };
  const computers = jest.fn(async () => {
    throw new ConnectionError("PLAN_LIMIT", "PLAN_LIMIT", 402);
  });
  let resolveEntitlement: (value: Entitlement) => void = () => {};
  const entitlement = jest.fn(() => new Promise<Entitlement>((resolve) => { resolveEntitlement = resolve; }));
  const roster = createRoster({ engine, data, service: { computers, entitlement }, refused: () => false, clock, leaveAlerts: async () => undefined });
  return {
    roster,
    computers,
    entitlement,
    take,
    resolveEntitlement: (value: Entitlement) => resolveEntitlement(value),
    setSession(next: AccountSession | null) {
      current = next;
      for (const listener of [...listeners]) listener();
    },
  };
}

test("disposing while refresh awaits entitlement does not issue a new computers read", async () => {
  const { roster, computers, resolveEntitlement } = makeRoster();
  await settle();
  expect(roster.state().plan).not.toBeNull();
  const callsBefore = computers.mock.calls.length;
  const pending = roster.refresh();
  roster.dispose();
  resolveEntitlement({ plan: "pro", status: "active" });
  await pending;
  await settle();
  expect(computers.mock.calls.length).toBe(callsBefore);
});

test("signing out while refresh awaits entitlement resets refreshing and ignores the stale result", async () => {
  const { roster, computers, resolveEntitlement, setSession } = makeRoster();
  await settle();
  expect(roster.state().plan).not.toBeNull();
  const pending = roster.refresh();
  expect(roster.state().refreshing).toBe(true);
  setSession(null);
  expect(roster.state().refreshing).toBe(false);
  const callsAfterSignOut = computers.mock.calls.length;
  resolveEntitlement({ plan: "pro", status: "active" });
  await pending;
  await settle();
  expect(computers.mock.calls.length).toBe(callsAfterSignOut);
});
