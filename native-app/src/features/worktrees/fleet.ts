// The worktrees of every computer of this phone, as one list of sections.
import type { Engine } from "../../connection/engine";
import { ConnectionError, faultOf } from "../../connection/faults";
import type { SocketPorts } from "../../connection/sockets";
import type { Target } from "../../connection/types";
import { statusOf } from "../machines/describe";
import type { Machine } from "../machines/machine";
import type { Roster } from "../machines/roster";
import { type Computer, type ComputerState, createComputer } from "./computer";
import { createLanes, type LaneNotice } from "./lanes";
import { laneWriter } from "./laneWriter";
import { dropMembersShownElsewhere, type SessionInventory, type WorktreeModel } from "./shared";

/** After the first computer answered, the others have this long before the list shows without them. */
export const TOGETHER_MS = 1_500;
export const SLOW_MS = 10_000;
export const REFRESH_MS = 400;
/** How often the sessions are read again while the person looks at the list. */
export const WATCH_MS = 20_000;
/** A list that changes all the time is not kept each time. */
export const KEEP_MS = 4_000;

export type Section = {
  /** The computer's key in routes, as in the list of computers. */
  readonly key: string;
  readonly machineId: string;
  readonly name: string;
  readonly machine: Machine;
  /** `away`: it cannot be used now; what it showed last stays. */
  readonly state: "loading" | "ok" | "failed" | "away";
  readonly model: WorktreeModel | null;
  readonly sessions: SessionInventory | null;
  readonly capabilities: readonly string[];
};

export type FleetState = {
  readonly sections: readonly Section[];
  /** One state for the whole screen. `slow`: nothing came for ten seconds. */
  readonly reading: "first" | "slow" | "some" | "done";
  readonly refreshing: boolean;
  readonly notice: LaneNotice | null;
};

export type FleetPorts = SocketPorts & {
  readonly engine: Pick<Engine, "take">;
  readonly roster: Pick<Roster, "state" | "subscribe" | "refresh">;
  /** Keeps what each computer showed, so that a start without a network has it. */
  readonly kept: { seen(name: string): string | null; keepSeen(name: string, text: string | null): void };
  /** A computer refused a change of a worktree. */
  readonly onRefused: (name: string, error: unknown) => void;
};

type Entry = { readonly computer: Computer; readonly release: () => void };
type Usable = Machine & { readonly target: Target };
export type Fleet = ReturnType<typeof createFleet>;

const NOTHING: ComputerState = { model: null, sessions: null, capabilities: [], failure: null, connected: false };
export const machineIdOf = (target: Target): string => (target.kind === "account" ? target.machineId : target.computer.machineId);
const isUsable = (machine: Machine): machine is Usable => machine.target !== null;

