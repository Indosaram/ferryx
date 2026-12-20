import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export const BROWSER_ENGINE_FALLBACK_EVENT = "browser_engine_fallback";

/** A tab that should have used Chromium opened in the system webview; `message` says why. */
export type BrowserEngineFallbackNotice = { browserId: string; message: string };

export function onBrowserEngineFallback(
  listener: (notice: BrowserEngineFallbackNotice) => void,
): Promise<UnlistenFn> {
  return listen<BrowserEngineFallbackNotice>(BROWSER_ENGINE_FALLBACK_EVENT, (event) => listener(event.payload));
}

/** The fallback notice of a tab, once (the event may have fired before the pane listened). */
export async function takeBrowserEngineFallback(browserId: string): Promise<BrowserEngineFallbackNotice | null> {
  return invoke<BrowserEngineFallbackNotice | null>("cmd_browser_engine_take_fallback", { browserId });
}

export const BROWSER_MEDIA_UNSUPPORTED_EVENT = "browser_media_unsupported";

/** A Chromium tab could not play the page's media: a codec the engine lacks, or refused DRM. */
export type BrowserMediaUnsupported = { browserId: string; kind: "decode" | "drm" };

export function onBrowserMediaUnsupported(
  listener: (report: BrowserMediaUnsupported) => void,
): Promise<UnlistenFn> {
  return listen<BrowserMediaUnsupported>(BROWSER_MEDIA_UNSUPPORTED_EVENT, (event) => listener(event.payload));
}

/**
 * Keeps the system engine for the tab's site and closes its Chromium session; resolves to the
 * page URL. The caller opens the same tab id again, which the host now puts on the system webview.
 */
export async function openInSystemEngine(browserId: string): Promise<string> {
  return invoke<string>("cmd_browser_open_in_system_engine", { browserId });
}

/** Which engine a pinned site opens on; mirrors the backend `BrowserEngine` (camelCase). */
export type SiteEngine = "system" | "chromium";

/** A site's pinned engine: the host and the engine its tabs open on. */
export type SiteEnginePin = { host: string; engine: SiteEngine };

export const BROWSER_SITE_ENGINES_CHANGED_EVENT = "browser_site_engines_changed";

/** Every site with a kept engine (codec pins and manual choices), for Settings to list. */
export function listSiteEnginePins(): Promise<SiteEnginePin[]> {
  return invoke<Array<[string, SiteEngine]>>("cmd_browser_site_engines_list").then((pairs) =>
    pairs.map(([host, engine]) => ({ host, engine })),
  );
}

/** Forgets a site's pinned engine; the next tab for it opens on the default engine (Chromium). */
export function forgetSiteEnginePin(host: string): Promise<void> {
  return invoke<void>("cmd_browser_site_engine_forget", { url: `https://${host}/` });
}

/** Fires when a pin is kept or forgotten, so the Settings list re-reads. */
export function onSiteEnginePinsChanged(listener: () => void): Promise<UnlistenFn> {
  return listen(BROWSER_SITE_ENGINES_CHANGED_EVENT, () => listener());
}

/** Keeps `engine` for a site (Settings add/change); `site` is a host or an http(s) address. */
export function setSiteEnginePin(site: string, engine: SiteEngine): Promise<void> {
  const url = site.includes("://") ? site : `https://${site}/`;
  return invoke<void>("cmd_browser_site_engine_set", { url, engine });
}

/** What the pane's engine menu offers for a tab; mirrors the backend `TabEngineChoice`. */
export type TabEngineChoice = {
  engine: SiteEngine;
  /** Popups always stay on the system engine. */
  popup: boolean;
  site: string | null;
  siteEngine: SiteEngine | null;
  tabEngine: SiteEngine | null;
};

export function getTabEngineChoice(browserId: string): Promise<TabEngineChoice> {
  return invoke<TabEngineChoice>("cmd_browser_tab_engine_choice", { browserId });
}

/** `tab`: this tab only, for the run. `site`: every tab of the page's site, kept on disk. */
export type EngineSwitchScope = "tab" | "site";

/**
 * Moves a tab (or its whole site) to `engine` and closes its session; resolves to the page URL.
 * The caller opens the same tab id again, which the host now puts on `engine`.
 */
export function switchTabEngine(browserId: string, engine: SiteEngine, scope: EngineSwitchScope): Promise<string> {
  return invoke<string>("cmd_browser_switch_engine", { browserId, engine, scope });
}
