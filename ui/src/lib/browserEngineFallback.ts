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
