// The last session of the account: read when the phone starts, written when a session is chosen.
import { type ContinuityInventory, createContinuityPublisher, resolveContinuity } from "../../../packages/remote-core/src/continuity";
import { ConnectionError } from "./faults";
import type { AccountSession, ContinuityPointer, NetworkPort, SessionTarget } from "./types";

export interface ContinuityPorts {
  session(): AccountSession | null;
  read(session: AccountSession, signal: AbortSignal): Promise<ContinuityPointer | null>;
  write(session: AccountSession, expectedRevision: number, target: SessionTarget, signal: AbortSignal): Promise<ContinuityPointer>;
}

export type PublishResult = "published" | "superseded" | "newer-elsewhere" | "failed";

const same = (a: AccountSession, b: AccountSession | null) => a.token === b?.token && a.origin === b.origin;

/** Publishes the sessions a person picks, and says what became of each. */
export function createPublisher(ports: ContinuityPorts) {
  const publisher = createContinuityPublisher();
  return {
    begin(): { publish(target: SessionTarget): Promise<PublishResult> } {
      const session = ports.session();
      if (!session) return { publish: async () => "superseded" };
      const publication = publisher.begin(
        { ...session, accountId: null },
        {
          isCurrent: () => same(session, ports.session()),
          read: (signal) => ports.read(session, signal),
          write: (target, revision, signal) => ports.write(session, revision, target, signal),
        },
      );
      return {
        async publish(target) {
          try {
            return (await publication.publish(target)) ? "published" : "superseded";
          } catch (error) {
            if (!publication.isCurrent()) return "superseded";
            return error instanceof ConnectionError && error.status === 409 ? "newer-elsewhere" : "failed";
          }
        },
      };
    },
    invalidate: publisher.invalidate,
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

export type Inventory = ContinuityInventory<{ daemonEpoch: string }>;
export type Restore = ReturnType<typeof resolveContinuity<{ daemonEpoch: string }>>;

/** Where the last session stands, also while it is not read yet. */
export function resolveRestore(state: PointerState, inventory: Inventory): Restore {
  if (state.kind === "loading") return { kind: "loading" };
  if (state.kind === "failed") return { kind: "network-error" };
  return resolveContinuity(state.pointer, inventory);
}
