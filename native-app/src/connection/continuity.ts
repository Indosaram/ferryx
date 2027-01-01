// The last session of the account: read when the phone starts, written when a session is chosen.
import { ConnectionError } from "./faults";
import type { AccountSession, ContinuityPointer, NetworkPort, SessionTarget } from "./types";

export interface ContinuityPorts {
  session(): AccountSession | null;
  read(session: AccountSession, signal: AbortSignal): Promise<ContinuityPointer | null>;
  write(session: AccountSession, expectedRevision: number, target: SessionTarget, signal: AbortSignal): Promise<ContinuityPointer>;
}

export type PublishResult = "published" | "superseded" | "newer-elsewhere" | "failed";

const same = (a: AccountSession, b: AccountSession | null) => a.token === b?.token && a.origin === b.origin;

/**
 * Publishes the sessions a person picks. The revision is read when the pick is made, so a pick on
 * another phone in between wins; the next pick builds on this phone's own last write.
 */
export function createContinuityPublisher(ports: ContinuityPorts) {
  let current: AbortController | null = null;
  let writing: { session: AccountSession; expected: number; written: Promise<number | null> } | null = null;

  return {
    begin(): { publish(target: SessionTarget): Promise<PublishResult> } {
      const session = ports.session();
      // A write that the service may have taken already is left to finish: its revision is ours.
      const prior = writing && session && same(writing.session, session) ? writing : null;
      if (!prior) current?.abort();
      const mine = new AbortController();
      current = mine;
      const isCurrent = () => current === mine && session !== null && same(session, ports.session());
      const baseline = session
        ? ports.read(session, mine.signal).then(
            (pointer) => pointer?.revision ?? 0,
            () => null,
          )
        : Promise.resolve(null);
      let used = false;
      return {
        async publish(target) {
          if (used || !session) return "superseded";
          used = true;
          const [revision, own] = await Promise.all([baseline, prior?.written ?? null]);
          if (!isCurrent()) return "superseded";
          if (revision === null) return "failed";
          const expected = prior?.expected === revision && own === revision + 1 ? own : revision;
          const write = ports.write(session, expected, target, mine.signal);
          const pending = { session, expected, written: write.then((pointer) => pointer.revision, () => null) };
          writing = pending;
          try {
            await write;
            return isCurrent() ? "published" : "superseded";
          } catch (error) {
            if (!isCurrent()) return "superseded";
            return error instanceof ConnectionError && error.status === 409 ? "newer-elsewhere" : "failed";
          } finally {
            if (writing === pending) writing = null;
          }
        },
      };
    },
    invalidate(): void {
      current?.abort();
      current = null;
      writing = null;
    },
  };
}

export type PointerState = { kind: "loading" } | { kind: "known"; pointer: ContinuityPointer | null } | { kind: "failed" };

/** Reads the last session; a failed read is tried again when the phone is online or someone asks. */
export function createPointerReader(ports: ContinuityPorts & { network: NetworkPort }, onState: (state: PointerState) => void) {
  let current: AbortController | null = null;
  let failed = false;

  async function read(): Promise<void> {
    current?.abort();
    const session = ports.session();
    const mine = new AbortController();
    current = mine;
    failed = false;
    if (!session) return onState({ kind: "known", pointer: null });
    onState({ kind: "loading" });
    try {
      const pointer = await ports.read(session, mine.signal);
      if (current === mine && same(session, ports.session())) onState({ kind: "known", pointer });
    } catch {
      if (current !== mine) return;
      failed = true;
      onState({ kind: "failed" });
    }
  }

  const stop = ports.network.subscribe(({ online }) => {
    if (online && failed) void read();
  });
  return {
    read,
    dispose() {
      stop();
      current?.abort();
      current = null;
    },
  };
}

/** What is known about the computers of the account, from the lists that other screens load. */
export interface Inventory {
  /** False until the computer list was read. */
  loaded: boolean;
  failed: boolean;
  computer(machineId: string): ComputerInventory | null;
}

export interface ComputerInventory {
  online: boolean;
  state: "loading" | "ready" | "refused" | "failed";
  hasWorktree(workspaceId: string, worktreeSlug: string | null): boolean;
  /** A running session of that worktree; `undefined` when the computer listed no sessions. */
  sessions?: { running(target: SessionTarget): { daemonEpoch: string } | null; complete: boolean };
}

export type RestoreKind =
  | "loading"
  | "absent"
  | "machine-unknown"
  | "machine-offline"
  | "grant-missing"
  | "worktree-gone"
  | "session-gone"
  | "inventory-incomplete"
  | "network-error";

export type Restore = { kind: RestoreKind } | { kind: "session-alive"; target: SessionTarget; daemonEpoch: string };

/** Where the last session stands. Only a complete list may say that it is gone. */
export function resolveRestore(state: PointerState, inventory: Inventory): Restore {
  if (state.kind === "loading") return { kind: "loading" };
  if (state.kind === "failed") return { kind: "network-error" };
  const { machineId, workspaceId, worktreeSlug = null, sessionId } = state.pointer ?? {};
  if (!machineId || !workspaceId || !sessionId) return { kind: "absent" };
  if (inventory.failed) return { kind: "network-error" };
  if (!inventory.loaded) return { kind: "loading" };
  const computer = inventory.computer(machineId);
  if (!computer) return { kind: "machine-unknown" };
  if (!computer.online) return { kind: "machine-offline" };
  if (computer.state === "loading") return { kind: "loading" };
  if (computer.state !== "ready") return { kind: computer.state === "refused" ? "grant-missing" : "network-error" };
  if (!computer.hasWorktree(workspaceId, worktreeSlug)) return { kind: "worktree-gone" };
  if (!computer.sessions) return { kind: "network-error" };
  const target = { machineId, workspaceId, worktreeSlug, sessionId };
  const running = computer.sessions.running(target);
  if (running) return { kind: "session-alive", target, daemonEpoch: running.daemonEpoch };
  return { kind: computer.sessions.complete ? "session-gone" : "inventory-incomplete" };
}
