// The computers this phone can reach, with what is known about each right now: those of the account,
// as the service lists them, and those that were paired without it. It holds one connection to every
// computer that is there, which the screen of a computer then shares.
import type { PhoneData } from "../../../modules/ferryx-migration";
import type { Engine } from "../../connection/engine";
import { faultOf, isTransient } from "../../connection/faults";
import type { Phase } from "../../connection/machine";
import type { AccountSession, Clock, Fault, LiveConnection, PlanLimit, Route, Target } from "../../connection/types";
import type { AccountComputer, AccountService } from "../account/service";
import { type AgentCounts, readAgentCounts } from "./agents";

export const SLOW_MS = 10_000;
export const REFRESH_MS = 30_000;
const JOIN_POLL_MS = 2_000;
const JOIN_POLLS = 45;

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

export type RosterState = {
  /** The first read of the account's list. `slow` after ten seconds. */
  read: "loading" | "slow" | "done";
  /** The last read failed. What was read before stays. */
  failed: boolean;
  refreshing: boolean;
  machines: readonly Machine[];
  plan: PlanLimit | null;
  /** A computer that was just added and is not there yet. */
  joining: string | null;
};

export type RosterPorts = {
  engine: Pick<Engine, "take" | "forget" | "app" | "network">;
  data: Pick<PhoneData, "session" | "hosts" | "subscribe" | "forgetHost" | "setActiveHost">;
  service: Pick<AccountService, "computers" | "entitlement">;
  refused(session: AccountSession, error: unknown): boolean;
  clock: Clock;
};

type Listed = Omit<Machine, "phase" | "route" | "latencyMs" | "agents">;
type Live = { hold: ReturnType<Engine["take"]>; stop: () => void; measured: LiveConnection | null; stopRoute: () => void; remeasure: () => void } & Pick<Machine, "route" | "latencyMs" | "agents">;

export type Roster = ReturnType<typeof createRoster>;

const keyOf = (target: Target) => (target.kind === "account" ? `account:${target.machineId}` : `paired:${target.computer.hostId}`);
const byName = (a: Listed, b: Listed) => a.name.localeCompare(b.name);
const sameSession = (a: AccountSession | null, b: AccountSession | null) => a?.token === b?.token && a?.origin === b?.origin;

