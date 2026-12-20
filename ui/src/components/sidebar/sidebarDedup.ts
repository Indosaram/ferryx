import type { RegisteredProject } from "../../lib/tauri";
import { resolveSshHostToPairedHost } from "../../lib/machineGroups";
import type { SidebarHost } from "./sidebarLabels";
import type { RemoteHostState } from "../../state/remoteHostStore";

export { normalizeMachineToken, resolveSshHostToPairedHost } from "../../lib/machineGroups";

function normalizeRoot(path: string): string {
  return path.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
}

export function deduplicateSidebarProjects(
  projects: RegisteredProject[],
  hosts: readonly SidebarHost[],
  remoteState: RemoteHostState,
  protectedWorkspaceIds?: ReadonlySet<string>,
): RegisteredProject[] {
  const sshToPaired = resolveSshHostToPairedHost(hosts, remoteState);
  if (sshToPaired.size === 0) return projects;

  const pairedRoots = new Set<string>();
  for (const project of projects) {
    if (project.target?.kind === "pairedDaemon") {
      pairedRoots.add(`${project.target.hostId}\0${normalizeRoot(project.repoRoot)}`);
    }
  }
  if (pairedRoots.size === 0) return projects;

  return projects.filter((project) => {
    if (project.target?.kind !== "ssh") return true;
    if (protectedWorkspaceIds?.has(project.workspaceId)) return true;
    const pairedHostId = sshToPaired.get(project.target.hostId);
    if (!pairedHostId) return true;
    return !pairedRoots.has(`${pairedHostId}\0${normalizeRoot(project.repoRoot)}`);
  });
}
