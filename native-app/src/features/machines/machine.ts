// One computer as the lists and screens show it.
import type { SavedHost } from "../../../modules/ferryx-migration";
import type { Phase } from "../../connection/machine";
import type { Route, Target } from "../../connection/types";
import type { AccountComputer } from "../account/service";
import type { AgentCounts } from "./agents";

export type Machine = {
  /** Names the computer in routes: it does not change while the computer is known. */
  key: string;
  name: string;
  /** Null when the phone holds no token for it: it has to be paired again. */
  target: Target | null;
  platform?: string;
  /** Seconds since 1970. */
  lastSeenAt?: number;
  /** What the account service says; null for a computer it does not know. */
  listed: boolean | null;
  /** The paired computer that was open last. */
  lastUsed: boolean;
  phase: Phase | null;
  route: Route | null;
  latencyMs: number | null;
  agents: AgentCounts | null;
};

/** What is known without a connection. */
export type Listed = Omit<Machine, "phase" | "route" | "latencyMs" | "agents">;

const byName = (a: Listed, b: Listed) => a.name.localeCompare(b.name);

/** The computers of the account, then those that were paired without it. */
export function computerRows(computers: readonly AccountComputer[], hosts: readonly SavedHost[]): Listed[] {
  const ofAccount = computers.map(({ machineId, name, platform, lastSeenAt, online }): Listed => {
    const target: Target = { kind: "account", machineId, name: name ?? machineId };
    return { key: `account:${machineId}`, name: target.name, target, platform, lastSeenAt, listed: online, lastUsed: false };
  });
  const known = new Set(computers.map(({ machineId }) => machineId));
  // A computer that joined the account since is one computer, reached through the account.
  const paired = hosts.filter(({ computer }) => !computer || !known.has(computer.machineId));
  return [
    ...ofAccount.sort(byName),
    ...paired.map(({ hostId, name, active, computer }): Listed => ({
      key: `paired:${hostId}`, name, target: computer && { kind: "paired", computer, name }, listed: null, lastUsed: active,
    })).sort(byName),
  ];
}
