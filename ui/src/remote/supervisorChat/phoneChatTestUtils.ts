// Fake machines for the phone chat tests: each machine's device routes answer from a table of
// `METHOD path` handlers, and every request is recorded per machine.
import { vi } from "vitest";

import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remoteSupervisor";
import type { PhoneChatInputs } from "./PhoneChatPanel";

export type Route = (body: unknown) => SupervisorHttpResponse | "throw";

export type FakeMachine = {
  readonly view: SupervisorMachineView;
  /** `null` = no tunnel to this machine. */
  routes: Record<string, Route> | null;
  readonly requests: string[];
};

export const json = (status: number, value: unknown): SupervisorHttpResponse => ({ status, body: JSON.stringify(value) });

export function fakeMachine(machineId: string, label: string, routes: Record<string, Route> | null): FakeMachine {
  return { view: { machineId, label, state: "ok", snapshot: null, error: null }, routes, requests: [] };
}

export function chatInputs(machines: readonly FakeMachine[], holderMachineId: string | null): PhoneChatInputs {
  const fetchers = new Map<string, SupervisorFetch>();
  for (const machine of machines) {
    fetchers.set(machine.view.machineId, async (path, init) => {
      const key = `${init?.method ?? "GET"} ${path.split("?")[0]}`;
      machine.requests.push(key);
      const route = machine.routes?.[key];
      const answer = route ? route(init?.body ? JSON.parse(init.body) : undefined) : json(404, { error: { code: "NOT_FOUND", message: key } });
      if (answer === "throw") throw new Error("tunnel closed");
      return answer;
    });
  }
  return {
    machines: machines.map((machine) => machine.view),
    holderMachineId,
    fetchFor: (machineId) => {
      const machine = machines.find((entry) => entry.view.machineId === machineId);
      return machine?.routes ? (fetchers.get(machineId) ?? null) : null;
    },
    bus: { subscribe: vi.fn(() => () => {}) },
  };
}

export const THREAD = {
  threadId: "thr-123",
  parentThreadId: null,
  title: "Release notes",
  projectBinding: null,
  workspacePath: null,
  hostId: "mach-holder",
  harnessId: "mhc",
  modelOverride: null,
  permissionMode: "supervised",
  status: "active",
  childCount: 0,
  createdAt: "2026-12-16T00:00:00Z",
  updatedAt: "2026-12-16T00:00:00Z",
};
