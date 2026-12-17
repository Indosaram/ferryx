import { invoke } from "@tauri-apps/api/core";
import { useCallback, useSyncExternalStore } from "react";

/**
 * Reader view (IS-9): the page's main content distilled on-device by the agent's `read`
 * primitive (observe.js, T10), shown in a clean overlay. Nothing is sent to a remote
 * readability service, the page itself is never changed, and the read needs no tab focus.
 */

/** What `cmd_browser_reader_read` returns: the observe.js `read` result in markdown, redacted. */
export type BrowserReaderRead = {
  readonly url: string;
  readonly title: string;
  readonly content: string;
  readonly truncated: boolean;
  readonly byline: string | null;
  /** Whether a main article was found; false means `content` is best-effort page text. */
  readonly distilled: boolean;
  /** Why the content is best-effort; null for an article. */
  readonly note: string | null;
};

export type BrowserReaderView =
  | {
      readonly kind: "article";
      readonly url: string;
      readonly title: string;
      readonly byline: string | null;
      /** Markdown without the title heading and byline, which the header shows. */
      readonly body: string;
      readonly truncated: boolean;
    }
  | {
      readonly kind: "no-readable-content";
      readonly url: string;
      readonly title: string;
      readonly reason: string | null;
      /** Best-effort page text the user may still choose to see; null when there is none. */
      readonly pageText: string | null;
    };

export function readBrowserArticle(browserId: string): Promise<BrowserReaderRead> {
  return invoke<BrowserReaderRead>("cmd_browser_reader_read", { browserId });
}

/** Shapes a read into what the overlay shows: an article, or the typed no-content state. */
export function readerViewFromRead(read: BrowserReaderRead): BrowserReaderView {
  const blocks = read.content.split("\n\n");
  const heading = blocks[0]?.startsWith("# ") ? blocks[0].slice(2).trim() : null;
  const rest = heading === null ? blocks : blocks.slice(1);
  const byline = read.byline?.trim() || null;
  const bylineBlock = rest[0]?.trim();
  const bylineShown = byline !== null && (bylineBlock === byline || bylineBlock === `_${byline}_`);
  const body = (bylineShown ? rest.slice(1) : rest).join("\n\n").trim();
  const title = heading || read.title.trim();
  if (read.distilled && body !== "") {
    return { kind: "article", url: read.url, title, byline, body, truncated: read.truncated };
  }
  return {
    kind: "no-readable-content",
    url: read.url,
    title: read.title.trim(),
    reason: read.note,
    pageText: read.content.trim() || null,
  };
}

/** The target of a reader link, or null for anything but a web page (script, data, file URLs). */
export function readerLinkUrl(href: string | undefined, pageUrl: string): string | null {
  if (!href) return null;
  try {
    const url = new URL(href, pageUrl);
    return url.protocol === "http:" || url.protocol === "https:" ? url.href : null;
  } catch {
    return null;
  }
}

// Per-tab toggle: one flag per browser id, shared by the toolbar button, the shortcut and any
// other entry point, so every surface showing the tab agrees on whether the reader is open.
let openReaders: ReadonlySet<string> = new Set();
const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function isBrowserReaderOpen(browserId: string): boolean {
  return openReaders.has(browserId);
}

export function setBrowserReaderOpen(browserId: string, open: boolean): void {
  if (openReaders.has(browserId) === open) return;
  const next = new Set(openReaders);
  if (open) next.add(browserId);
  else next.delete(browserId);
  openReaders = next;
  for (const listener of listeners) listener();
}

export function toggleBrowserReader(browserId: string): void {
  setBrowserReaderOpen(browserId, !isBrowserReaderOpen(browserId));
}

export function useBrowserReaderOpen(browserId: string): boolean {
  const snapshot = useCallback(() => openReaders.has(browserId), [browserId]);
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}