export function createFleet(ports: FleetPorts) {
  const { engine, roster, clock, app, kept, onRefused } = ports;
  const listeners = new Set<() => void>();
  const entries = new Map<string, Entry>();
  /** What a computer showed last, also after its connection was given up. */
  const last = new Map<string, ComputerState>();
  /** What is stored of each computer. */
  const stored = new Map<string, ComputerState>();
  let cancelKeep: (() => void) | null = null;
  const derived = new Map<string, { from: readonly unknown[]; section: Section }>();
  const laneVersion = new Map<string, number>();
  let waited: "first" | "slow" | "over" = "first";
  let cancelTogether: (() => void) | null = null;
  let cancelRefresh = () => {};
  let refreshing = false;
  let over = false;
  let state: FleetState = { sections: [], reading: "first", refreshing: false, notice: null };

  const lanes = createLanes({
    clock,
    app,
    onChange(machineId) {
      laneVersion.set(machineId, (laneVersion.get(machineId) ?? 0) + 1);
      update();
    },
    write: laneWriter((machineId) => {
      const entry = [...entries.values()].find(({ computer }) => computer.machineId === machineId);
      if (!entry) throw new ConnectionError("MACHINE_OFFLINE", "The computer is not connected");
      return entry.computer;
    }, onRefused),
  });

  function sectionOf(machine: Usable, listed: ReadonlySet<string>): Section {
    const machineId = machineIdOf(machine.target);
    const now = entries.get(machine.key)?.computer.state() ?? last.get(machine.key) ?? NOTHING;
    const from = [machine, now, laneVersion.get(machineId), [...listed].join()] as const;
    const known = derived.get(machine.key);
    if (known?.from.every((value, index) => value === from[index])) return known.section;
    const status = statusOf(machine).kind;
    const own = now.model && dropMembersShownElsewhere(now.model, machineId, listed);
    const section: Section = {
      key: machine.key,
      machineId,
      name: machine.name,
      machine,
      state: status !== "done" && status !== "working" ? "away" : now.failure ? "failed" : now.model ? "ok" : "loading",
      model: own && lanes.applied(machineId, own),
      sessions: now.sessions,
      capabilities: now.capabilities,
    };
    derived.set(machine.key, { from, section });
    return section;
  }

  /** The list waits for all computers, but not long for the slow ones. */
  function readingOf(sections: readonly Section[]): FleetState["reading"] {
    const open = roster.state().read !== "done" || sections.some((section) => section.state === "loading");
    if (!open) return "done";
    if (!sections.some((section) => section.model)) return waited === "slow" ? "slow" : "first";
    cancelTogether ??= clock.after(TOGETHER_MS, () => {
      waited = "over";
      update();
    });
    return waited === "over" ? "some" : "first";
  }

  const nameOf = (key: string) => `worktrees/${key}`;
  const isNew = (key: string, { model, sessions }: ComputerState) => model !== null && (stored.get(key)?.model !== model || stored.get(key)?.sessions !== sessions);

  /** Takes up what a computer showed before the app was started. */
  function recall({ key }: Usable): void {
    if (stored.has(key) || entries.has(key) || last.has(key)) return;
    const text = kept.seen(nameOf(key));
    if (text === null) return;
    const before: ComputerState = { ...NOTHING, ...(JSON.parse(text) as Pick<ComputerState, "model" | "sessions" | "capabilities">) };
    last.set(key, before);
    stored.set(key, before);
    // There is something to show, so the list waits for nobody.
    waited = "over";
  }

  function keep(): void {
    cancelKeep?.();
    cancelKeep = null;
    for (const [key, { computer }] of entries) {
      const now = computer.state();
      if (!isNew(key, now)) continue;
      stored.set(key, now);
      kept.keepSeen(nameOf(key), JSON.stringify({ model: now.model, sessions: now.sessions, capabilities: now.capabilities }));
    }
  }

  /** Holds a connection to each computer that the list of computers holds one to. */
  function follow(usable: readonly Usable[]): void {
    const wanted = new Set(usable.filter(({ phase }) => phase !== null).map(({ key }) => key));
    for (const [key, { computer, release }] of entries) {
      if (wanted.has(key)) continue;
      last.set(key, computer.state());
      entries.delete(key);
      computer.dispose();
      release();
    }
    for (const key of new Set([...last.keys(), ...stored.keys()])) {
      if (usable.some((machine) => machine.key === key)) continue;
      last.delete(key);
      stored.delete(key);
      kept.keepSeen(nameOf(key), null);
    }
    for (const { key, target } of usable) {
      if (!wanted.has(key) || entries.has(key)) continue;
      const hold = engine.take(target);
      const computer = createComputer(machineIdOf(target), hold.link, ports, last.get(key));
      entries.set(key, { computer, release: hold.release });
      computer.subscribe(update);
    }
  }

  function update(): void {
    if (over) return;
    const usable = roster.state().machines.filter(isUsable);
    for (const machine of usable) recall(machine);
    follow(usable);
    if ([...entries].some(([key, { computer }]) => isNew(key, computer.state()))) cancelKeep ??= clock.after(KEEP_MS, keep);
    const listed = new Set(usable.map(({ target }) => machineIdOf(target)));
    const sections = usable.map((machine) => sectionOf(machine, listed));
    const same = sections.length === state.sections.length && sections.every((section, index) => section === state.sections[index]);
    const next: FleetState = { sections: same ? state.sections : sections, reading: readingOf(sections), refreshing, notice: lanes.notice() };
    if (same && next.reading === state.reading && next.notice === state.notice && refreshing === state.refreshing) return;
    state = next;
    for (const listener of [...listeners]) listener();
  }

  const stop = roster.subscribe(update);
  const stopApp = app.subscribe(() => !app.visible() && cancelKeep && keep());
  const stopSlow = clock.after(SLOW_MS, () => {
    if (waited === "first") waited = "slow";
    update();
  });
  update();

  return {
    state: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    computer: (key: string): Computer | null => entries.get(key)?.computer ?? null,
    lanes: { act: lanes.act, undo: lanes.undo },
    /** The list is on the screen until the returned function is called. */
    watch(): () => void {
      const read = () => {
        if (!over && app.visible()) for (const { computer } of entries.values()) void computer.readSessions();
      };
      read();
      return clock.every(WATCH_MS, read);
    },
    /** The person pulled the list down: every computer is read again. */
    async refresh(): Promise<void> {
      if (over || refreshing) return;
      refreshing = true;
      update();
      // Shorter than this the spinner of a pull would only flash.
      const shown = new Promise<void>((done) => {
        const stopShown = clock.after(REFRESH_MS, done);
        cancelRefresh = () => {
          stopShown();
          done();
        };
      });
      await Promise.allSettled([shown, roster.refresh(), ...[...entries.values()].map(({ computer }) => computer.refresh())]);
      cancelRefresh = () => {};
      refreshing = false;
      update();
    },
    /** The connections stay until the changes that still waited were sent. */
    async dispose(): Promise<void> {
      if (over) return;
      over = true;
      cancelRefresh();
      stop();
      stopApp();
      cancelKeep?.();
      stopSlow();
      cancelTogether?.();
      await lanes.dispose();
      for (const { computer, release } of entries.values()) {
        computer.dispose();
        release();
      }
      entries.clear();
    },
  };
}
