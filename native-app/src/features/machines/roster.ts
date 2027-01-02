// The computers this phone can reach, with what is known about each right now: those of the account,
// as the service lists them, and those that were paired without it. It holds one connection to every
// computer that is there, which the screen of a computer then shares.
import type { PhoneData } from "../../../modules/ferryx-migration";
import type { Engine } from "../../connection/engine";
import { faultOf, isTransient } from "../../connection/faults";
import type { AccountSession, Clock, Fault, LiveConnection, PlanLimit, Target } from "../../connection/types";
import type { AccountComputer, AccountService } from "../account/service";
import { readAgentCounts } from "./agents";
import { computerRows, type Machine } from "./machine";

export const SLOW_MS = 10_000;
export const REFRESH_MS = 30_000;
const JOIN_POLL_MS = 2_000;
const JOIN_POLLS = 45;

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
  data: Pick<PhoneData, "session" | "hosts" | "subscribe" | "forgetHost" | "setActiveHost" | "seen" | "keepSeen">;
  service: Pick<AccountService, "computers" | "entitlement">;
  refused(session: AccountSession, error: unknown): boolean;
  clock: Clock;
  /** Tells computers to stop alerting this phone, while it can still reach them. */
  leaveAlerts(hostIds: readonly string[]): Promise<void>;
};

type Live = { hold: ReturnType<Engine["take"]>; stop: () => void; measured: LiveConnection | null; stopRoute: () => void; remeasure: () => void } & Pick<Machine, "route" | "latencyMs" | "agents">;

export type Roster = ReturnType<typeof createRoster>;

const COMPUTERS = "computers";

/** The list as it was read last, so that a start without a network has one. */
function seenComputers(data: RosterPorts["data"]): AccountComputer[] {
  const text = data.seen(COMPUTERS);
  return text === null ? [] : (JSON.parse(text) as AccountComputer[]);
}

const sameSession = (a: AccountSession | null, b: AccountSession | null) => a?.token === b?.token && a?.origin === b?.origin;

export function createRoster({ engine, data, service, refused, clock, leaveAlerts }: RosterPorts) {
  const listeners = new Set<() => void>();
  const live = new Map<string, Live>();
  let session = data.session();
  let computers: AccountComputer[] = [];
  /** The list is from before this start: who is there now is not known. */
  let recalled = false;
  let reading: AbortController | null = null;
  let stopSlow = () => {};
  let stopJoining = () => {};
  let disposed = false;
  let state: RosterState = { read: session ? "loading" : "done", failed: false, refreshing: false, machines: [], plan: null, joining: null };

  const set = (change: Partial<RosterState>) => {
    state = { ...state, ...change };
    for (const listener of [...listeners]) listener();
  };

  /** Holds a connection to every computer that is there, and shows all of them. */
  function update(change: Partial<RosterState> = {}): void {
    const plan = change.plan === undefined ? state.plan : change.plan;
    const rows = computerRows(computers, data.hosts());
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
    if (state.plan) {
      if (state.refreshing) set({ refreshing: false });
      return;
    }
    const plan = fault.plan ?? { suspended: false };
    update({ plan, read: "done", refreshing: false });
    const asked = session;
    if (!asked) return;
    service.entitlement(asked).then(
      ({ status, ...now }) => {
        if (!disposed && state.plan === plan && sameSession(asked, session)) set({ plan: { ...now, ...plan, suspended: plan.suspended || status === "stopped" } });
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
      recalled = false;
      data.keepSeen(COMPUTERS, JSON.stringify(rows));
      update({ read: "done", failed: false, refreshing: false, plan: null, ...(state.joining && rows.some(({ name, machineId, online }) => online && (name ?? machineId) === state.joining) ? { joining: null } : {}) });
    } catch (error) {
      if (reading !== mine) return;
      const fault = faultOf(error);
      if (fault.code === "PLAN_LIMIT") return limited(fault);
      // The stored session changes with it, and then everything is read anew.
      if (refused(asked, error)) return;
      if (!isTransient(fault)) console.warn("The list of computers was refused", fault.code);
      // Nobody says who is there, so the phone tries every computer instead of calling one offline.
      if (recalled) computers = computers.map((computer) => ({ ...computer, online: true }));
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
    computers = session ? seenComputers(data) : [];
    recalled = true;
    update({ read: session ? "loading" : "done", failed: false, refreshing: false, plan: null, joining: null });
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
      if (disposed) return;
      const slow = state.read === "slow";
      set({ refreshing: true, ...(slow ? { read: "loading" } : {}) });
      if (slow) {
        stopSlow();
        stopSlow = clock.after(SLOW_MS, () => state.read === "loading" && set({ read: "slow" }));
      }
      if (state.plan && session) {
        const asked = session;
        const status = await service.entitlement(asked).then((now) => now.status, () => null);
        if (disposed || !sameSession(asked, session)) return;
        if (status === "stopped") return set({ refreshing: false });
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
      if (known === null) {
        const hostId = key.slice("paired:".length);
        await leaveAlerts([hostId]);
        await data.forgetHost(hostId);
      }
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
      disposed = true;
      for (const stop of stops) stop();
      stopSlow();
      stopJoining();
      reading?.abort();
      reading = null;
      for (const key of [...live.keys()]) drop(key);
    },
  };
}
