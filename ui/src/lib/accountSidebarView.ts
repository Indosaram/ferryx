import { useSyncExternalStore } from "react";

import type { AccountSidebarDocument } from "../remote/accountSession";
import type { AccountSidebarIntent, AccountSidebarSync } from "./accountSidebarSync";
import type { RegisteredProject } from "./tauri";

/**
 * The account sidebar document as this window's sidebar settings follow it. `useAccountProjects`
 * sets it while the document is the project list; it is null otherwise (signed out, an account
 * server without the route, before the first import), and every sidebar setting stays local.
 */
export interface AccountSidebarView {
  readonly accountId: string;
  /** The account's store; its document includes the pending intents, so an edit shows at once. */
  readonly sync: Pick<AccountSidebarSync, "subscribe" | "getSnapshot">;
  /** The document key of a shown project; null for one that stays local. */
  keyOf(project: RegisteredProject): string | null;
  apply(intent: AccountSidebarIntent): boolean;
}

let current: AccountSidebarView | null = null;
const listeners = new Set<() => void>();

function notify() {
  for (const listener of [...listeners]) listener();
}

export function setAccountSidebarView(view: AccountSidebarView | null): void {
  if (current === view) return;
  current = view;
  notify();
}

/** Clears the view only while it is still `view`, so a newer one stays. */
export function releaseAccountSidebarView(view: AccountSidebarView): void {
  if (current === view) setAccountSidebarView(null);
}

export function getAccountSidebarView(): AccountSidebarView | null {
  return current;
}

export function subscribeAccountSidebarView(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

const noSubscription = () => () => undefined;
const noDocument = () => null;

/** The view and its document; both null while the sidebar settings are local. */
export function useAccountSidebarDocument(): { view: AccountSidebarView | null; document: AccountSidebarDocument | null } {
  const view = useSyncExternalStore(subscribeAccountSidebarView, getAccountSidebarView, getAccountSidebarView);
  const read = view ? () => view.sync.getSnapshot().document : noDocument;
  const document = useSyncExternalStore(view ? view.sync.subscribe : noSubscription, read, read);
  return { view, document: view ? document : null };
}