export function createRoster({ engine, data, service, refused, clock }: RosterPorts) {
  const listeners = new Set<() => void>();
  const live = new Map<string, Live>();
  let session = data.session();
  let computers: AccountComputer[] = [];
  let reading: AbortController | null = null;
  let stopSlow = () => {};
  let stopJoining = () => {};
  let state: RosterState = { read: session ? "loading" : "done", failed: false, refreshing: false, machines: [], plan: null, joining: null };

  const set = (change: Partial<RosterState>) => {
    state = { ...state, ...change };
    for (const listener of [...listeners]) listener();
  };

  function listed(): Listed[] {
    const ofAccount = computers.map(({ machineId, name, platform, lastSeenAt, online }): Listed => {
      const target: Target = { kind: "account", machineId, name: name ?? machineId };
      return { key: keyOf(target), name: target.name, target, platform, lastSeenAt, listed: online, lastUsed: false };
    });
    const known = new Set(computers.map(({ machineId }) => machineId));
    // A computer that joined the account since is one computer, reached through the account.
    const paired = data.hosts().filter(({ computer }) => !computer || !known.has(computer.machineId));
    return [
      ...ofAccount.sort(byName),
      ...paired.map(({ hostId, name, active, computer }): Listed => ({
        key: `paired:${hostId}`, name, target: computer && { kind: "paired", computer, name }, listed: null, lastUsed: active,
      })).sort(byName),
    ];
  }

  /** Holds a connection to every computer that is there, and shows all of them. */
  function update(change: Partial<RosterState> = {}): void {
    const plan = change.plan === undefined ? state.plan : change.plan;
    const rows = listed();
    const wanted = new Map<string, Target>();
    for (const { key, target, listed: online } of rows) {
      if (!target || (target.kind === "account" && (plan || (!online && live.get(key)?.hold.link.connection() == null)))) continue;
      wanted.set(key, target);
    }
    for (const key of [...live.keys()]) if (!wanted.has(key)) drop(key);
    for (const [key, target] of wanted) {
      const entry = live.get(key);
      if (entry) entry.hold.update(target);
      else take(key, target);
    }
    set({ ...change, machines: rows.map((row) => ({ ...row, ...shown(live.get(row.key)) })) });
  }

  const shown = (entry: Live | undefined) => ({
    phase: entry?.hold.link.state().phase ?? null,
    route: entry?.route ?? null,
    latencyMs: entry?.latencyMs ?? null,
    agents: entry?.agents ?? null,
  });

  function take(key: string, target: Target): void {
    const hold = engine.take(target);
    const entry: Live = { hold, stop: () => {}, measured: null, stopRoute: () => {}, remeasure: () => {}, route: null, latencyMs: null, agents: null };
    live.set(key, entry);
    const look = () => {
      const { phase } = hold.link.state();
      if (phase.name === "stopped" && target.kind === "account" && phase.fault.code === "PLAN_LIMIT") return limited(phase.fault);
      const connection = hold.link.connection();
      if (connection !== entry.measured) {
        entry.stopRoute();
        entry.measured = connection;
        entry.route = connection?.route ?? null;
        entry.stopRoute = connection?.onRoute((route) => change({ route })) ?? (() => {});
        if (connection) void measure(entry, connection);
        else entry.latencyMs = entry.agents = null;
      }
      change({});
    };
    const change = (next: Partial<Live>) => {
      Object.assign(entry, next);
      if (live.get(key) === entry) set({ machines: state.machines.map((row) => (row.key === key ? { ...row, ...shown(entry) } : row)) });
    };
    entry.remeasure = () => entry.measured && void measure(entry, entry.measured);
    entry.stop = hold.link.subscribe(look);
    // Someone else can hold the same connection already, and then nothing changes any more.
    if (hold.link.connection()) look();

    async function measure(mine: Live, connection: LiveConnection): Promise<void> {
      const asked = clock.now();
      const answer = await connection.probe().catch(() => "dead" as const);
      if (mine.measured !== connection) return;
      if (answer === "alive") change({ latencyMs: clock.now() - asked });
      const agents = await readAgentCounts(connection).catch(() => null);
      if (mine.measured === connection) change({ agents });
    }
  }

  function drop(key: string): void {
    const entry = live.get(key);
    live.delete(key);
    entry?.stop();
    entry?.stopRoute();
    entry?.hold.release();
  }

  /** The plan stops every computer of the account at once, so their connections end. */
  function limited(fault: Fault): void {
    if (state.plan) return;
    const plan = fault.plan ?? { suspended: false };
    update({ plan, read: "done", refreshing: false });
    const asked = session;
    if (!asked) return;
    service.entitlement(asked).then(
      ({ status, ...now }) => {
        if (state.plan === plan && sameSession(asked, session)) set({ plan: { ...now, ...plan, suspended: plan.suspended || status === "stopped" } });
      },
      () => {
        // The notice says less then.
      },
    );
  }

  async function read(): Promise<void> {
    const mine = new AbortController();
    reading?.abort();
    reading = mine;
    const asked = session;
    if (!asked) return update({ read: "done", failed: false, refreshing: false });
    try {
      const rows = await service.computers(asked, mine.signal);
      if (reading !== mine) return;
      computers = rows;
      update({ read: "done", failed: false, refreshing: false, ...(state.joining && rows.some(({ name, machineId, online }) => online && (name ?? machineId) === state.joining) ? { joining: null } : {}) });
    } catch (error) {
      if (reading !== mine) return;
      const fault = faultOf(error);
      if (fault.code === "PLAN_LIMIT") return limited(fault);
      // The stored session changes with it, and then everything is read anew.
      if (refused(asked, error)) return;
      if (!isTransient(fault)) console.warn("The list of computers was refused", fault.code);
      update({ read: "done", failed: true, refreshing: false });
    } finally {
      if (reading === mine) {
        reading = null;
        stopSlow();
      }
    }
  }

  function begin(): void {
    stopSlow();
    stopJoining();
    computers = [];
    update({ read: session ? "loading" : "done", failed: false, plan: null, joining: null });
    if (session) stopSlow = clock.after(SLOW_MS, () => state.read === "loading" && set({ read: "slow" }));
    void read();
  }

  const quietly = () => {
    if (engine.app.visible() && engine.network.online() && !reading && !state.plan) void read();
  };
  const stops = [
    data.subscribe(() => {
      const next = data.session();
      const same = sameSession(next, session);
      session = next;
      if (same) update();
      else begin();
    }),
    engine.app.subscribe(quietly),
    engine.network.subscribe(quietly),
    clock.every(REFRESH_MS, quietly),
  ];
  begin();

  return {
    state: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },

    /** The person asked: everything is read again, and a computer that failed is tried again. */
    async refresh(): Promise<void> {
      set({ refreshing: true, ...(state.read === "slow" ? { read: "loading" } : {}) });
      if (state.plan && session) {
        const status = await service.entitlement(session).then((now) => now.status, () => null);
        if (status === "stopped") return set({ refreshing: false });
        set({ plan: null });
      }
      for (const { hold, remeasure } of live.values()) {
        const { phase } = hold.link.state();
        if (phase.name === "stopped" || phase.name === "retrying") hold.link.restart();
        else remeasure();
      }
      await read();
    },

    retry: (key: string) => live.get(key)?.hold.link.restart(),

    /** Forgets what this phone holds of a computer: its pairing, if it has one of its own, and its key. */
    async forget({ key, listed: known, target }: Pick<Machine, "key" | "listed" | "target">): Promise<void> {
      if (known === null) await data.forgetHost(key.slice("paired:".length));
      if (!target) return;
      const machineId = target.kind === "paired" ? target.computer.machineId : target.machineId;
      await engine.forget(machineId).catch((error: unknown) => console.warn("The key of a computer was not forgotten", faultOf(error).code));
    },

    opened({ target }: Pick<Machine, "target">): void {
      if (target?.kind !== "paired") return;
      data.setActiveHost(target.computer.hostId).catch((error: unknown) => console.warn("The last computer was not kept", (error as Error).name));
    },

    /** Looks for a computer that was just added until it is there. */
    joined(name: string): void {
      stopJoining();
      let left = JOIN_POLLS;
      set({ joining: name });
      const stop = clock.every(JOIN_POLL_MS, () => {
        left -= 1;
        if (!state.joining || left < 0) {
          stop();
          set({ joining: null });
        } else if (!reading) void read();
      });
      stopJoining = stop;
      void read();
    },

    dispose(): void {
      for (const stop of stops) stop();
      stopSlow();
      stopJoining();
      reading?.abort();
      reading = null;
      for (const key of [...live.keys()]) drop(key);
    },
  };
}
