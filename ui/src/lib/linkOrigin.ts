import { findListedProject } from "./effectiveProjects";
import type { LinkOriginContext } from "./linkRouting";
import { isPairedProxySessionId, isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { remoteHostStore, type HostEndpoint } from "../state/remoteHostStore";

function hostDisplayName(host: HostEndpoint | undefined, fallback: string): string {
  return host?.displayName?.trim() || host?.name?.trim() || fallback;
}

/**
 * Resolves the authoritative machine origin of a workspace / terminal / chat session.
 * Never falls back to `{ kind: "local" }` when the workspace or session is known to be remote
 * (`daemon:`, `ssh:`, or `daemon-session:`) so remote `localhost` URLs never silently hit this machine.
 */
export function resolveWorkspaceLinkOrigin(
  workspaceId: string | null | undefined,
  backendSessionId?: string | null,
  explicitHostId?: string | null,
): LinkOriginContext {
  const wsId = workspaceId?.trim() || null;
  const pairedWs = isPairedWorkspaceId(wsId);
  const sshWs = isRemoteWorkspaceId(wsId);
  const pairedProxy = isPairedProxySessionId(backendSessionId);

  if (!pairedWs && !sshWs && !pairedProxy) {
    return { kind: "local" };
  }

  const project = wsId ? findListedProject(wsId) : undefined;
  const hosts = remoteHostStore.getState().hosts;

  if (pairedWs || pairedProxy) {
    const candidateHostId =
      (project?.target?.kind === "pairedDaemon" ? project.target.hostId : null) ??
      (explicitHostId && explicitHostId !== "local" ? explicitHostId.trim() : null);
    if (candidateHostId) {
      const host =
        hosts[candidateHostId] ??
        Object.values(hosts).find(
          (entry) => entry.hostId === candidateHostId || entry.machineId === candidateHostId,
        );
      return {
        kind: "paired",
        hostId: host?.hostId ?? candidateHostId,
        hostLabel: project?.hostLabel?.trim() || hostDisplayName(host, candidateHostId),
        ...(wsId ? { workspaceId: wsId } : {}),
      };
    }
    return {
      kind: "unresolved-remote",
      label: project?.hostLabel?.trim() || "remote computer",
    };
  }

  if (sshWs) {
    const sshHostId = project?.target?.kind === "ssh" ? project.target.hostId : null;
    if (sshHostId) {
      return {
        kind: "ssh",
        hostId: sshHostId,
        hostLabel: project?.hostLabel?.trim() || sshHostId,
        ...(wsId ? { workspaceId: wsId } : {}),
      };
    }
    return {
      kind: "unresolved-remote",
      label: project?.hostLabel?.trim() || "SSH host",
    };
  }

  return { kind: "local" };
}

export interface ResolveSupervisorLinkOriginInput {
  readonly heldHere: boolean;
  readonly hereId?: string | null;
  readonly holderId?: string | null;
  readonly holderMachineId?: string | null;
  readonly heldByLabel?: string | null;
}

/**
 * Resolves the authoritative machine origin for a Supervisor chat surface.
 * Uses `heldHere`, `hereId`, and `machineId` lookups against `remoteHostStore` rather than
 * human display labels (`bot.heldBy` / `computerLabel`).
 */
export function resolveSupervisorLinkOrigin(
  input: ResolveSupervisorLinkOriginInput,
): LinkOriginContext {
  const remoteMachineId = input.holderId?.trim() || input.holderMachineId?.trim() || null;
  const hereId = input.hereId?.trim() || null;
  const hasAwayLabel = Boolean(input.heldByLabel?.trim());
  const isKnownAway =
    hasAwayLabel || (remoteMachineId !== null && hereId !== null && remoteMachineId !== hereId);

  if (input.heldHere && !isKnownAway) {
    return { kind: "local" };
  }
  if (!hasAwayLabel && (!remoteMachineId || (hereId !== null && remoteMachineId === hereId))) {
    return { kind: "local" };
  }
  if (!hasAwayLabel && hereId !== null && remoteMachineId === hereId) {
    return { kind: "local" };
  }

  if (remoteMachineId) {
    const entries = Object.values(remoteHostStore.getState().hosts);
    const matched =
      entries.find(
        (host) =>
          host.machineId === remoteMachineId &&
          host.authStatus === "paired" &&
          host.grantScope === "machine",
      ) ?? entries.find((host) => host.machineId === remoteMachineId || host.hostId === remoteMachineId);
    if (matched) {
      return {
        kind: "paired",
        hostId: matched.hostId,
        hostLabel: hostDisplayName(matched, input.heldByLabel?.trim() || remoteMachineId),
      };
    }
  }

  return {
    kind: "unresolved-remote",
    label: input.heldByLabel?.trim() || remoteMachineId || "remote computer",
  };
}
