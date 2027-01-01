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

/** One row per tab of the owner's document, in its order. */
export function documentTabs(layout) {
  return (layout?.tabs ?? []).map((tab) => ({
    id: tab.id,
    kind: tab.kind,
    label: tab.label,
    givenName: tab.customLabel || null,
    sessions: leavesOf(tab.paneTree).map((leaf) => leaf.backendSessionId).filter(Boolean),
    urls: leavesOf(tab.paneTree).map((leaf) => leaf.url).filter(Boolean),
  }));
}

/** A desktop shows every tab, in order, under the name a person gave it. */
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
  }
  return differences;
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
    return { sessionId, givenName: tab.givenName && count > 1 ? `${tab.givenName} (${count})` : tab.givenName };
  }));
  const wantedIds = wanted.map((row) => row.sessionId);
  const seen = shown.map((row) => row.sessionId);
  if (JSON.stringify(wantedIds) !== JSON.stringify(seen)) {
    differences.push(`sessions: document ${JSON.stringify(wantedIds)}, shown ${JSON.stringify(seen)}`);
  }
  for (const { sessionId, givenName } of wanted) {
    const row = shown.find((candidate) => candidate.sessionId === sessionId);
    if (row && givenName && row.label !== givenName) {
      differences.push(`name of ${sessionId}: document ${JSON.stringify(givenName)}, shown ${JSON.stringify(row.label)}`);
    }
  }
  return differences;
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
