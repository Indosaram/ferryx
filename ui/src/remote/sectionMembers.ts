import type { SidebarModel, SidebarProjectNode } from "../components/sidebar/sidebarModel";
import type { RemoteSidebarTarget } from "./RemoteSidebar";
import { normalizeRemotePath } from "./remoteSessionInventory";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";

/**
 * Each member's filter labels, in member order, as `projectFilterLabels` wrote them: a local member
 * adds its folder, any other its folder and host. Null when the snapshot does not line up.
 */
function memberFilterLabels(project: SidebarProjectNode): Map<string, readonly string[]> | null {
  const width = (kind: SidebarProjectNode["members"][number]["kind"]) => (kind === "local" ? 1 : 2);
  if (project.members.reduce((total, member) => total + width(member.kind), 0) !== project.filterLabels.length) return null;
  const labels = new Map<string, readonly string[]>();
  let at = 0;
  for (const member of project.members) {
    labels.set(member.workspaceId, project.filterLabels.slice(at, at + width(member.kind)));
    at += width(member.kind);
  }
  return labels;
}

/**
 * Drops from one machine's model the paired members (and their rows) whose machine has its own
 * section, so each project appears once, under the machine that owns it. A project left with no
 * member is dropped entirely; a paired member whose machine has no section stays. The header's
 * label, host, status and filter labels then describe the members that are left.
 */
export function dropMembersShownElsewhere(model: SidebarModel, sectionMachineId: string, sectionIds: ReadonlySet<string>): SidebarModel {
  let changed = false;
  const projects: SidebarProjectNode[] = [];
  for (const project of model.projects) {
    const elsewhere = new Set(project.members
      .filter((member) => member.kind === "paired" && member.machineId !== null
        && member.machineId !== sectionMachineId && sectionIds.has(member.machineId))
      .map((member) => member.workspaceId));
    if (elsewhere.size === 0) {
      projects.push(project);
      continue;
    }
    changed = true;
    const members = project.members.filter((member) => !elsewhere.has(member.workspaceId));
    if (members.length === 0) continue;
    const primaryDropped = elsewhere.has(project.primaryWorkspaceId);
    const primary = primaryDropped ? members[0]! : members.find((member) => member.workspaceId === project.primaryWorkspaceId) ?? members[0]!;
    const labels = memberFilterLabels(project);
    const [folder, host = null] = labels?.get(primary.workspaceId) ?? [];
    // A lone paired or SSH member names its host in the header (`groupHeaderShowsHost`).
    const showHost = members.length === 1 && primary.kind !== "local";
    projects.push({
      ...project,
      members,
      primaryWorkspaceId: primary.workspaceId,
      label: folder === undefined ? project.label : showHost && host ? `${folder} (${host})` : folder,
      // The host and the paired status were the dropped primary's; a snapshot carries neither for
      // the member that takes its place.
      hostLabel: primaryDropped ? (host ?? null) : project.hostLabel,
      status: primaryDropped ? null : project.status,
      filterLabels: labels ? members.flatMap((member) => labels.get(member.workspaceId) ?? []) : [project.label],
      worktrees: project.worktrees.filter((node) => !elsewhere.has(node.workspaceId)),
    });
  }
  if (!changed) return model;
  const kept = new Set(projects.map((project) => project.groupId));
  return {
    ...model,
    projects,
    collapsedGroupIds: model.collapsedGroupIds.filter((groupId) => kept.has(groupId)),
    emptyState: projects.length > 0 ? null : "noProjects",
  };
}

export function sshOwnerTarget(
  sections: readonly RemoteSidebarSection[],
  sectionMachineId: string,
  workspaceId: string,
  worktreeSlug: string | null,
  worktreePath?: string | null,
): RemoteSidebarTarget | null {
  const section = sections.find((candidate) => candidate.machineId === sectionMachineId);
  const project = section?.model?.projects.find((candidate) =>
    candidate.members.some((member) => member.workspaceId === workspaceId));
  const member = project?.members.find((candidate) => candidate.workspaceId === workspaceId);
  const ownerMachineId = member?.kind === "ssh" ? (member as { ownerMachineId?: unknown }).ownerMachineId : null;
  if (typeof ownerMachineId !== "string" || ownerMachineId === sectionMachineId) return null;
  const owner = sections.find((candidate) => candidate.machineId === ownerMachineId);
  if (!owner?.model || owner.state !== "ok") return null;
  const sourceNode = project?.worktrees.find((node) =>
    node.workspaceId === workspaceId && (node.worktreeSlug ?? null) === (worktreeSlug ?? null)
    && (!worktreePath || normalizeRemotePath(node.path) === normalizeRemotePath(worktreePath)));
  const path = normalizeRemotePath(worktreePath ?? sourceNode?.path);
  if (!path) return null;
  for (const ownerProject of owner.model.projects) {
    const node = ownerProject.worktrees.find((candidate) => normalizeRemotePath(candidate.path) === path);
    if (node) return { machineId: ownerMachineId, project: ownerProject, node };
  }
  return null;
}
