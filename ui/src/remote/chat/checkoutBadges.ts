// The open checkout's branch and pull request for the phone chat header, read from the same
// sidebar rows (and lane lifecycle) the desktop takes its badges from.
import type { SidebarModel, SidebarWorktreeNode } from "../../components/sidebar/sidebarModel";
import { workspaceDisplayLabel } from "../RemoteSessionList";
import { phoneProjectLabel } from "../worktreeSessions";
import type { MobileChatWorkspaceProps } from "./MobileChatWorkspace";

export type CheckoutRef = {
  readonly workspaceId: string | null;
  readonly worktreeSlug: string | null;
  readonly worktreePath?: string | null;
};

export type CheckoutBadges = {
  readonly headerBranch: string | null;
  readonly headerPr: MobileChatWorkspaceProps["headerPr"];
};

const NONE: CheckoutBadges = { headerBranch: null, headerPr: null };

/** The project's name in the sidebar; its workspace id can be an opaque handle. */
export function checkoutProjectLabel(
  model: SidebarModel | null | undefined,
  workspaceId: string | null | undefined,
): string | null {
  if (!workspaceId) return null;
  const project = model?.projects.find((node) => node.members.some((member) => member.workspaceId === workspaceId));
  return (project && phoneProjectLabel(project).name) || workspaceDisplayLabel(workspaceId);
}

/** No badge unless exactly one row is the open checkout: another checkout's PR must never show. */
export function checkoutBadges(model: SidebarModel | null | undefined, checkout: CheckoutRef): CheckoutBadges {
  if (!model || !checkout.workspaceId) return NONE;
  const matches: SidebarWorktreeNode[] = model.projects
    .flatMap((project) => project.worktrees)
    .filter((node) => {
      if (node.workspaceId !== checkout.workspaceId || node.worktreeSlug !== checkout.worktreeSlug) return false;
      if (checkout.worktreeSlug !== null) return true;
      return checkout.worktreePath ? node.path === checkout.worktreePath : node.root === true;
    });
  const [node] = matches;
  if (!node || matches.length > 1) return NONE;
  const pr = node.pullRequest;
  return {
    headerBranch: node.branch ?? null,
    headerPr: pr ? { number: pr.prNumber, label: `#${pr.prNumber}`, url: pr.url, state: pr.state } : null,
  };
}
