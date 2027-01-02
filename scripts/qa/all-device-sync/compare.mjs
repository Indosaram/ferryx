// What every client must show for one owner document, and where a client differs from it.
// Pure functions: run.mjs feeds them what it read from the owner's daemon and from each window.
import path from 'node:path';

import { forbiddenProductionRoots, isPathInside, IsolationError } from '../browser-vault-everywhere/cluster.mjs';

/** Refuses a directory of the run that is, holds or lies under a directory the installed app uses. */
export function assertOwnDirectory(name, directory, options) {
  const resolved = path.resolve(directory);
  const home = path.resolve(options?.home ?? process.env.HOME ?? '/');
  for (const root of forbiddenProductionRoots(options)) {
    const taken = root === home ? resolved === home : isPathInside(resolved, root);
    if (taken || isPathInside(root, resolved)) {
      throw new IsolationError(`${name}=${resolved} collides with the default directory ${root}`);
    }
  }
  return resolved;
}

export function leavesOf(tree) {
  if (!tree) return [];
  return tree.type === 'leaf' ? [tree] : [...leavesOf(tree.first), ...leavesOf(tree.second)];
}

/** A name without the number a list gives a repeated one: each list counts its own rows. */
const unnumbered = (label) => (label ?? '').replace(/ \(\d+\)$/, '').trim();

/** What a list calls a terminal nobody named, where that is not the automatic name of its tab. */
function otherTitle(tab, row) {
  return tab.kind === 'terminal' && !tab.givenName && unnumbered(row.label) !== tab.label
    ? `document ${JSON.stringify(tab.label)}, shown ${JSON.stringify(row.label)}` : null;
}

/** One row per tab of the owner's document, in its order. */
export function documentTabs(layout) {
  return (layout?.tabs ?? []).map((tab) => ({
    id: tab.id,
    kind: tab.kind,
    label: unnumbered(tab.label) || 'Terminal',
    givenName: tab.customLabel || null,
    pinned: tab.pinned === true,
    sessions: leavesOf(tab.paneTree).map((leaf) => leaf.backendSessionId).filter(Boolean),
    urls: leavesOf(tab.paneTree).map((leaf) => leaf.url).filter(Boolean),
  }));
}

/**
 * A desktop shows every tab, in order, under the name a person gave it, and a terminal without one
 * under its automatic name; the strip on screen also marks the pinned ones.
 */
export function desktopDifferences(expected, shown) {
  const differences = [];
  const wanted = expected.map((tab) => tab.id);
  const seen = shown.map((tab) => tab.id);
  if (JSON.stringify(wanted) !== JSON.stringify(seen)) {
    differences.push(`tabs: document ${JSON.stringify(wanted)}, shown ${JSON.stringify(seen)}`);
  }
  for (const tab of expected) {
    const row = shown.find((candidate) => candidate.id === tab.id);
    if (row && tab.givenName && row.label !== tab.givenName) {
      differences.push(`name of ${tab.id}: document ${JSON.stringify(tab.givenName)}, shown ${JSON.stringify(row.label)}`);
    }
    const title = row && otherTitle(tab, row);
    if (title) differences.push(`title of ${tab.id}: ${title}`);
    if (row && row.pinned !== undefined && row.pinned !== tab.pinned) {
      differences.push(`pin of ${tab.id}: document ${tab.pinned}, shown ${row.pinned}`);
    }
  }
  return differences;
}

/**
 * The prompt a terminal ends with while nothing runs, whole: every row it wraps over, back to a blank
 * row or to the word the content comparison printed.
 */
export function lastPromptLine(text) {
  const rows = text.split('\n').map((row) => row.trimEnd());
  const last = rows.findLastIndex((row) => row !== '');
  const above = rows.slice(0, last + 1).findLastIndex((row) => row === '' || /^shown-\d+-everywhere$/.test(row));
  return rows.slice(above + 1, last + 1).join('');
}

/**
 * A phone shows one row per terminal pane, in document order, and numbers the rows of one name from
 * the second on; it lists no browser tabs.
 */
export function phoneDifferences(expected, shown) {
  const differences = [];
  const named = new Map();
  const wanted = expected.flatMap((tab) => tab.sessions.map((sessionId) => {
    const count = (named.get(tab.givenName) ?? 0) + 1;
    named.set(tab.givenName, count);
    return { sessionId, tab, givenName: tab.givenName && count > 1 ? `${tab.givenName} (${count})` : tab.givenName };
  }));
  const wantedIds = wanted.map((row) => row.sessionId);
  const seen = shown.map((row) => row.sessionId);
  if (JSON.stringify(wantedIds) !== JSON.stringify(seen)) {
    differences.push(`sessions: document ${JSON.stringify(wantedIds)}, shown ${JSON.stringify(seen)}`);
  }
  for (const { sessionId, tab, givenName } of wanted) {
    const row = shown.find((candidate) => candidate.sessionId === sessionId);
    if (row && givenName && row.label !== givenName) {
      differences.push(`name of ${sessionId}: document ${JSON.stringify(givenName)}, shown ${JSON.stringify(row.label)}`);
    }
    const title = row && otherTitle(tab, row);
    if (title) differences.push(`title of ${sessionId}: ${title}`);
  }
  return differences;
}

/**
 * What is gone without anyone closing it: `seen` collects every tab and session the documents ever
 * held, `closed` names those the run closed, `running` the owner's sessions.
 */
export function lostWork(seen, closed, documents, running) {
  const rows = documents.flatMap(documentTabs);
  const now = { tab: new Set(rows.map((row) => row.id)), session: new Set(rows.flatMap((row) => row.sessions)) };
  const lost = [];
  for (const [kind, ids] of Object.entries(now)) {
    for (const id of seen[kind]) if (!ids.has(id) && !closed.has(id)) lost.push(`${kind} ${id} is in no document any more`);
    for (const id of ids) seen[kind].add(id);
  }
  for (const id of now.session) if (!running.includes(id) && !closed.has(id)) lost.push(`session ${id} does not run any more`);
  return lost;
}

/** Sessions that more than one leaf of the owner's documents shows. */
export function sessionsWithSeveralLeaves(documents) {
  const count = new Map();
  for (const layout of documents) {
    for (const tab of documentTabs(layout)) {
      for (const session of tab.sessions) count.set(session, (count.get(session) ?? 0) + 1);
    }
  }
  return [...count].filter(([, leaves]) => leaves > 1).map(([session]) => session);
}
