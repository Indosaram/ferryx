// What a row says about a computer, in words.
import type { FaultCode } from "../../connection/types";
import { strings } from "../../strings";
import type { Machine } from "./machine";

type Status = { kind: "working" | "waiting" | "done" | "failed" | "offline"; label: string };

/** Faults after which the phone does not know whether the computer still accepts it. */
const UNKNOWN: readonly FaultCode[] = ["MACHINE_KEY_CHANGED", "ACCOUNT_MISMATCH", "ATTACH_STORE_FAILED"];
const UNPAIRED: readonly FaultCode[] = ["REPAIR_REQUIRED", "MISSING_MACHINE"];

export function faultOfMachine({ phase }: Pick<Machine, "phase">): FaultCode | null {
  return phase?.name === "stopped" || phase?.name === "retrying" ? phase.fault.code : null;
}

export function statusOf(machine: Pick<Machine, "phase" | "target" | "listed">): Status {
  const say = strings.machines.status;
  const fault = faultOfMachine(machine);
  if (!machine.target || (fault && UNPAIRED.includes(fault))) return { kind: "waiting", label: say.unpaired };
  if (fault && UNKNOWN.includes(fault)) return { kind: "waiting", label: say.unknown };
  const phase = machine.phase?.name;
  if (phase === "connected" || phase === "checking") return { kind: "done", label: say.online };
  if (fault === "MACHINE_OFFLINE" || machine.listed === false) return { kind: "offline", label: say.offline };
  if (phase === "stopped" || phase === "retrying") return { kind: "failed", label: say.failed };
  return phase === "paused" ? { kind: "offline", label: say.offline } : { kind: "working", label: say.connecting };
}

/** What keeps a computer from answering, in one sentence. */
export function problemOf(machine: Machine): string {
  const say = strings.connection;
  switch (faultOfMachine(machine)) {
    case "UPDATE_REQUIRED":
      return say.updateComputer(machine.name);
    case "DIRECT_ROUTE_UNAVAILABLE":
      return say.noDirectRoute(machine.name);
    default:
      return say.unreachable(machine.name);
  }
}

/** Whether the person can do something about it with one press. */
export const canRetry = (machine: Machine): boolean => statusOf(machine).kind === "failed";

const SYSTEMS: Readonly<Record<string, string>> = { macos: "macOS", darwin: "macOS", windows: "Windows", win32: "Windows", linux: "Linux" };
export const systemOf = (platform: string | undefined): string | undefined => platform && (SYSTEMS[platform.toLowerCase()] ?? platform);

export function lastSeen(seconds: number | undefined): string | undefined {
  if (!seconds) return undefined;
  const when = new Date(seconds * 1_000);
  return Number.isNaN(when.getTime()) ? undefined : strings.machines.lastSeen(when.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" }));
}

/** One quiet line: how it is reached and what its agents do, or when it was there last. */
export function detailOf(machine: Machine): string | undefined {
  const { route, latencyMs, agents } = machine;
  if (!route) return statusOf(machine).kind === "offline" ? lastSeen(machine.lastSeenAt) : undefined;
  return [
    strings.connection.route[route],
    latencyMs === null ? null : strings.machines.milliseconds(Math.round(latencyMs)),
    agents && (strings.machines.agents(agents.running, agents.waiting) || null),
  ]
    .filter((part) => part !== null)
    .join(" · ");
}
