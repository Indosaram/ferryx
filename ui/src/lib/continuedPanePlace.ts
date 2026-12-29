import type { RegisteredProject } from "./tauri";

/** Where the desktop shows a pane of this computer that no tab shows yet. */
export type PanePlace =
  /** A tab of the open project. */
  | { readonly kind: "here" }
  /** A tab of another project of this computer, opened first. */
  | { readonly kind: "switch"; readonly workspaceId: string }
  /** No project of this computer exists: the pane's folder is added as one. */
  | { readonly kind: "register"; readonly repoPath: string }
  | { readonly kind: "none" };

function within(path: string, root: string): boolean {
  const trimmed = root.replace(/[\\/]+$/, "");
  return path === trimmed || path.startsWith(`${trimmed}/`) || path.startsWith(`${trimmed}\\`);
}

/**
 * A tab needs a worktree of an open project of this computer: an SSH or paired project's tab runs
 * on that host. An open project of this computer holds the pane whatever its folder, so the owner
 * stays where they are. Otherwise the project of this computer that holds its folder is opened,
 * else the first project of this computer, else its folder is added (a plain folder, such as the
 * home folder, is a project too).
 */
export function placePane(input: {
  readonly projects: readonly RegisteredProject[];
  readonly active: RegisteredProject | null;
  /** The pane's folder, when known. */
  readonly cwd: string | null;
}): PanePlace {
  const local = (project: RegisteredProject) => !project.target || project.target.kind === "local";
  if (input.active && local(input.active)) return { kind: "here" };
  const others = input.projects.filter(
    (project) => local(project) && project.workspaceId !== input.active?.workspaceId,
  );
  const cwd = input.cwd;
  const owner = cwd
    ? others
        .filter((project) => within(cwd, project.repoRoot))
        .sort((a, b) => b.repoRoot.length - a.repoRoot.length)[0]
    : undefined;
  const chosen = owner ?? others[0];
  if (chosen) return { kind: "switch", workspaceId: chosen.workspaceId };
  if (cwd) return { kind: "register", repoPath: cwd };
  return { kind: "none" };
}
