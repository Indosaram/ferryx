import { resolveContinuity, type ContinuityKind } from "@ferryx/remote-core/continuity";
import { machineDisplayLabel } from "../lib/machineLabel";
import type { AccountContinuityPointer, AccountLastSelectedTarget } from "./accountSession";
import { isPathWithinWorktree } from "./remoteSessionInventory";
import type { AccountWorktreeOption, UseAccountWorktreesResult } from "./useAccountWorktrees";

export type ContinuityRestoreResult =
  | { kind: ContinuityKind }
  | { kind: "session-alive"; option: AccountWorktreeOption };

type ContinuityDiscovery = Pick<UseAccountWorktreesResult, "initialized" | "loading" | "error" | "machines" | "machineStatuses" | "accountOptions" | "sessionInventories">;

export function resolveAccountContinuity(
  pointer: AccountContinuityPointer | null,
  discovery: ContinuityDiscovery,
): ContinuityRestoreResult {
  const result = resolveContinuity(pointer, {
    failed: Boolean(discovery.error),
    loaded: discovery.initialized && !discovery.loading,
    computer(machineId) {
      const machine = discovery.machines.find((row) => row.machineId === machineId);
      if (!machine) return null;
      const status = discovery.machineStatuses[machineId];
      const inventory = discovery.sessionInventories[machineId];
      return {
        online: machine.online && status?.status !== "offline",
        state: stateOf(status),
        hasWorktree: (workspaceId, worktreeSlug) => optionsOf(discovery, { machineId, workspaceId, worktreeSlug }).length > 0,
        sessions: inventory && {
          complete: inventory.completeness === "complete",
          running: (target) => inventory.entries.find((row) => row.sessionId === target.sessionId && row.machineId === machineId &&
            row.workspaceId === target.workspaceId && row.worktreeSlug === target.worktreeSlug && row.running) ?? null,
        },
      };
    },
  });
  if (result.kind !== "session-alive") return result;
  const { target, running: entry } = result;
  const candidates = optionsOf(discovery, target);
  const matchedExternal = target.worktreeSlug === null && entry.cwd
    ? candidates.find((row) => row.worktreePath && isPathWithinWorktree(entry.cwd, row.worktreePath))
    : undefined;
  const option = matchedExternal ?? candidates.find((row) => !row.worktreePath) ?? candidates[0];
  return { kind: "session-alive", option: { ...option, sessionId: entry.sessionId, daemonEpoch: entry.daemonEpoch, attachOnly: true } };
}

function optionsOf(
  { accountOptions }: ContinuityDiscovery,
  target: { machineId: string; workspaceId: string; worktreeSlug: string | null },
): AccountWorktreeOption[] {
  return accountOptions.filter((row) => row.machineId === target.machineId &&
    row.workspaceId === target.workspaceId && (row.worktreeSlug ?? null) === target.worktreeSlug);
}

function stateOf(status: ContinuityDiscovery["machineStatuses"][string] | undefined): "loading" | "ready" | "refused" | "failed" {
  if (!status || status.status === "idle" || status.status === "tunneling") return "loading";
  if (status.status !== "error") return "ready";
  return status.errorCode && /GRANT|UNAUTHORIZED|FORBIDDEN|ACCESS_REQUIRED/.test(status.errorCode) ? "refused" : "failed";
}

/** The notices a refused automatic restore may publish. */
export type ContinuityRestoreFailureNotice = "session-gone" | "network-error";

/** Refusals that name this exact target as absent or restarted. Every other refusal — a 5xx,
 *  a timed-out or unparsable listing, an unconfirmed attach, a rejected pick, or a dropped
 *  fetch (no typed code at all) — is transient and leaves the attempt retryable. */
const TARGET_ABSENT_FAILURES: ReadonlySet<string> = new Set([
  "SESSION_GONE",
  "EPOCH_CHANGED",
  "SSH_NO_TERMINAL",
]);

/**
 * Classifies a refused restore attempt by its typed cause. Only a refusal that names the exact
 * session as absent, restarted, or impossible to restart in this project may claim the session
 * ended; a server error or a transport failure must stay retryable instead of telling the user
 * their session is gone.
 */
export function continuityRestoreFailureFor(
  failure: { code: string } | null,
): ContinuityRestoreFailureNotice {
  if (!failure) return "network-error";
  return TARGET_ABSENT_FAILURES.has(failure.code) ? "session-gone" : "network-error";
}

export const continuityRestoreMessages: Record<Exclude<ContinuityRestoreResult["kind"], "session-alive" | "absent">, string> = {
  loading: "Finding your last session...",
  "machine-unknown": "Your last session's computer is no longer on this account. Choose a session.",
  "machine-offline": "Your last session's computer is offline. Open Ferryx on it or choose another session.",
  "grant-missing": "Access to your last session's computer is unavailable. Reconnect it or choose another session.",
  "session-gone": "Your last session is no longer running. Choose a session; no replacement was started.",
  "inventory-incomplete": "Still checking your last session. It will open as soon as this computer finishes listing its sessions.",
  "worktree-gone": "Your last session's worktree is no longer available. Choose a session.",
  "network-error": "Couldn't resolve your last session. Check the connection or choose a session.",
};

/** The same fallback decision is used by auto-restore and by the resume card. */
export function canRestoreStoredTarget(kind: ContinuityRestoreResult["kind"]): boolean {
  return kind === "absent" || kind === "machine-unknown" || kind === "worktree-gone";
}

export function resolveWaitingLastTarget(
  pointer: AccountContinuityPointer | null,
  discovery: ContinuityDiscovery,
  stored: AccountLastSelectedTarget | null,
): (AccountLastSelectedTarget & { machineName: string; offline: boolean }) | null {
  if (!discovery.initialized || discovery.loading || discovery.error) return null;
  const { kind } = resolveAccountContinuity(pointer, discovery);
  let target: AccountLastSelectedTarget | null = null;
  if (canRestoreStoredTarget(kind)) {
    target = stored;
  } else if ((kind === "machine-offline" || kind === "network-error") && pointer?.machineId && pointer.workspaceId) {
    target = { machineId: pointer.machineId, workspaceId: pointer.workspaceId,
      worktreeSlug: pointer.worktreeSlug, sessionId: pointer.sessionId };
  }
  if (!target) return null;
  const machine = discovery.machines.find((row) => row.machineId === target.machineId);
  if (!machine) return null;
  const status = discovery.machineStatuses[target.machineId]?.status;
  const offline = !machine.online || status === "offline";
  return offline || status === "error"
    ? { ...target, machineName: machineDisplayLabel(machine), offline }
    : null;
}
