// Bridge between a worktree split pane, the global browser store, the Activity modes and the
// CLI/agent adoption path.
//
// Two rules this module exists to keep true, and the reason it is a plain testable module
// instead of inline App effect code:
//
//  1. A worktree split pane only *references* a browser. `splitAttachments[browserId]` is the
//     reference; the tab itself lives in the global store. Detaching the reference (the pane's
//     `x`, or deleting the worktree) must therefore never destroy the session - the same live
//     tab reappears fullscreen in Browser mode with its scroll and cookies intact.
//  2. A native browser session the CLI or an agent created is adopted into the *global* store,
//     never into one worktree's layout. That makes adoption work in every Activity mode and
//     keeps the CLI ack (`reportBrowserAdoption`) inside its 3s window: adoption here is pure
//     store work with no backend round-trip.
//
// Everything below is a pure function over the store; `App.tsx` supplies the side effects
// (`closeBrowser`, toasts, tab activation) so they stay mockable and order-explicit.

import type { BrowserSessionCreatedPayload } from "./browserTauri";
import { worktreeIdentity, type BrowserPaneContent, type BrowserTab, type LayoutState, type Worktree } from "./types";
import type {
  BrowserStore,
  BrowserStoreTab,
  BrowserSplitAttachment,
} from "../state/browserStore";

/** The Activity Bar modes, as a value type so the bridge never imports React state. */
export type BridgeActivityMode = "supervisor" | "worktrees" | "browser" | "remoteDesktop";

/** Why an adoption was refused; the CLI receives the first two verbatim. */
export type BrowserAdoptionRefusal = "remote-host-active" | "adopt-failed";

export type BrowserAdoptionOutcome =
  | { readonly adopted: true; readonly browserId: string; readonly tab: BrowserStoreTab }
  | { readonly adopted: false; readonly reason: BrowserAdoptionRefusal };

export type OpenBrowserInWorktreeSplitInput = {
  readonly browserId: string;
  readonly url?: string;
  readonly title?: string | null;
  readonly workspaceId: string;
  /** Absent for a layout that has no worktree: the tab is listed without a worktree tag. */
  readonly worktreePath?: string;
  readonly worktreeLabel?: string;
  /** The layout tab that owns the split the leaf lives in. */
  readonly tabId: string;
  readonly leafId: string;
  /** A CLI/agent-spawned session keeps the agent badge in Maho. */
  readonly agentControlled?: boolean;
  readonly spaceId?: string;
  readonly profileId?: string;
  readonly engine?: BrowserTab["engine"];
};

/** The store a bridge call works on; defaults to the global singleton at the call site. */
export type BridgeStore = Pick<
  BrowserStore,
  "getState" | "upsertTab" | "attachSplit" | "detachSplit" | "detachAllForWorkspace" | "closeTab" | "setSuspended" | "touch"
>;

/**
 * Registers (or updates) the tab in the global store with a `worktreeTag`, then records the
 * split attachment. The upsert comes first so `attachSplit` never fails with `unknown-tab`.
 */
export function openBrowserInWorktreeSplit(
  input: OpenBrowserInWorktreeSplitInput,
  store: BridgeStore,
): { readonly ok: true; readonly tab: BrowserStoreTab; readonly attachment: BrowserSplitAttachment }
  | { readonly ok: false; readonly error: string } {
  const upsert = store.upsertTab({
    browserId: input.browserId,
    spaceId: input.spaceId,
    url: input.url,
    title: input.title ?? undefined,
    ...(input.worktreePath
      ? {
          worktreeTag: {
            workspaceId: input.workspaceId,
            worktreePath: input.worktreePath,
            ...(input.worktreeLabel ? { label: input.worktreeLabel } : {}),
          },
        }
      : {}),
    ...(input.agentControlled === undefined ? {} : { agentControlled: input.agentControlled }),
    ...(input.profileId ? { profileId: input.profileId } : {}),
    ...(input.engine ? { engine: input.engine } : {}),
  });
  if (!upsert.ok) return { ok: false, error: upsert.error };

  const attached = store.attachSplit(input.browserId, {
    workspaceId: input.workspaceId,
    tabId: input.tabId,
    leafId: input.leafId,
  });
  if (!attached.ok) return { ok: false, error: attached.error };
  return { ok: true, tab: upsert.value, attachment: attached.value };
}

