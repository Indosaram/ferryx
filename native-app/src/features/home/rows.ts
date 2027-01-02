// The worktrees of all computers as the lines of one list.
import type { Section } from "../worktrees/fleet";
import { filterSidebarModel, isAgentSession, phoneProjectLabel, type ProjectNode, type RowLive, type SessionEntry, sessionLabels, type WorktreeModel, type WorktreeNode } from "../worktrees/shared";
import { placesOf } from "../worktrees/places";
import { type Place, placeKey } from "../worktrees/target";
import { collapsedKey, type HomeView, type Order, type Shown } from "./view";

export type HomeRow =
  | { readonly kind: "computer"; readonly key: string; readonly section: Section }
  /** The list is the last one that was read. */
  | { readonly kind: "stale"; readonly key: string; readonly section: Section }
  | { readonly kind: "project"; readonly key: string; readonly section: Section; readonly project: ProjectNode; readonly name: string; readonly host: string | null; readonly collapsed: boolean; readonly count: number }
  | { readonly kind: "empty"; readonly key: string; readonly hint: string | null }
  | { readonly kind: "session"; readonly key: string; readonly place: Place; readonly session: SessionEntry; readonly title: string; readonly first: boolean }
  /** A worktree without agents; a press opens its terminal. */
  | { readonly kind: "worktree"; readonly key: string; readonly place: Place }
  /** Below a worktree: its terminals and its pull request. */
  | { readonly kind: "unsynced"; readonly key: string }
  | { readonly kind: "more"; readonly key: string; readonly place: Place; readonly terminals: number }
  | { readonly kind: "away"; readonly key: string; readonly count: number; readonly open: boolean };

const AWAY = ["settled", "snoozed", "archived"];
const isPutAway = ({ lifecycle }: WorktreeNode) => lifecycle !== null && AWAY.includes(lifecycle);
const NEEDS_YOU: readonly RowLive["slot"][] = ["waiting", "failed", "unread"];

const needsYou = ({ live, sessions }: Place) => NEEDS_YOU.includes(live.slot) || sessions.some(({ activityState }) => activityState === "waiting");

const ORDER: Readonly<Record<Order, (a: Place, b: Place) => number>> = {
  // A pin shows at once, before the computer has sent its new order.
  saved: (a, b) => Number(b.node.lifecycle === "pinned") - Number(a.node.lifecycle === "pinned"),
  waiting: (a, b) => Number(needsYou(b)) - Number(needsYou(a)),
  name: (a, b) => a.label.localeCompare(b.label, undefined, { numeric: true }),
};

function shownProjects(model: WorktreeModel, show: Shown, query: string) {
  if (show !== "putAway") return filterSidebarModel(model, query);
  const projects = model.projects.map((project) => ({ ...project, worktrees: project.worktrees.filter(isPutAway) })).filter(({ worktrees }) => worktrees.length > 0);
  if (query.trim() !== "") return filterSidebarModel({ ...model, projects }, query);
  return projects.map((group) => ({ group, rows: group.worktrees, forceExpanded: true }));
}

function rowsOfPlace(place: Place): HomeRow[] {
  const agents = place.sessions.filter(isAgentSession);
  const key = placeKey(place);
  const terminals = place.sessions.length - agents.length;
  const more: HomeRow[] = (agents.length > 0 && terminals > 0) || place.node.pullRequest ? [{ kind: "more", key: `${key}#more`, place, terminals }] : [];
  if (agents.length === 0) return [{ kind: "worktree", key, place }, ...more];
  const titles = sessionLabels(agents, place.label);
  return [
    ...agents.map((session, index): HomeRow => ({ kind: "session", key: `${key}#${session.sessionId}`, place, session, title: titles[index] ?? place.label, first: index === 0 })),
    ...more,
  ];
}

/** The projects of a computer as the filters leave them. */
function projectsOf(section: Section, show: Shown, query: string): { readonly project: ProjectNode; readonly places: readonly Place[] }[] {
  if (!section.model) return [];
  const places = placesOf(section);
  return shownProjects(section.model, show, query).flatMap(({ group, rows }) => {
    const all = rows.map(({ key }) => places.get(key)).filter((place) => place !== undefined);
    const wanted = show === "waiting" ? all.filter(needsYou) : all;
    return show === "waiting" && wanted.length === 0 ? [] : [{ project: group, places: wanted }];
  });
}

const cache = new WeakMap<Section, { readonly view: string; readonly rows: readonly HomeRow[] }>();

function rowsOfSection(section: Section, view: HomeView, query: string): readonly HomeRow[] {
  const asked = JSON.stringify([view.show, view.order, view.collapsed, query]);
  const known = cache.get(section);
  if (known?.view === asked) return known.rows;
  const rows = projectsOf(section, view.show, query).flatMap(({ project, places }): HomeRow[] => {
    const key = collapsedKey(section.key, project.groupId);
    const collapsed = query.trim() === "" && view.collapsed.includes(key);
    const { name, host } = phoneProjectLabel(project);
    const header: HomeRow = { kind: "project", key, section, project, name, host: host ?? project.hostLabel, collapsed, count: places.length };
    if (collapsed) return [header];
    if (places.length === 0) return [header, { kind: "empty", key: `${key}#empty`, hint: project.worktreesEmptyHint }];
    return [header, ...[...places].sort(ORDER[view.order]).flatMap(rowsOfPlace)];
  });
  cache.set(section, { view: asked, rows });
  return rows;
}

export function homeRows(sections: readonly Section[], view: HomeView, { query = "", awayOpen = null }: { readonly query?: string; /** Null until the person opened or closed it. */ readonly awayOpen?: boolean | null } = {}): HomeRow[] {
  const chosen = sections.filter(({ key }) => view.computer === null || view.computer === key);
  // A computer that the person chose is not hidden in the group of those that are away.
  const isAway = (section: Section) => section.state === "away" && view.computer === null;
  const here = chosen.filter((section) => !isAway(section)).map((section) => ({ section, rows: rowsOfSection(section, view, query) })).filter(({ section, rows }) => rows.length > 0 || section.state === "failed" || section.state === "away");
  const away = chosen.filter(isAway);
  const named = here.length > 1 || (here.length === 1 && away.length > 0);
  const found = query.trim() === "" ? away : away.filter((section) => rowsOfSection(section, view, query).length > 0);
  // When every computer is away, the last known lists are what there is to see.
  const onlyLast = away.length === chosen.length && away.some((section) => rowsOfSection(section, view, query).length > 0);
  const open = (awayOpen ?? onlyLast) || (query.trim() !== "" && found.length > 0);
  return [
    ...here.flatMap(({ section, rows }): HomeRow[] => [
      ...(named ? [{ kind: "computer", key: `computer:${section.key}`, section } as const] : []),
      ...(section.state === "failed" || section.state === "away" ? [{ kind: "stale", key: `stale:${section.key}`, section } as const] : []),
      ...rows,
      ...(section.model?.source === "inventory" && rows.length > 0 && query.trim() === "" ? [{ kind: "unsynced", key: `unsynced:${section.key}` } as const] : []),
    ]),
    ...(found.length > 0 ? [{ kind: "away", key: "away", count: found.length, open } as const] : []),
    ...(open ? found.flatMap((section): HomeRow[] => [{ kind: "stale", key: `stale:${section.key}`, section }, ...rowsOfSection(section, view, query)]) : []),
  ];
}
