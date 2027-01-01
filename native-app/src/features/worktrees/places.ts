// The worktrees of a computer, each with its sessions.
import type { Section } from "./fleet";
import { assignSessionsToWorktrees, isListedPane, phoneWorktreeLabel, remoteSidebarSignals, type RowLive, type SessionEntry, sessionLabels, sidebarLiveState } from "./shared";
import type { Place, SessionTarget } from "./target";

const IDLE: RowLive = { active: false, slot: null, supervisorTyping: false };
const RANK: Readonly<Record<string, number>> = { waiting: 0, working: 1 };
const rankOf = (session: SessionEntry) => RANK[session.activityState ?? ""] ?? 2;

/** Agents that wait come first, then those that work. */
export const byNeed = (sessions: readonly SessionEntry[]): SessionEntry[] => [...sessions].sort((a, b) => rankOf(a) - rankOf(b));

const placesOfSection = new WeakMap<Section, ReadonlyMap<string, Place>>();

/** Every worktree of a computer by its key, with its sessions. */
export function placesOf(section: Section): ReadonlyMap<string, Place> {
  const known = placesOfSection.get(section);
  if (known) return known;
  const places = new Map<string, Place>();
  const { model } = section;
  if (model) {
    const live = sidebarLiveState(model, remoteSidebarSignals(model, section.sessions, null), "");
    const owned = assignSessionsToWorktrees(section.sessions?.entries.filter(isListedPane), model.projects.flatMap(({ worktrees }) => worktrees));
    for (const project of model.projects) {
      for (const node of project.worktrees) {
        places.set(node.key, {
          section, project, node, label: phoneWorktreeLabel(node), live: live.rows[node.key] ?? IDLE,
          sessions: byNeed(owned.get(node.key) ?? []), locked: section.state === "away" || node.stale,
        });
      }
    }
  }
  placesOfSection.set(section, places);
  return places;
}

export const placeOf = (section: Section | undefined, worktree: string | null): Place | null => (section && worktree !== null ? (placesOf(section).get(worktree) ?? null) : null);

export type Found = { readonly place: Place; readonly session: SessionEntry };

/** The running session that `target` names, or the one that the computer runs in its place now. */
export function findSession(section: Section | undefined, { sessionId, daemonEpoch }: Pick<SessionTarget, "sessionId" | "daemonEpoch">): Found | null {
  if (!section) return null;
  let successor: Found | null = null;
  for (const place of placesOf(section).values()) {
    for (const session of place.sessions) {
      if (session.sessionId === sessionId && (daemonEpoch === null || session.daemonEpoch === null || session.daemonEpoch === daemonEpoch)) return { place, session };
      if (session.replacedIds?.includes(sessionId) || session.continuity?.recoveredFrom === sessionId) successor = { place, session };
    }
  }
  return successor;
}

/** The name of every session of a worktree, told apart where two are the same. */
export const titlesOf = ({ sessions, label }: Place): ReadonlyMap<string, string> => {
  const titles = sessionLabels(sessions, label);
  return new Map(sessions.map(({ sessionId }, index) => [sessionId, titles[index] ?? label]));
};
