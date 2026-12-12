import type { RegisteredProject } from "./types";

export interface ProjectGroup {
  groupId: string;
  primaryProject: RegisteredProject;
  memberProjects: RegisteredProject[];
}

const NORMALIZED_REMOTE_CACHE_LIMIT = 512;
const normalizedRemoteCache = new Map<string, string | null>();

export function normalizeGitRemote(url: string | null | undefined): string | null {
  const value = url?.trim();
  if (!value || /^[a-z]:[\\/]/i.test(value)) return null;
  if (normalizedRemoteCache.has(value)) {
    return normalizedRemoteCache.get(value) ?? null;
  }
  const scp = value.includes("://") ? null : /^(?:[^@\s/:]+@)?([^:\s/]+):(.+)$/.exec(value);
  let host: string;
  let path: string;
  if (scp) {
    host = scp[1].toLowerCase();
    path = scp[2];
  } else {
    try {
      const parsed = new URL(value);
      if (!["https:", "http:", "ssh:", "git:"].includes(parsed.protocol)) {
        cacheNormalizedRemote(value, null);
        return null;
      }
      host = parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.host : parsed.hostname;
      path = parsed.pathname;
    } catch (error) {
      if (error instanceof TypeError) {
        cacheNormalizedRemote(value, null);
        return null;
      }
      throw error;
    }
  }
  if (host === "ssh.github.com") host = "github.com";
  if (host === "github.com") path = path.toLowerCase();
  path = path.replace(/^\/+|\/+$/g, "").replace(/\.git$/, "");
  const normalized = host && path ? `${host}/${path}` : null;
  cacheNormalizedRemote(value, normalized);
  return normalized;
}

function cacheNormalizedRemote(raw: string, normalized: string | null): void {
  if (normalizedRemoteCache.size >= NORMALIZED_REMOTE_CACHE_LIMIT) {
    normalizedRemoteCache.clear();
  }
  normalizedRemoteCache.set(raw, normalized);
}

export function getProjectFolderName(project: RegisteredProject): string {
  const raw = project.repoRoot.replace(/[\\/]+$/, "");
  const parts = raw.split(/[\\/]/).filter(Boolean);
  const folder = parts.at(-1) || project.workspaceId;
  return folder.toLowerCase();
}

export function matchesSameProject(a: RegisteredProject, b: RegisteredProject): boolean {
  const hostA = a.target && a.target.kind !== "local" ? `${a.target.kind}:${a.target.hostId}` : "local";
  const hostB = b.target && b.target.kind !== "local" ? `${b.target.kind}:${b.target.hostId}` : "local";
  if (hostA === hostB) {
    if (a.workspaceId === b.workspaceId) return true;
    if (a.gitCommonDir && b.gitCommonDir && isOwnGitRoot(a) && isOwnGitRoot(b) &&
        normalizeGitDirectory(a.gitCommonDir) === normalizeGitDirectory(b.gitCommonDir)) return true;
  }

  const remoteA = normalizeGitRemote(a.gitRemote);
  const remoteB = normalizeGitRemote(b.gitRemote);
  return remoteA !== null && remoteA === remoteB && isOwnGitRoot(a) && isOwnGitRoot(b);
}

/**
 * Whether `repoRoot` is the project's own Git top level. A plain folder inside another
 * repository inherits that repository's `.git` (and its remote), which the probe reports as a
 * `gitRoot` above `repoRoot`; such a folder is a different project and must never be folded
 * into the repository that contains it. A missing `gitRoot` predates the field, when only
 * repositories could be registered, so it counts as its own root.
 */
function isOwnGitRoot(project: RegisteredProject): boolean {
  if (!project.gitRoot) return true;
  return normalizeGitDirectory(project.gitRoot) === normalizeGitDirectory(project.repoRoot);
}

function normalizeGitDirectory(path: string): string {
  if (/^[a-z]:[\\/]/i.test(path) || path.startsWith("\\\\") || path.startsWith("//?/")) {
    return path.replace(/\\/g, "/").replace(/^\/\/\?\//, "")
      .replace(/^UNC\//i, "//").replace(/\/+$/, "").toLowerCase();
  }
  return path.replace(/\/+$/, "");
}

export function groupProjects(projects: RegisteredProject[]): ProjectGroup[] {
  const groups: ProjectGroup[] = [];
  const byWorkspace = new Map<string, ProjectGroup>();
  const byCommonDir = new Map<string, ProjectGroup>();
  const byRemote = new Map<string, ProjectGroup>();

  const projectKeys = (project: RegisteredProject) => {
    const host = project.target && project.target.kind !== "local"
      ? `${project.target.kind}:${project.target.hostId}`
      : "local";
    const ownRoot = isOwnGitRoot(project);
    const workspaceKey = `${host}\0${project.workspaceId}`;
    const commonDirKey = project.gitCommonDir && ownRoot
      ? `${host}\0${normalizeGitDirectory(project.gitCommonDir)}`
      : null;
    const remoteKey = ownRoot ? normalizeGitRemote(project.gitRemote) : null;
    return { workspaceKey, commonDirKey, remoteKey };
  };

  const indexProject = (project: RegisteredProject, group: ProjectGroup) => {
    const { workspaceKey, commonDirKey, remoteKey } = projectKeys(project);
    byWorkspace.set(workspaceKey, group);
    if (commonDirKey) byCommonDir.set(commonDirKey, group);
    if (remoteKey) byRemote.set(remoteKey, group);
  };

  for (const project of projects) {
    const { workspaceKey, commonDirKey, remoteKey } = projectKeys(project);
    const matched = new Set<ProjectGroup>();
    const gWorkspace = byWorkspace.get(workspaceKey);
    if (gWorkspace) matched.add(gWorkspace);
    if (commonDirKey) {
      const gCommon = byCommonDir.get(commonDirKey);
      if (gCommon) matched.add(gCommon);
    }
    if (remoteKey) {
      const gRemote = byRemote.get(remoteKey);
      if (gRemote) matched.add(gRemote);
    }

    if (matched.size > 0) {
      const matching = matched.size === 1
        ? [...matched]
        : [...matched].sort((left, right) => groups.indexOf(left) - groups.indexOf(right));
      const existing = matching[0];
      // A newly resolved checkout can connect a host-local worktree group to a remote group.
      for (const group of matching.slice(1)) {
        for (const member of group.memberProjects) {
          existing.memberProjects.push(member);
          indexProject(member, existing);
        }
        groups.splice(groups.indexOf(group), 1);
      }
      existing.memberProjects.push(project);
      indexProject(project, existing);
      existing.primaryProject = existing.memberProjects.find((member) => !member.target || member.target.kind === "local")
        ?? existing.primaryProject;
      existing.groupId = existing.primaryProject.workspaceId;
    } else {
      const created: ProjectGroup = {
        groupId: project.workspaceId,
        primaryProject: project,
        memberProjects: [project],
      };
      groups.push(created);
      indexProject(project, created);
    }
  }

  return groups;
}

export function isProjectGroupActive(group: ProjectGroup, activeProjectId?: string | null): boolean {
  if (!activeProjectId) return false;
  return group.memberProjects.some((member) => member.workspaceId === activeProjectId);
}

export function findGroupForWorkspace(groups: ProjectGroup[], workspaceId?: string | null): ProjectGroup | undefined {
  if (!workspaceId) return undefined;
  return groups.find((g) => g.memberProjects.some((m) => m.workspaceId === workspaceId));
}
