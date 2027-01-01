// The menus and swipes of a worktree, a session and a project.
import { strings } from "../../strings";
import type { IconName, MenuAction, SwipeAction } from "../../ui";
import type { Section } from "./fleet";
import { buildWorktreeRowActions, type LaneAction, laneActionForRowActionId, type ProjectNode, type RowActionId, type SessionEntry } from "./shared";
import type { Place } from "./target";
import type { WorktreeActions } from "./useWorktreeActions";

const isSsh = (workspaceId: string) => workspaceId.startsWith("ssh:");
const isPutAway = ({ node: { lifecycle } }: Place) => lifecycle === "settled" || lifecycle === "snoozed" || lifecycle === "archived";
const canMove = ({ section, node, locked }: Place) => !locked && node.lifecycle !== null && section.capabilities.includes("worktreeLaneActionsV1");

export function canDelete({ section, node, locked }: Place): boolean {
  if (locked || !node.worktreeSlug || node.worktreeSlug === "main") return false;
  return !isSsh(node.workspaceId) || section.capabilities.includes("sshWorktreeDeleteV1");
}

function activateLabel({ node: { lifecycle } }: Place): string {
  const { menu } = strings.worktrees;
  if (lifecycle === "snoozed") return menu.wake;
  return lifecycle === "archived" ? menu.unarchive : menu.unsettle;
}

/** The entries are those of the other apps; the words and signs are this app's. */
function faceOf(id: RowActionId, place: Place): { readonly label: string; readonly icon: IconName } {
  const { menu, allSessions } = strings.worktrees;
  switch (id) {
    case "open": return { label: allSessions, icon: "sessions" };
    case "reveal":
    case "copy-path": return { label: menu.copyPath, icon: "copy" };
    case "copy-branch": return { label: menu.copyBranch, icon: "branch" };
    case "reset-agent-state": return { label: menu.reset, icon: "refresh" };
    case "lane-pin-toggle": return { label: place.node.lifecycle === "pinned" ? menu.unpin : menu.pin, icon: "pin" };
    case "lane-activate": return { label: activateLabel(place), icon: "unarchive" };
    case "lane-settle": return { label: menu.settle, icon: "check" };
    case "lane-snooze": return { label: menu.snooze, icon: "snooze" };
    case "lane-archive": return { label: menu.archive, icon: "archive" };
    case "delete": return { label: menu.remove, icon: "delete" };
  }
}

function run(id: RowActionId, place: Place, actions: WorktreeActions): void {
  const lane = laneActionForRowActionId(id, place.node.lifecycle);
  if (lane) return actions.lane(place, lane);
  if (id === "copy-path") actions.copyPath(place.node.path);
  if (id === "copy-branch" && place.node.branch) actions.copyBranch(place.node.branch);
  if (id === "reset-agent-state") void actions.reset(place);
  if (id === "delete") actions.remove(place);
}

export function placeMenu(place: Place, actions: WorktreeActions): MenuAction[] {
  const { section, node, sessions, locked } = place;
  const say = strings.worktrees;
  const entries = buildWorktreeRowActions({
    isRemote: true, isPaired: false, isDisabled: locked, hasBranch: Boolean(node.branch), includeReveal: false, omitDeleteWhenDisabled: true,
    canResetAgentState: !locked && sessions.length > 0 && section.capabilities.includes("agentStateResetV1"),
    canLaneAction: canMove(place), laneState: node.lifecycle, canDelete: canDelete(place), deleteLabel: say.menu.remove,
  });
  const { pullRequest } = node;
  return [
    ...(locked ? [] : [
      { label: say.project.chat, icon: "chat", onSelect: () => void actions.start(place, actions.agent()) } as const,
      { label: strings.sessions.newTerminal, icon: "terminal", onSelect: () => void actions.start(place, null) } as const,
      { label: say.allSessions, icon: "sessions", onSelect: () => actions.sessions(place) } as const,
    ]),
    ...(pullRequest ? [{ label: say.openPullRequest(pullRequest.prNumber), icon: "link", onSelect: () => actions.openPullRequest(pullRequest.url) } as const] : []),
    ...entries.map(({ id, enabled, destructive }): MenuAction => ({ ...faceOf(id, place), disabled: !enabled, destructive, onSelect: () => run(id, place, actions) })),
  ];
}

export const sessionMenu = (place: Place, session: SessionEntry, title: string, actions: WorktreeActions): MenuAction[] => [
  ...placeMenu(place, actions),
  ...(place.locked ? [] : [{ label: strings.sessions.close, icon: "close", destructive: true, onSelect: () => actions.close(place, session, title) } as const]),
];

/** At the leading edge: where the worktree belongs in the list. */
export function laneSwipes(place: Place, actions: WorktreeActions): SwipeAction[] {
  if (!canMove(place)) return [];
  const { menu } = strings.worktrees;
  const to = (label: string, icon: IconName, action: LaneAction): SwipeAction => ({ label, icon, onPress: () => actions.lane(place, action) });
  if (isPutAway(place)) return [to(activateLabel(place), "unarchive", "activate")];
  return [place.node.lifecycle === "pinned" ? to(menu.unpin, "pin", "activate") : to(menu.pin, "pin", "pin"), to(menu.settle, "check", "settle")];
}

/** At the trailing edge: what takes the row away. */
export const archiveSwipe = (place: Place, actions: WorktreeActions): SwipeAction[] =>
  canMove(place) && place.node.lifecycle !== "archived" ? [{ label: strings.worktrees.menu.archive, icon: "archive", onPress: () => actions.lane(place, "archive") }] : [];

export const closeSwipe = (place: Place, session: SessionEntry, title: string, actions: WorktreeActions): SwipeAction[] =>
  place.locked ? [] : [{ label: strings.sessions.closeShort, icon: "close", destructive: true, onPress: () => actions.close(place, session, title) }];

const isLocal = (project: ProjectNode) => !isSsh(project.primaryWorkspaceId);

export function projectMenu(section: Section, project: ProjectNode, main: Place | null, actions: WorktreeActions): MenuAction[] {
  const say = strings.worktrees.project;
  const usable = section.state !== "away";
  return [
    ...(usable && main ? [{ label: say.chat, icon: "chat", onSelect: () => void actions.start(main, actions.agent()) } as const] : []),
    ...(usable ? [{ label: say.add, icon: "add", onSelect: () => actions.addWorktree(section.key, project.groupId) } as const] : []),
    ...(main ? [{ label: say.copyPath, icon: "copy", onSelect: () => actions.copyPath(main.node.path) } as const] : []),
    ...(usable && isLocal(project) ? [{ label: say.remove, icon: "delete", destructive: true, onSelect: () => actions.removeProject(section.key, section.name, { label: project.label, workspaceId: project.primaryWorkspaceId }) } as const] : []),
  ];
}
