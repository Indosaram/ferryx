// The states of one computer's connection, as a pure function. `link.ts` runs the effects.
//
//   idle ──want──▶ paused | connecting ──opened──▶ connected ──resume──▶ checking ──alive──▶ connected
//                     ▲          │                     │                     │
//                     │        failed                closed                 dead
//                     │          ▼                     ▼                     ▼
//                     └──── retrying ──due──▶ connecting ◀──────────────────┘
//                           stopped ──person retries──▶ connecting
//
// Each attempt is a generation. An answer that names another generation is stale: it changes
// nothing, and a connection it carries is closed.

import { isTransient } from "./faults";
import type { Fault } from "./types";

export type Phase =
  | { name: "idle" }
  /** Waiting for the phone: its stored identity, a network, or the app to be on screen. */
  | { name: "paused"; reason: "identity" | "network" | "hidden" }
  /** `after` is what ended the attempt before. */
  | { name: "connecting"; after?: Fault }
  | { name: "connected" }
  | { name: "checking" }
  | { name: "retrying"; fault: Fault }
  | { name: "stopped"; fault: Fault };

export interface LinkState {
  phase: Phase;
  generation: number;
  /** Failed attempts since the last connection that lasted. */
  attempt: number;
  wanted: boolean;
  identity: boolean;
  online: boolean;
  visible: boolean;
  connectedAt: number;
  /** The server asked for no attempt before this time. */
  notBefore: number;
}

export type LinkEvent =
  | { type: "want" }
  | { type: "release" }
  | { type: "identity"; ready: boolean }
  | { type: "network"; online: boolean; moved: boolean }
  | { type: "visible"; visible: boolean }
  | { type: "opened"; generation: number }
  | { type: "failed"; generation: number; fault: Fault }
  /** The open connection ended, or something that uses it says it must be checked. */
  | { type: "closed"; generation: number; fault?: Fault }
  | { type: "suspect"; generation: number }
  | { type: "probed"; generation: number; alive: boolean }
  | { type: "retryDue"; generation: number }
  /** The person asked. */
  | { type: "restart" }
  /** What decides the route changed, so an attempt that runs is for the wrong one. */
  | { type: "reroute" };

export type Effect =
  | { type: "open"; generation: number }
  | { type: "close"; generation: number }
  | { type: "probe"; generation: number }
  | { type: "wait"; generation: number; ms: number }
  | { type: "stopWaiting" };

export const RETRY_BASE_MS = 3_000;
export const RETRY_MAX_MS = 30_000;
export const RETRY_AFTER_MAX_MS = 300_000;
/** A connection that lasted this long was a good one, so the next failure starts from a short wait. */
export const SETTLED_MS = 10_000;

export function retryDelayMs(attempt: number, { retryAfterSeconds }: Pick<Fault, "retryAfterSeconds">): number {
  const backoff = Math.min(RETRY_MAX_MS, RETRY_BASE_MS * 2 ** Math.min(attempt, 4));
  if (retryAfterSeconds === undefined) return backoff;
  return Math.max(backoff, Math.min(RETRY_AFTER_MAX_MS, Math.ceil(retryAfterSeconds * 1000)));
}

export function initialState(now: { identity: boolean; online: boolean; visible: boolean }): LinkState {
  return { ...now, phase: { name: "idle" }, generation: 0, attempt: 0, wanted: false, connectedAt: 0, notBefore: 0 };
}

type Step = { state: LinkState; effects: Effect[] };

const stay = (state: LinkState): Step => ({ state, effects: [] });

/** What the current phase holds, released before the next one begins. */
function release(state: LinkState): Effect[] {
  switch (state.phase.name) {
    case "connecting":
    case "connected":
    case "checking":
      return [{ type: "close", generation: state.generation }];
    case "retrying":
      return [{ type: "stopWaiting" }];
    default:
      return [];
  }
}

/** Starts a new attempt, or says what it waits for. */
function begin(state: LinkState, now: number): Step {
  const before = release(state);
  const rest = (phase: Phase): Step => ({ state: { ...state, phase }, effects: before });
  if (!state.wanted) return rest({ name: "idle" });
  if (!state.identity) return rest({ name: "paused", reason: "identity" });
  if (!state.online) return rest({ name: "paused", reason: "network" });
  if (!state.visible) return rest({ name: "paused", reason: "hidden" });
  if (now < state.notBefore) {
    return {
      state: { ...state, phase: { name: "retrying", fault: { code: "RATE_LIMITED" } } },
      effects: [...before, { type: "wait", generation: state.generation, ms: state.notBefore - now }],
    };
  }
  const generation = state.generation + 1;
  return {
    state: { ...state, generation, phase: { name: "connecting", ...(state.phase.name === "retrying" ? { after: state.phase.fault } : {}) } },
    effects: [...before, { type: "open", generation }],
  };
}

