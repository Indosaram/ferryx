// What a person sees of a connection. Waiting that ends by itself is a spinner; a lasting fault is
// one sentence and what to do about it. No error text of a server or of the core gets here.
import { strings } from "../strings";
import { isTransient } from "./faults";
import type { LinkState } from "./machine";
import type { FaultCode, Target } from "./types";

/** A short break shows nothing. */
export const GRACE_MS = 2_500;
export const SLOW_MS = 10_000;

export type NoticeAction = "signIn" | "restart" | "useRelay";

export type Notice =
  | { kind: "none" }
  | { kind: "working"; label: string; slow?: string }
  | { kind: "fault"; message: string; actions: NoticeAction[]; confirm?: string };

/** The fault to show when several computers fail: what the person must act on comes first. */
const RANK: readonly FaultCode[] = [
  "UNAUTHORIZED",
  "ACCOUNT_MISMATCH",
  "MACHINE_KEY_CHANGED",
  "REPAIR_REQUIRED",
  "ATTACH_STORE_FAILED",
  "RATE_LIMITED",
  "DIRECT_ROUTE_UNAVAILABLE",
  "PLAN_LIMIT",
  "UPDATE_REQUIRED",
  "MISSING_MACHINE",
  "TRANSPORT_ERROR",
  "MACHINE_OFFLINE",
];

export function faultRank(code: FaultCode): number {
  return RANK.indexOf(code);
}

/** When the notice of a phase may change next, in ms after it began. */
export const NOTICE_STEPS = [GRACE_MS, SLOW_MS] as const;

export function noticeFor({ phase }: Pick<LinkState, "phase">, troubledForMs: number, { kind, name }: Pick<Target, "kind" | "name">): Notice {
  const say = strings.connection;
  switch (phase.name) {
    case "stopped": {
      const { code } = phase.fault;
      switch (code) {
        case "UNAUTHORIZED":
          return { kind: "fault", message: say.sessionExpired(name), actions: ["signIn"] };
        case "ACCOUNT_MISMATCH":
          return { kind: "fault", message: say.otherAccount(name), actions: ["signIn"] };
        case "MACHINE_KEY_CHANGED":
          return { kind: "fault", message: say.keyChanged(name), actions: ["signIn"] };
        case "MISSING_MACHINE":
          return { kind: "fault", message: say.notLinked(name), actions: ["signIn"] };
        case "REPAIR_REQUIRED":
          return kind === "paired"
            ? { kind: "fault", message: say.pairingUnsupported, actions: ["signIn"], confirm: say.pairAgainConfirm }
            : { kind: "fault", message: say.phoneUnknown(name), actions: ["signIn"] };
        case "UPDATE_REQUIRED":
          return { kind: "fault", message: say.updateComputer(name), actions: ["restart"] };
        case "DIRECT_ROUTE_UNAVAILABLE":
          return { kind: "fault", message: say.noDirectRoute(name), actions: ["restart", "useRelay"] };
        case "PLAN_LIMIT":
          return { kind: "fault", message: say.planLimit(name), actions: [] };
        default:
          return working(troubledForMs);
      }
    }
    case "connecting":
    case "retrying": {
      // The phone goes on trying, but nobody knows for how long: no spinner, during the attempts neither.
      const code = (phase.name === "connecting" ? phase.after : phase.fault)?.code;
      if (code === "ATTACH_STORE_FAILED") return { kind: "fault", message: say.phoneKeyUnread, actions: ["restart"] };
      if (code === "MACHINE_OFFLINE") return { kind: "fault", message: say.computerOffline(name), actions: ["restart"] };
      if (code && troubledForMs >= SLOW_MS) return { kind: "fault", message: say.unreachable(name), actions: ["restart"] };
      return working(troubledForMs);
    }
    case "checking":
      return working(troubledForMs);
    case "paused":
      if (phase.reason !== "network" || troubledForMs < GRACE_MS) return { kind: "none" };
      return { kind: "fault", message: say.phoneOffline(name), actions: [] };
    default:
      return { kind: "none" };
  }

  function working(ms: number): Notice {
    if (ms < GRACE_MS) return { kind: "none" };
    return { kind: "working", label: say.reconnecting(name), ...(ms >= SLOW_MS ? { slow: say.slow } : {}) };
  }
}

/** Whether a phase counts towards the time a connection has been in trouble. */
export function isTroubled({ phase }: Pick<LinkState, "phase">): boolean {
  return phase.name === "connecting" || phase.name === "checking" || phase.name === "retrying" || (phase.name === "paused" && phase.reason === "network") || (phase.name === "stopped" && isTransient(phase.fault));
}
