import { invoke } from "@tauri-apps/api/core";
import { isPairedProxySessionId, pendingSshOwnerSessionId } from "./remoteProject";

/** Frontend ids minted for panes adopted from a paired host's layout carry the owner's session id. */
const LAYOUT_SYNC_SESSION_PREFIX = "layout-sync:";

// A proxy id is a hash of its target, so the session it stands for never changes.
const ownerByProxyId = new Map<string, string>();
const pending = new Set<string>();
const listeners = new Set<() => void>();
/** Waits between asks for a proxy the daemon did not answer; a changed pane asks again from the start. */
const RETRY_DELAYS_MS = [1_000, 5_000, 30_000];
const retries = new Map<string, ReturnType<typeof setTimeout>>();

/** Asks the daemon which session of the paired host each unknown `daemon-session:*` id stands for. */
export function resolvePairedSessionOwners(proxyIds: Iterable<string>): void {
  for (const proxyId of proxyIds) {
    if (ownerByProxyId.has(proxyId) || pending.has(proxyId)) continue;
    askOwner(proxyId, 0);
  }
}

function askOwner(proxyId: string, attempt: number): void {
  clearTimeout(retries.get(proxyId));
  retries.delete(proxyId);
  pending.add(proxyId);
  void invoke<string | null>("cmd_paired_session_owner", { sessionId: proxyId })
    .catch((error: unknown) => {
      console.warn("Could not resolve a paired session's owner", error);
      return null;
    })
    .then((owner) => {
      // A test reset the module while this was in flight.
      if (!pending.delete(proxyId)) return;
      if (owner) {
        ownerByProxyId.set(proxyId, owner);
        for (const listener of [...listeners]) listener();
      } else if (attempt < RETRY_DELAYS_MS.length) {
        retries.set(proxyId, setTimeout(() => askOwner(proxyId, attempt + 1), RETRY_DELAYS_MS[attempt]));
      }
    });
}

/** The session id a pane has on the machine that runs it; a proxy not resolved yet keeps its own id. */
export function owningBackendSessionId(sessionId: string, backendSessionId: string): string {
  if (!isPairedProxySessionId(backendSessionId)) return backendSessionId;
  const owner = ownerByProxyId.get(backendSessionId);
  if (owner) return owner;
  return (sessionId.startsWith(LAYOUT_SYNC_SESSION_PREFIX) && sessionId.slice(LAYOUT_SYNC_SESSION_PREFIX.length))
    || backendSessionId;
}

/** One id for every form that names a session: its owner's, as far as this window knows it. */
export function canonicalSessionId(backendSessionId: string): string {
  return pendingSshOwnerSessionId(backendSessionId) ?? owningBackendSessionId("", backendSessionId);
}

/** Grows with every resolved proxy; entries are never removed. */
export function pairedSessionOwnersVersion(): number {
  return ownerByProxyId.size;
}

export function subscribePairedSessionOwners(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function resetPairedSessionOwnersForTest(): void {
  ownerByProxyId.clear();
  pending.clear();
  for (const timer of retries.values()) clearTimeout(timer);
  retries.clear();
}
