import { useEffect, useMemo, useSyncExternalStore } from "react";

import { getAccountSidebarView, useAccountSidebarDocument, type AccountSidebarView } from "../../lib/accountSidebarView";
import type { ProjectGroup } from "../../lib/projectGrouping";
import {
  parseCollapseOverrides,
  persistCollapseOverrides,
  readCollapseOverrides,
  subscribeSidebarPersistence,
} from "../../lib/sidebarPersistence";
import { effectiveCollapsedGroupIds, pruneCollapseOverrides, type AccountCollapse } from "./sidebarRows";

function subscribeOverrides(listener: () => void): () => void {
  const unsubscribe = subscribeSidebarPersistence(listener);
  window.addEventListener("storage", listener);
  return () => {
    unsubscribe();
    window.removeEventListener("storage", listener);
  };
}

/**
 * The account's collapse state as it is now, not as the last render saw it: an effect in the
 * commit that makes the document the source already writes the account's overrides.
 */
export function liveAccountCollapse(): { view: AccountSidebarView; account: AccountCollapse } | null {
  const view = getAccountSidebarView();
  const document = view?.sync.getSnapshot().document;
  return view && document ? { view, account: { collapsedKeys: document.collapsedKeys, keyOf: view.keyOf } } : null;
}

/**
 * The collapsed groups while the account sidebar document is the source, null otherwise: the
 * document's state overlaid with this desktop's own changes. The Sidebar shows this set and the
 * desktop publisher sends it, so a remote client follows the account too.
 */
export function useAccountCollapse(groups: readonly ProjectGroup[]) {
  const { view, document } = useAccountSidebarDocument();
  const accountId = view?.accountId ?? null;
  const raw = useSyncExternalStore(subscribeOverrides, () => (accountId ? readCollapseOverrides(accountId) : null));
  const overrides = useMemo(() => parseCollapseOverrides(raw), [raw]);
  const account = useMemo<AccountCollapse | null>(
    () => (view && document ? { collapsedKeys: document.collapsedKeys, keyOf: view.keyOf } : null),
    [document, view],
  );
  const collapsed = useMemo(
    () => (account ? effectiveCollapsedGroupIds(groups, account, overrides) : null),
    [account, groups, overrides],
  );
  // A change from any machine replaces this desktop's own change to that group.
  useEffect(() => {
    if (!account || !accountId) return;
    const pruned = pruneCollapseOverrides(groups, account, overrides);
    if (pruned !== overrides) persistCollapseOverrides(accountId, pruned);
  }, [account, accountId, groups, overrides]);
  return { view, account, collapsed };
}
