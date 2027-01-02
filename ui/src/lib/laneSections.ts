// Which section of the lane order a sidebar group uses.
import { qualifiedLaneWorkspaceId, type LaneOwner, type LaneOwnerOf } from "./sidebarPersistence";
import type { RegisteredProject } from "./types";

/** A lookup over `laneOwnersOf`; absent owners keep every key legacy. */
export function laneOwnerLookup(owners: Readonly<Record<string, LaneOwner>> | undefined): LaneOwnerOf | undefined {
  return owners ? (workspaceId) => owners[workspaceId] ?? null : undefined;
}

/**
 * The section a sidebar group's lane order is read from and written to.
 *
 * A group can hold members of several machines and each viewer picks its own primary, so the
 * section is the lexicographically smallest qualified `<machineId>~<workspaceId>` among the
 * members that have an owner: the same on every viewer. With none (or no owners at all, an older
 * hub) it is the primary's plain workspace id, as before key format 2.
 */
export function groupSectionId(
  group: { readonly primaryProject: RegisteredProject; readonly memberProjects: readonly RegisteredProject[] },
  ownerOf?: LaneOwnerOf,
): string {
  return groupMemberSections(group, ownerOf)[0] ?? group.primaryProject.workspaceId;
}

/** The group members' qualified sections in id order, the first of which is `groupSectionId`. */
export function groupMemberSections(
  group: { readonly memberProjects: readonly RegisteredProject[] },
  ownerOf?: LaneOwnerOf,
): string[] {
  if (!ownerOf) return [];
  const sections = new Set<string>();
  for (const member of group.memberProjects) {
    const owner = ownerOf(member.workspaceId);
    if (owner) sections.add(qualifiedLaneWorkspaceId(owner.machineId, owner.workspaceId));
  }
  return [...sections].sort((left, right) => (left < right ? -1 : left > right ? 1 : 0));
}
