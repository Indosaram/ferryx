import { HEADLESS_BROWSER_CAPABILITY, type BrowserSessionSummary } from "../remote/headlessBrowserApi";
import type { HostEndpoint } from "../state/remoteHostStore";
import { createPairedDaemonProjectAdapter } from "./pairedDaemonProject";

const BROWSER_REMOTE_CAPABILITY = "browserRemoteV1";

/** A backend refusal (`{ code }`) as an Error that keeps its code. */
export function codedError(error: unknown): Error {
  if (error instanceof Error) return error;
  const code = (error as { code?: unknown } | null)?.code;
  return Object.assign(new Error(typeof code === "string" ? code : String(error)), { code });
}

export type PairedBrowserTabs = {
  readonly tabs: readonly BrowserSessionSummary[];
  /** Whether the host can open a new tab of its own for this device. */
  readonly canOpen: boolean;
};

async function negotiated(host: HostEndpoint) {
  const adapter = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation ?? "" });
  const { capabilities } = await adapter.capabilities();
  return { adapter, capabilities };
}

export async function listPairedBrowserTabs(host: HostEndpoint): Promise<PairedBrowserTabs> {
  const { adapter, capabilities } = await negotiated(host);
  if (!capabilities.includes(BROWSER_REMOTE_CAPABILITY)) throw codedError({ code: "UNSUPPORTED" });
  return { tabs: await adapter.browserSessions(), canOpen: capabilities.includes(HEADLESS_BROWSER_CAPABILITY) };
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
