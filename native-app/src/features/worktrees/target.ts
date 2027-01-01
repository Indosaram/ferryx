import type { Computer } from "./computer";
import type { Section } from "./fleet";
import type { SessionRef } from "./sessionActions";
import type { ProjectNode, RowLive, SessionEntry, WorktreeNode } from "./shared";

/** One worktree, or a plain folder, of a computer. */
export type Place = {
  readonly section: Section;
  readonly project: ProjectNode;
  readonly node: WorktreeNode;
  readonly label: string;
  readonly live: RowLive;
  readonly sessions: readonly SessionEntry[];
  /** It can be read but not used: its computer is away, or the worktree is out of date. */
  readonly locked: boolean;
};

/** A session as the navigation names it. Only text, so that it survives in the navigation state. */
export type SessionTarget = SessionRef & {
  /** `Machine.key` of its computer. */
  readonly machine: string;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  /** `WorktreeNode.key`; null when the worktree is not known yet. */
  readonly worktree: string | null;
  readonly title: string;
};

export const placeKey = ({ section, node }: Place): string => `${section.key}/${node.key}`;

export const targetOf = ({ section, node, label }: Place, { sessionId, daemonEpoch }: SessionRef, title = label): SessionTarget => ({
  machine: section.key, workspaceId: node.workspaceId, worktreeSlug: node.worktreeSlug, worktree: node.key, sessionId, daemonEpoch, title,
});

/** What the computer itself was asked through, or null while it is not connected. */
export type ComputerOf = (key: string) => Computer | null;
