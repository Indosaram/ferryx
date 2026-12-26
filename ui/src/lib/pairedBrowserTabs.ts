import {
  HEADLESS_BROWSER_CAPABILITY,
  isHeadlessBrowserId,
  type BrowserSessionSummary,
  type MachineTabOwner,
  type MachineTabState,
} from "../remote/headlessBrowserApi";
import type { HostEndpoint } from "../state/remoteHostStore";
import { createPairedDaemonProjectAdapter } from "./pairedDaemonProject";
import type { RemoteLiveTabInfo } from "./syncedTabBehavior";

const BROWSER_REMOTE_CAPABILITY = "browserRemoteV1";

/** A backend refusal (`{ code }`) as an Error that keeps its code. */
export function codedError(error: unknown): Error {
  if (error instanceof Error) return error;
  const code = (error as { code?: unknown } | null)?.code;
  return Object.assign(new Error(typeof code === "string" ? code : String(error)), { code });
}

/** Normalized per-tab entry from a paired machine carrying `tabId`, `machineId`, `owner`, `state`. */
export type PairedMachineTab = {
  readonly tabId: string;
  readonly browserId: string;
  readonly hostId: string;
  readonly machineId: string;
  readonly machineName: string;
  readonly owner: MachineTabOwner;
  readonly state: MachineTabState;
  readonly title?: string;
  readonly url?: string;
  readonly profileId?: string;
  readonly isAgentTab?: boolean;
  readonly visible?: boolean;
};

export type PairedBrowserTabs = {
  readonly tabs: readonly BrowserSessionSummary[];
  /** Normalized entries carrying `tabId`, `machineId`, `owner`, and `state` (`"live"`/`"asleep"`). */
  readonly machineTabs?: readonly PairedMachineTab[];
  /** Whether the host can open a new tab of its own for this device. */
  readonly canOpen: boolean;
};

export function toPairedMachineTab(host: HostEndpoint, session: BrowserSessionSummary): PairedMachineTab {
  const machineId = session.machineId?.trim() || host.machineId?.trim() || host.hostId;
  const machineName = host.displayName?.trim() || host.name?.trim() || session.hostLabel?.trim() || machineId;
  const owner: MachineTabOwner = session.owner ?? (isHeadlessBrowserId(session.browserId) ? "headless" : "desktop");
  const state: MachineTabState = session.state ?? "live";
  return {
    tabId: session.tabId?.trim() || session.browserId,
    browserId: session.browserId,
    hostId: host.hostId,
    machineId,
    machineName,
    owner,
    state,
    ...(session.title ? { title: session.title } : {}),
    ...(session.url ? { url: session.url } : {}),
    ...(session.profileId ? { profileId: session.profileId } : {}),
    ...(typeof session.isAgentTab === "boolean" ? { isAgentTab: session.isAgentTab } : {}),
    ...(typeof session.visible === "boolean" ? { visible: session.visible } : {}),
  };
}

async function negotiated(host: HostEndpoint) {
  const adapter = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation ?? "" });
  const { capabilities } = await adapter.capabilities();
  return { adapter, capabilities };
}

export async function listPairedBrowserTabs(host: HostEndpoint): Promise<PairedBrowserTabs> {
  const { adapter, capabilities } = await negotiated(host);
  if (!capabilities.includes(BROWSER_REMOTE_CAPABILITY)) throw codedError({ code: "UNSUPPORTED" });
  const tabs = await adapter.browserSessions();
  return {
    tabs,
    machineTabs: tabs.map((session) => toPairedMachineTab(host, session)),
    canOpen: capabilities.includes(HEADLESS_BROWSER_CAPABILITY),
  };
}

/**
 * Queries every online paired machine (`grantScope === "machine"`) and collects all live tabs
 * carrying `tabId`, `machineId`, `owner` (`"desktop"` / `"headless"`), and `state: "live"`.
 * Offline hosts or hosts without `browserRemoteV1` are skipped silently.
 */
export async function listLiveTabsAcrossPairedHosts(
  hosts: readonly HostEndpoint[],
  options: { listHost?: (host: HostEndpoint) => Promise<PairedBrowserTabs> } = {},
): Promise<PairedMachineTab[]> {
  const listHost = options.listHost ?? listPairedBrowserTabs;
  const eligible = hosts.filter(
    (host) => host.online && host.authStatus === "paired" && host.grantScope === "machine",
  );
  if (eligible.length === 0) return [];
  const results = await Promise.allSettled(eligible.map((host) => listHost(host)));
  const liveTabs: PairedMachineTab[] = [];
  results.forEach((result, index) => {
    if (result.status !== "fulfilled") return;
    const host = eligible[index];
    const entries = result.value.machineTabs
      ?? result.value.tabs.map((session) => toPairedMachineTab(host, session));
    for (const entry of entries) {
      if (entry.state === "live" && (entry.owner === "desktop" || entry.owner === "headless")) {
        liveTabs.push(entry);
      }
    }
  });
  return liveTabs;
}

/** Indexes remote live machine tabs by shared `tabId` for O(1) lookup by tab rows and canvas panes. */
export function indexRemoteLiveTabs(
  entries: readonly PairedMachineTab[],
): ReadonlyMap<string, readonly RemoteLiveTabInfo[]> {
  const map = new Map<string, RemoteLiveTabInfo[]>();
  for (const entry of entries) {
    if (entry.state !== "live" || (entry.owner !== "desktop" && entry.owner !== "headless")) continue;
    const info: RemoteLiveTabInfo = {
      tabId: entry.tabId,
      hostId: entry.hostId,
      machineId: entry.machineId,
      machineName: entry.machineName,
      remoteBrowserId: entry.browserId,
      owner: entry.owner,
      state: "live",
      ...(entry.url ? { url: entry.url } : {}),
      ...(entry.title ? { title: entry.title } : {}),
    };
    const bucket = map.get(entry.tabId);
    if (bucket) bucket.push(info);
    else map.set(entry.tabId, [info]);
  }
  return map;
}

export async function openPairedBrowserTab(host: HostEndpoint, url: string): Promise<BrowserSessionSummary> {
  return (await negotiated(host)).adapter.browserOpen(url);
}

export async function closePairedBrowserTab(host: HostEndpoint, browserId: string): Promise<void> {
  await (await negotiated(host)).adapter.browserClose(browserId);
}

type PairedBrowserTitle = { readonly hostId: string; readonly browserId: string; readonly title: string };
const titleListeners = new Set<(page: PairedBrowserTitle) => void>();

/** Hears the page title of every remote tab on screen, as `onBrowserStateChanged` does for local tabs. */
export function onPairedBrowserTitle(listener: (page: PairedBrowserTitle) => void): () => void {
  titleListeners.add(listener);
  return () => void titleListeners.delete(listener);
}

export function publishPairedBrowserTitle(page: PairedBrowserTitle): void {
  for (const listener of titleListeners) listener(page);
}

/** What to call a tab: its title, else the site it is on. */
export function browserTabLabel(tab: BrowserSessionSummary): string {
  const title = tab.title?.trim();
  if (title) return title;
  try {
    return new URL(tab.url ?? "").host || "Browser";
  } catch {
    return "Browser";
  }
}
