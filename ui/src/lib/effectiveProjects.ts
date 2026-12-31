import { getMigratedItem, PROJECTS_STORAGE_KEY } from "./storageKeys";
import type { RegisteredProject } from "./tauri";

/**
 * The project list this window shows. While the account sidebar document is the source it is
 * not what `ferryx.projects` holds (that keeps only this machine's own list), so readers that
 * look a project up by id ask here first and read storage only before App has published.
 */
let effectiveProjects: readonly RegisteredProject[] | null = null;

export function setEffectiveProjects(projects: readonly RegisteredProject[] | null): void {
  effectiveProjects = projects;
}

/** Clears the list only while it is still `projects`, so an App that already republished keeps its own. */
export function releaseEffectiveProjects(projects: readonly RegisteredProject[]): void {
  if (effectiveProjects === projects) effectiveProjects = null;
}

export function getEffectiveProjects(): readonly RegisteredProject[] | null {
  return effectiveProjects;
}

let stored: { raw: string | null; projects: RegisteredProject[] } | null = null;

/**
 * This machine's own list as `ferryx.projects` holds it, rows that are not objects dropped. The
 * same array is returned while storage holds the same text, so callers can cache on it.
 */
export function storedProjects(): RegisteredProject[] {
  let raw: string | null = null;
  try {
    raw = getMigratedItem(PROJECTS_STORAGE_KEY);
  } catch {
    // Storage that cannot be read holds no list.
  }
  if (stored?.raw === raw) return stored.projects;
  let projects: RegisteredProject[] = [];
  try {
    const parsed: unknown = JSON.parse(raw ?? "[]");
    if (Array.isArray(parsed)) {
      projects = parsed.filter((row): row is RegisteredProject => row !== null && typeof row === "object");
    }
  } catch {
    // A malformed list reads as empty.
  }
  stored = { raw, projects };
  return projects;
}

/**
 * The list this window shows, else this machine's own list: a peer's project known only from the
 * account document is never in `ferryx.projects`.
 */
export function listedProjects(): readonly RegisteredProject[] {
  return effectiveProjects ?? storedProjects();
}

export function findListedProject(workspaceId: string): RegisteredProject | undefined {
  return listedProjects().find((project) => project.workspaceId === workspaceId);
}

/**
 * Workspace ids of rows that stand for an account document entry this desktop cannot open
 * (`AccountProjectPlaceholder`): `account:<machineId>/<workspaceId>`. They are listed with their
 * reason and never registered, listed or spawned.
 */
export const ACCOUNT_PLACEHOLDER_PREFIX = "account:";

export function isAccountPlaceholderWorkspaceId(workspaceId: string | null | undefined): boolean {
  return typeof workspaceId === "string" && workspaceId.startsWith(ACCOUNT_PLACEHOLDER_PREFIX);
}

/** Whether `projects` has only a placeholder for a project: its machine cannot be reached, and nobody removed it. */
export function isListedAsUnavailable(
  projects: readonly RegisteredProject[],
  { workspaceId, remoteWorkspaceId, target }: Pick<RegisteredProject, "workspaceId" | "remoteWorkspaceId" | "target">,
): boolean {
  const ownerId = remoteWorkspaceId ?? workspaceId;
  // The host id of a paired machine ends in its machine id (`remoteHostKey`); one from an older pairing does not.
  const hostId = target?.kind === "pairedDaemon" && target.hostId.includes("/host/") ? target.hostId : null;
  return projects.every((project) => project.workspaceId !== workspaceId) && projects.some(({ workspaceId: id }) => {
    if (!isAccountPlaceholderWorkspaceId(id)) return false;
    const separator = id.indexOf("/");
    const machineId = id.slice(ACCOUNT_PLACEHOLDER_PREFIX.length, separator);
    return id.slice(separator + 1) === ownerId && (hostId === null || hostId.endsWith(`/host/${encodeURIComponent(machineId)}`));
  });
}

/** `projects` and those of `before` that they list as unavailable. */
export function withUnavailableProjects(before: readonly RegisteredProject[], projects: readonly RegisteredProject[]): RegisteredProject[] {
  return [...projects, ...before.filter((project) => isListedAsUnavailable(projects, project))];
}
