import type { RegisteredProject } from "../../lib/tauri";
import { pairedDuplicateMatcher } from "../../lib/projectPromotion";
import type { SidebarHost } from "./sidebarLabels";
import type { RemoteHostState } from "../../state/remoteHostStore";

export { normalizeMachineToken, resolveSshHostToPairedHost } from "../../lib/machineGroups";

export function deduplicateSidebarProjects(
  projects: RegisteredProject[],
  hosts: readonly SidebarHost[],
  remoteState: RemoteHostState,
  protectedWorkspaceIds?: ReadonlySet<string>,
): RegisteredProject[] {
  const duplicateOf = pairedDuplicateMatcher(projects, hosts, remoteState);
  const kept = projects.filter((project) =>
    protectedWorkspaceIds?.has(project.workspaceId) === true || duplicateOf(project) === undefined);
  return kept.length === projects.length ? projects : kept;
}
