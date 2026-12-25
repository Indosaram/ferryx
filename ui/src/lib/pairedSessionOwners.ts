import { invoke } from "@tauri-apps/api/core";
import { isPairedProxySessionId } from "./remoteProject";

/** Frontend ids minted for panes adopted from a paired host's layout carry the owner's session id. */
const LAYOUT_SYNC_SESSION_PREFIX = "layout-sync:";

// A proxy id is a hash of its target, so the session it stands for never changes.
const ownerByProxyId = new Map<string, string>();
const pending = new Set<string>();
const listeners = new Set<() => void>();

/** Asks the daemon which session of the paired host each unknown `daemon-session:*` id stands for. */
export function resolvePairedSessionOwners(proxyIds: Iterable<string>): void {
  for (const proxyId of proxyIds) {
    if (ownerByProxyId.has(proxyId) || pending.has(proxyId)) continue;
    pending.add(proxyId);
    void invoke<string | null>("cmd_paired_session_owner", { sessionId: proxyId })
      .then((owner) => {
        if (!owner) return;
        ownerByProxyId.set(proxyId, owner);
        for (const listener of [...listeners]) listener();
      })
      .catch((error: unknown) => console.warn("Could not resolve a paired session's owner", error))
      .finally(() => pending.delete(proxyId));
  }
}

/** The session id a pane has on the machine that runs it; a proxy not resolved yet keeps its own id. */
export function owningBackendSessionId(sessionId: string, backendSessionId: string): string {
  if (!isPairedProxySessionId(backendSessionId)) return backendSessionId;
  const owner = ownerByProxyId.get(backendSessionId);
  if (owner) return owner;
  return (sessionId.startsWith(LAYOUT_SYNC_SESSION_PREFIX) && sessionId.slice(LAYOUT_SYNC_SESSION_PREFIX.length))
    || backendSessionId;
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
}
