/** The last session of an account: published when a person picks one, and looked up again later. */

type Selection = { machineId: string | null; workspaceId: string | null; worktreeSlug: string | null; sessionId: string | null };
type Target = { machineId: string; workspaceId: string; worktreeSlug: string | null; sessionId: string };

export interface ContinuityPublication {
  isCurrent(): boolean;
  publish(target: Selection): Promise<boolean>;
}

type Revision = { revision: number };
type Scope = { readonly origin: string; readonly token: string; readonly accountId: string | null };
type Operations = {
  isCurrent(): boolean;
  read(signal: AbortSignal): Promise<Revision | null>;
  write(target: Target, revision: number, signal: AbortSignal): Promise<Revision>;
};

/**
 * Publishes picks with the revision read when the pick was made, so a pick on another phone in
 * between wins; the next pick builds on this phone's own last write.
 */
export function createContinuityPublisher() {
  let current: AbortController | null = null;
  let writing: { scope: Scope; controller: AbortController; expected: number; ack: Promise<number | null> } | null = null;

  function invalidate() {
    current?.abort();
    writing?.controller.abort();
    current = null;
    writing = null;
  }

  function begin(scope: Scope, ops: Operations): ContinuityPublication {
    const prior = writing && writing.scope.origin === scope.origin && writing.scope.token === scope.token &&
      (writing.scope.accountId === null || writing.scope.accountId === scope.accountId) ? writing : null;
    if (!prior) invalidate();
    else if (current !== prior.controller) current?.abort();
    const controller = new AbortController();
    current = controller;
    const isCurrent = () => current === controller && !controller.signal.aborted && ops.isCurrent();
    // Read at selection time. Superseding a pick cannot undo a write already accepted by the server.
    const baseline = ops.read(controller.signal).then(
      (pointer) => ({ ok: true, revision: pointer?.revision ?? 0 } as const),
      (error: unknown) => ({ ok: false, error } as const),
    );
    let consumed = false;
    return { isCurrent, async publish({ machineId, workspaceId, worktreeSlug, sessionId }) {
      if (consumed) return false;
      consumed = true;
      if (!machineId?.trim() || !workspaceId?.trim() || !sessionId?.trim()) return false;
      const [result, ack] = await Promise.all([baseline, prior?.ack ?? null]);
      if (!isCurrent()) return false;
      if (!result.ok) throw result.error;
      // Advance only across our own acknowledged CAS, never across another device's write.
      const expected = prior?.expected === result.revision && ack === result.revision + 1 ? ack : result.revision;
      const write = ops.write({ machineId, workspaceId, worktreeSlug, sessionId }, expected, controller.signal);
      const pending = { scope: { ...scope }, controller, expected, ack: write.then(r => r.revision, () => null) };
      writing = pending;
      try { await write; } finally { if (writing === pending) writing = null; }
      return isCurrent();
    } };
  }
  return { begin, invalidate };
}

/** What is known about the computers of the account, from the lists that the app loads anyway. */
export interface ContinuityInventory<Running> {
  /** False until the computer list was read. */
  loaded: boolean;
  failed: boolean;
  computer(machineId: string): ComputerInventory<Running> | null;
}

export interface ComputerInventory<Running> {
  online: boolean;
  state: "loading" | "ready" | "refused" | "failed";
  hasWorktree(workspaceId: string, worktreeSlug: string | null): boolean;
  /** Absent when the computer listed no sessions, which says nothing about them. */
  sessions?: { running(target: Target): Running | null; complete: boolean };
}

export type ContinuityKind =
  | "loading"
  | "absent"
  | "machine-unknown"
  | "machine-offline"
  | "grant-missing"
  | "worktree-gone"
  | "session-gone"
  | "inventory-incomplete"
  | "network-error";

/** Where the last session stands. */
export function resolveContinuity<Running>(
  pointer: Selection | null,
  inventory: ContinuityInventory<Running>,
): { kind: ContinuityKind } | { kind: "session-alive"; target: Target; running: Running } {
  const { machineId, workspaceId, sessionId } = pointer ?? {};
  const worktreeSlug = pointer?.worktreeSlug ?? null;
  if (!machineId || !workspaceId || !sessionId) return { kind: "absent" };
  if (inventory.failed) return { kind: "network-error" };
  if (!inventory.loaded) return { kind: "loading" };
  const computer = inventory.computer(machineId);
  if (!computer) return { kind: "machine-unknown" };
  if (!computer.online) return { kind: "machine-offline" };
  if (computer.state === "loading") return { kind: "loading" };
  if (computer.state !== "ready") return { kind: computer.state === "refused" ? "grant-missing" : "network-error" };
  if (!computer.hasWorktree(workspaceId, worktreeSlug)) return { kind: "worktree-gone" };
  // A listing that failed is a transport answer about the listing, not a statement about the session.
  if (!computer.sessions) return { kind: "network-error" };
  const target = { machineId, workspaceId, worktreeSlug, sessionId };
  const running = computer.sessions.running(target);
  if (running) return { kind: "session-alive", target, running };
  // Only a complete listing may say that a session is gone: absence in a partial one (a capped
  // fetch, a workspace it never scanned, rows it rejected) is no evidence of removal.
  return { kind: computer.sessions.complete ? "session-gone" : "inventory-incomplete" };
}