function fail(was: LinkState, fault: Fault, now: number): Step {
  const effects = release(was);
  const ms = retryDelayMs(was.attempt, fault);
  const state = fault.retryAfterSeconds === undefined ? was : { ...was, notBefore: now + ms };
  if (!isTransient(fault)) return { state: { ...state, phase: { name: "stopped", fault } }, effects };
  // Nothing to wait for while the phone cannot try: what it waits for starts the next attempt.
  if (!state.online || !state.visible) return begin({ ...state, attempt: state.attempt + 1 }, now);
  return {
    state: { ...state, attempt: state.attempt + 1, phase: { name: "retrying", fault } },
    effects: [...effects, { type: "wait", generation: state.generation, ms }],
  };
}

/** The open connection is gone. The first loss of a good one reconnects at once. */
function lost(state: LinkState, now: number, fault: Fault | undefined): Step {
  if (fault && !isTransient(fault)) return fail(state, fault, now);
  if (now - state.connectedAt < SETTLED_MS) return fail(state, fault ?? { code: "TRANSPORT_ERROR" }, now);
  return begin({ ...state, attempt: 0 }, now);
}

function check(state: LinkState): Step {
  return {
    state: { ...state, phase: { name: "checking" } },
    effects: [{ type: "probe", generation: state.generation }],
  };
}

export function step(state: LinkState, event: LinkEvent, now: number): Step {
  const { phase } = state;
  if ("generation" in event && event.generation !== state.generation) {
    return { state, effects: event.type === "opened" ? [{ type: "close", generation: event.generation }] : [] };
  }
  const open = phase.name === "connected" || phase.name === "checking";
  switch (event.type) {
    case "want":
      return state.wanted ? stay(state) : begin({ ...state, wanted: true, attempt: 0 }, now);
    case "release":
      return begin({ ...state, wanted: false, notBefore: 0 }, now);
    case "restart":
      // Two requests to reconnect at once are one: the attempt that already runs is the answer.
      if (phase.name === "connecting") return stay(state);
      return begin({ ...state, attempt: 0, notBefore: 0 }, now);
    case "reroute":
      return begin({ ...state, attempt: 0 }, now);
    case "identity": {
      const next = { ...state, identity: event.ready };
      if (!event.ready) return begin(next, now);
      return phase.name === "paused" ? begin(next, now) : stay(next);
    }
    case "network": {
      const next = { ...state, online: event.online };
      if (!event.online) return open || phase.name === "stopped" ? stay(next) : begin(next, now);
      // Sockets of the network the phone left never answer again, and a check would only wait for that.
      if (open) return event.moved ? begin({ ...next, attempt: 0 }, now) : phase.name === "connected" && state.visible ? check(next) : stay(next);
      if (phase.name === "connecting") return event.moved ? begin(next, now) : stay(next);
      return phase.name === "stopped" || phase.name === "idle" ? stay(next) : begin(next, now);
    }
    case "visible": {
      const next = { ...state, visible: event.visible };
      if (!event.visible) return phase.name === "retrying" ? begin(next, now) : stay(next);
      if (phase.name === "connected") return check(next);
      return phase.name === "paused" || phase.name === "retrying" ? begin(next, now) : stay(next);
    }
    case "opened":
      if (phase.name !== "connecting") return { state, effects: [{ type: "close", generation: event.generation }] };
      return stay({ ...state, phase: { name: "connected" }, connectedAt: now });
    case "failed":
      return phase.name === "connecting" ? fail(state, event.fault, now) : stay(state);
    case "closed":
      return open ? lost(state, now, event.fault) : stay(state);
    case "suspect":
      return phase.name === "connected" && state.visible && state.online ? check(state) : stay(state);
    case "probed":
      if (phase.name !== "checking") return stay(state);
      return event.alive ? stay({ ...state, phase: { name: "connected" } }) : lost(state, now, undefined);
    case "retryDue":
      return phase.name === "retrying" ? begin(state, now) : stay(state);
  }
}