/**
 * Lists a browser tab the worktree layout just opened in Browser mode. Every path that opens one
 * (empty-state and tab-strip New Browser Tab, chords, links, duplicate, port, popup) goes through
 * the workspace store's `createBrowserTab`, which calls this once the tab is in the layout.
 * The tag names the worktree's managed id, else its explicit owner (an SSH root), else the
 * project the layout belongs to: the project's own checkout has neither of the first two, and a
 * tab opened there used to be dropped here, so it never showed in Browser mode.
 * A standalone browser tab has no pane leaves, so the attachment names the tab itself and
 * `resolveBrowserTabSwitch` and `detachAllForWorkspace` still find it.
 */
export function registerWorktreeBrowserTab(
  input: { readonly tab: BrowserTab; readonly worktree: Worktree | undefined; readonly workspaceId: string },
  store: BridgeStore,
): ReturnType<typeof openBrowserInWorktreeSplit> {
  const { tab, worktree } = input;
  const identity = worktree ? worktreeIdentity(worktree) : null;
  const worktreeLabel = identity?.slug ?? tab.worktreeLabel;
  return openBrowserInWorktreeSplit({
    browserId: tab.browserId,
    url: tab.url,
    title: tab.title ?? null,
    workspaceId: identity?.wsId ?? worktree?.workspaceId ?? input.workspaceId,
    worktreePath: tab.worktreePath ?? worktree?.path,
    ...(worktreeLabel ? { worktreeLabel } : {}),
    tabId: tab.id,
    leafId: "root",
    profileId: tab.profileId,
    engine: tab.engine,
  }, store);
}

/**
 * Detach-by-default: the split pane's `x` drops only the attachment. The live tab stays in the
 * global store - no `closeTab`, no backend close. Returns whether an attachment existed.
 */
export function detachBrowserFromWorktreeSplit(browserId: string, store: BridgeStore): boolean {
  return store.detachSplit(browserId);
}

export type CloseBrowserSessionFromSplitResult = {
  readonly detached: boolean;
  readonly closed: boolean;
};

/**
 * The explicit "Close browser session" action: drop the attachment, archive the tab, and let
 * the caller destroy the backend session. This is the only split path allowed to close.
 */
export function closeBrowserSessionFromSplit(
  browserId: string,
  closeBackend: (browserId: string) => void | Promise<void>,
  store: BridgeStore,
): CloseBrowserSessionFromSplitResult {
  const detached = store.detachSplit(browserId);
  const closed = store.closeTab(browserId).ok;
  if (closed) void closeBackend(browserId);
  return { detached, closed };
}

/**
 * The host ended a session the person did not close (an agent or the CLI closed it, its page
 * called `window.close()`, or its engine went away). A pinned or favorite row is something the
 * person curated, so it is unloaded the way its own row button unloads it, and comes back on the
 * next click. A Today row leaves the sidebar and is archived as host-closed, never as the
 * person's own close. Returns whether a row was suspended or removed.
 */
export function releaseHostClosedBrowserSession(browserId: string, store: BridgeStore): boolean {
  store.detachSplit(browserId);
  const tab = store.getState().tabs[browserId];
  if (!tab) return false;
  if (tab.section === "pinned" || tab.section === "favorite") return store.setSuspended(browserId, true).ok;
  return store.closeTab(browserId, { reason: "host-closed" }).ok;
}

/**
 * Worktree deletion: only the split references for that workspace go. Tabs survive so the user
 * keeps every page in Browser mode after the worktree is gone.
 */
export function handleWorktreeDeletedForBrowsers(workspaceId: string, store: BridgeStore): number {
  return store.detachAllForWorkspace(workspaceId);
}

/** The browser state an adoption can come from: the CLI payload plus a bare `BrowserState`. */
export type AdoptableBrowserSession = BrowserSessionCreatedPayload["browser"];

function isAgentSpawnedBrowser(browser: AdoptableBrowserSession): boolean {
  // The host marks a session an agent drove; the payload's own optional fields are the only
  // signal available here, so anything explicitly agent-owned counts.
  const tagged = browser as AdoptableBrowserSession & {
    agentControlled?: boolean;
    agentSpawned?: boolean;
    spawnedBy?: string | null;
    agent?: string | null;
  };
  return tagged.agentControlled === true || tagged.agentSpawned === true || Boolean(tagged.spawnedBy);
}

