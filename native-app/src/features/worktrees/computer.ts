// The worktrees and sessions of one computer, kept current by its events.
import { createEventsSocket, type SocketPorts } from "../../connection/sockets";
import type { Link } from "../../connection/link";
import { type Requests, requestsOver } from "./requests";
import { createSessions, heardInState } from "./sessions";
import { applyLaneLifecycleModel, isResyncBoundaryFrame, type LaneModel, loadRemoteSidebar, parseInventoryEvent, parsePanelFrame, parseSessionsPayload, type SessionInventory, type WorktreeModel } from "./shared";

/** A computer whose event stream does not open still shows its list after this long. */
export const FIRST_READ_MS = 1_000;
const RETRY_MS = [2_000, 5_000, 15_000, 30_000] as const;

export type ComputerState = {
  /** The last list that was read. A failed read keeps it. */
  readonly model: WorktreeModel | null;
  readonly sessions: SessionInventory | null;
  readonly capabilities: readonly string[];
  /** Why the last read failed; null when it did not, and before the first. */
  readonly failure: string | null;
  readonly connected: boolean;
};

export type Computer = ReturnType<typeof createComputer>;

const typeOf = (frame: string): unknown => {
  try {
    return (JSON.parse(frame) as { type?: unknown } | null)?.type;
  } catch {
    return null;
  }
};

/** `before` is what was known when the computer was last connected. */
export function createComputer(machineId: string, link: Link, ports: SocketPorts, before?: ComputerState) {
  const { clock } = ports;
  const listeners = new Set<() => void>();
  const requests: Requests = requestsOver(link.connection);
  const frames = new Set<(frame: string) => void>();
  let state: ComputerState = { model: null, sessions: null, capabilities: [], ...before, failure: null, connected: false };
  let connection = link.connection();
  let lanes: LaneModel | null = null;
  let reading: Promise<void> | null = null;
  let again = false;
  let failures = 0;
  let cancelTimer = () => {};
  let cancelFirst = () => {};
  let over = false;

  const set = (change: Partial<ComputerState>) => {
    if (over) return;
    state = { ...state, ...change };
    for (const listener of [...listeners]) listener();
  };
  const sessions = createSessions(state.sessions, clock.now, (next) => set({ sessions: next }));
  const withLanes = (model: WorktreeModel) => (lanes ? applyLaneLifecycleModel(model, lanes) : model);

  async function readList(): Promise<void> {
    const asked = connection;
    const result = await loadRemoteSidebar(requests.ask, (saved) => {
      if (!state.model && asked === connection) set({ model: withLanes(saved) });
    });
    // An answer of a connection that ended says nothing about the computer now.
    if (over || asked !== connection) return;
    if (result.kind === "ok") {
      failures = 0;
      return set({ model: withLanes(result.model), failure: null });
    }
    console.warn("The worktrees of a computer were not read", result.code);
    set({ failure: result.code });
    cancelTimer();
    cancelTimer = clock.after(RETRY_MS[Math.min(failures, RETRY_MS.length - 1)] ?? 0, () => void read());
    failures += 1;
  }

  /** One read at a time; what changes meanwhile is read once more afterwards. */
  function read(): Promise<void> {
    cancelTimer();
    again = reading !== null;
    reading ??= (async () => {
      try {
        do {
          again = false;
          if (connection) await readList();
        } while (again && !over);
      } finally {
        reading = null;
      }
    })();
    return reading;
  }

  const quietly = (what: string, work: () => Promise<void>) =>
    work().catch((error: unknown) => {
      if (!over) console.warn(`${what} of a computer were not read`, error instanceof Error ? error.name : "");
    });
  const readSessions = () =>
    quietly("The sessions", async () => {
      const asked = connection;
      const parsed = parseSessionsPayload(machineId, await requests.call("/api/v1/sessions"), clock.now());
      if (parsed.ok && !over && asked === connection) sessions.listed(parsed.inventory);
    });
  const readAgents = () =>
    quietly("The agents", async () => {
      const asked = connection;
      const heard = heardInState(await requests.call("/api/v1/workspace/state"), clock.now());
      if (!over && asked === connection) sessions.observe(heard);
    });
  const readCapabilities = () =>
    quietly("The abilities", async () => {
      const asked = connection;
      const { capabilities } = await requests.call("/api/v1/capabilities");
      if (!over && asked === connection && Array.isArray(capabilities)) set({ capabilities: capabilities.filter((name): name is string => typeof name === "string") });
    });

  function onEvent(frame: string): void {
    for (const hear of [...frames]) hear(frame);
    const panel = parsePanelFrame(frame);
    if (panel?.type === "panel.lanes") {
      if (lanes && panel.model.revision < lanes.revision) return;
      lanes = panel.model;
      if (state.model) set({ model: withLanes(state.model) });
      return;
    }
    if (sessions.event(frame)) return;
    const type = typeOf(frame);
    if (type === "sidebarChanged") return void read();
    if (type !== "inventoryInvalidated") return;
    const event = parseInventoryEvent(machineId, frame, clock.now());
    if (event.kind === "inventory") sessions.listed(event.inventory);
    else void readSessions();
    const missed = isResyncBoundaryFrame(frame);
    if (missed) void readAgents();
    if (missed || state.model?.source === "inventory" || state.model?.live === false) void read();
  }

  function look(): void {
    const next = link.connection();
    if (next === connection && state.connected === (next !== null)) return;
    connection = next;
    cancelTimer();
    cancelFirst();
    failures = 0;
    set({ connected: next !== null });
    if (!next) return;
    void readCapabilities();
    cancelFirst = clock.after(FIRST_READ_MS, () => {
      void read();
      void readSessions();
      void readAgents();
    });
  }

  const events = createEventsSocket(
    link,
    {
      onEvent,
      // The first event after an opening asks for everything to be read again.
      onMissed: () => {
        lanes = null;
      },
    },
    ports,
  );
  const stop = link.subscribe(look);
  look();

  return {
    machineId,
    requests,
    state: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Every event of the computer, as it arrives. */
    onFrame(listener: (frame: string) => void) {
      frames.add(listener);
      return () => void frames.delete(listener);
    },
    /** Reads everything again; resolves when the list was read. */
    async refresh(): Promise<void> {
      if (!connection) return;
      void readAgents();
      if (state.capabilities.length === 0) void readCapabilities();
      await Promise.all([read(), readSessions()]);
    },
    /** An agent that starts in an open terminal may send no event: the list of sessions names it. */
    async readSessions(): Promise<void> {
      if (connection) await readSessions();
    },
    seen: sessions.seen,
    /** A session that this phone just started, as the computer answered it. */
    started(row: object): void {
      const parsed = parseSessionsPayload(machineId, { completeness: "partial", sessions: [row] }, clock.now());
      if (parsed.ok && !over) sessions.listed(parsed.inventory);
    },
    ended: sessions.ended,
    dispose() {
      over = true;
      cancelTimer();
      cancelFirst();
      stop();
      events.close();
    },
  };
}
