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

/**
 * Workspace ids of rows that stand for an account document entry this desktop cannot open
 * (`AccountProjectPlaceholder`): `account:<machineId>/<workspaceId>`. They are listed with their
 * reason and never registered, listed or spawned.
 */
export const ACCOUNT_PLACEHOLDER_PREFIX = "account:";

export function isAccountPlaceholderWorkspaceId(workspaceId: string | null | undefined): boolean {
  return typeof workspaceId === "string" && workspaceId.startsWith(ACCOUNT_PLACEHOLDER_PREFIX);
}