/**
 * `onBrowserSessionCreated`: adopt a CLI/agent-created session into the global store so it shows
 * in Browser mode in every Activity mode, then let the caller ack the CLI.
 *
 * A remote host owns the window's surfaces, so adoption is refused before any store write.
 */
export function adoptCliBrowserSession(
  browser: AdoptableBrowserSession,
  workspaceId: string | null | undefined,
  activeRemoteHost: string | null | undefined,
  store: BridgeStore,
): BrowserAdoptionOutcome {
  if (activeRemoteHost) return { adopted: false, reason: "remote-host-active" };

  const worktreePath = browser.worktreePath ?? undefined;
  const resolvedWorkspaceId = workspaceId ?? browser.workspaceId ?? undefined;
  const upsert = store.upsertTab({
    browserId: browser.browserId,
    url: browser.url,
    title: browser.title ?? undefined,
    // The host session's own profile decides privacy, not the Space that happens to be active.
    profileId: browser.profileId,
    ...(isAgentSpawnedBrowser(browser) ? { agentControlled: true } : {}),
    ...(browser.engine ? { engine: browser.engine } : {}),
    ...(resolvedWorkspaceId && worktreePath
      ? { worktreeTag: { workspaceId: resolvedWorkspaceId, worktreePath } }
      : {}),
  });
  if (!upsert.ok) return { adopted: false, reason: "adopt-failed" };
  return { adopted: true, browserId: browser.browserId, tab: upsert.value };
}

/** Records recent use of an adopted session so Browser mode opens it as the active tab. */
export function focusAdoptedBrowser(browserId: string, store: BridgeStore): boolean {
  return store.touch(browserId).ok;
}

/**
 * Where `browser_tab_switch` landed. `split` carries the layout tab to activate and, when the
 * browser lives in a pane, the leaf to focus; an empty `leafId` is a standalone browser tab.
 */
export type BrowserTabSwitchTarget =
  | { readonly target: "split"; readonly tabId: string; readonly leafId: string; readonly workspaceId: string }
  | { readonly target: "browser-mode"; readonly spaceId: string; readonly browserId: string }
  | { readonly target: "not-found" };

function browserIdOfPane(content: BrowserPaneContent): string {
  return content.browser?.browserId ?? content.browserId ?? "";
}

/**
 * Locates a browserId for `browser_tab_switch`. A mounted worktree split wins (the user is
 * looking at a layout), then any split attachment, then a plain global tab which we surface by
 * switching to Browser mode on its Space.
 */
export function resolveBrowserTabSwitch(
  browserId: string,
  store: BridgeStore,
  layout: LayoutState | null | undefined,
  browserModeOnScreen = false,
): BrowserTabSwitchTarget {
  if (!browserId) return { target: "not-found" };

  // In Browser mode the tab is switched where the person is looking; a worktree layout tab that
  // also shows it is off screen, and activating it would leave Browser mode's active tab as is.
  const storeTab = store.getState().tabs[browserId];
  if (browserModeOnScreen && storeTab) {
    return { target: "browser-mode", spaceId: storeTab.spaceId, browserId: storeTab.browserId };
  }

  if (layout) {
    for (const tab of layout.tabs) {
      if (tab.kind === "browser" && tab.browserId === browserId) {
        return {
          target: "split",
          tabId: tab.id,
          leafId: "",
          workspaceId: store.getState().splitAttachments[browserId]?.workspaceId ?? "",
        };
      }
      const tabLayout = layout.layoutsByTabId?.[tab.id];
      for (const [leafId, content] of Object.entries(tabLayout?.contentsByLeafId ?? {})) {
        if (content.kind === "browser" && browserIdOfPane(content) === browserId) {
          return {
            target: "split",
            tabId: tab.id,
            leafId,
            workspaceId: store.getState().splitAttachments[browserId]?.workspaceId ?? "",
          };
        }
      }
    }
  }

  const attachment = store.getState().splitAttachments[browserId];
  if (attachment) {
    return {
      target: "split",
      tabId: attachment.tabId,
      leafId: attachment.leafId,
      workspaceId: attachment.workspaceId,
    };
  }

  const tab = store.getState().tabs[browserId];
  if (tab) return { target: "browser-mode", spaceId: tab.spaceId, browserId: tab.browserId };

  return { target: "not-found" };
}

