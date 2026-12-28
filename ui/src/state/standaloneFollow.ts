import type { SharedLayout, SharedTab, SharedTabContent } from "./layoutSync";

/**
 * A page that moves on its own this soon after following the document is redirecting. The move
 * stays in this window: publishing it would send two windows that redirect differently (one
 * signed in, one not) back and forth forever.
 */
export const FOLLOW_REDIRECT_WINDOW_MS = 5_000;

type Followed = { value: string; until: number; redirected?: string };

/**
 * Keeps standalone tabs converged with the shared document. A window follows a tab's content only
 * when it differs from what the document was last known to hold, so an unrelated edit never
 * restores an old URL and a window's own unpublished navigation is not undone.
 */
export function createStandaloneFollow(now: () => number = Date.now) {
  const known = new Map<string, SharedTabContent>();
  const followed = new Map<string, Followed>();
  const same = (a: SharedTabContent | undefined, b: SharedTabContent) =>
    a !== undefined && a.paneKind === b.paneKind && a.url === b.url
    && a.fileRelPath === b.fileRelPath && a.hostId === b.hostId && a.dagRunId === b.dagRunId;

  return {
    /** What this window publishes for its tabs. */
    outgoing(tabs: SharedTab[]): SharedTab[] {
      return tabs.map((tab) => {
        if (tab.paneTree) return tab;
        const last = known.get(tab.id);
        // A value the document cannot carry (`file:`, too long) leaves the last one in place.
        if (!tab.content) return last && last.paneKind === tab.kind ? { ...tab, content: last } : tab;
        const follow = followed.get(tab.id);
        const url = tab.content.url;
        if (!follow || !url || url === follow.value) return tab;
        if (now() < follow.until) follow.redirected = url;
        if (url !== follow.redirected) {
          followed.delete(tab.id);
          return tab;
        }
        return { ...tab, content: { ...tab.content, url: follow.value } };
      });
    },

    /** The tabs whose content this window takes from `doc`; `local` is what it shows now. */
    incoming(doc: SharedLayout, local: readonly SharedTab[]): Set<string> {
      const shown = new Map(local.map((tab) => [tab.id, tab]));
      const changed = new Set<string>();
      for (const tab of doc.tabs) {
        if (tab.paneTree || !tab.content) continue;
        const current = shown.get(tab.id);
        if (current && !same(known.get(tab.id), tab.content) && !same(current.content, tab.content)) {
          changed.add(tab.id);
          if (tab.content.url) {
            followed.set(tab.id, { value: tab.content.url, until: now() + FOLLOW_REDIRECT_WINDOW_MS });
          }
        }
        known.set(tab.id, tab.content);
      }
      return changed;
    },

    /** The document accepted this window's publish. */
    published(doc: SharedLayout): void {
      for (const tab of doc.tabs) {
        if (!tab.paneTree && tab.content) known.set(tab.id, tab.content);
      }
    },
  };
}
