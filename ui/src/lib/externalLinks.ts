// Opens outbound links. Inside the native mobile companion a webview `window.open` goes nowhere,
// so links go through the Tauri opener plugin; everywhere else a new tab. Only https/mailto.
import type { MouseEvent } from "react";
import { isMobileCompanion } from "./clientRuntime";

const ALLOWED_PROTOCOLS: ReadonlySet<string> = new Set(["https:", "mailto:"]);
const CONTACT_PROTOCOLS: ReadonlySet<string> = new Set(["mailto:", "tel:"]);
const FORBIDDEN_MAILTO_CHARS = /["'\\<>` \t]/;
const FORBIDDEN_MAILTO_QUERY_KEYS: ReadonlySet<string> = new Set([
  "attach",
  "attachment",
  "x-attach",
  "file",
]);

/** The URL when it is an absolute https: or safe opaque mailto: link, else null. */
export function safeExternalUrl(url: string): string | null {
  if (/[\u0000-\u001f\u007f]/.test(url)) return null;
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch (err) {
    if (err instanceof TypeError) return null;
    throw err;
  }
  if (!ALLOWED_PROTOCOLS.has(parsed.protocol)) return null;
  if (parsed.protocol === "mailto:") {
    return safeContactUrl(url);
  }
  return parsed.href;
}

/** The URL when it is a safe opaque `mailto:` or `tel:` link (no `//` authority), else null. */
export function safeContactUrl(url: string): string | null {
  if (/[\u0000-\u001f\u007f]/.test(url)) return null;
  const trimmed = url.trim();
  if (!trimmed) return null;
  if (/^(?:mailto|tel):\/\//i.test(trimmed)) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch (err) {
    if (err instanceof TypeError) return null;
    throw err;
  }
  if (!CONTACT_PROTOCOLS.has(parsed.protocol)) return null;
  if (parsed.protocol === "mailto:") {
    if (parsed.hash !== "") return null;
    if (FORBIDDEN_MAILTO_CHARS.test(trimmed)) return null;
    const hasRecipient = parsed.pathname.trim().length > 0;
    let hasQueryContent = false;
    for (const [key, value] of parsed.searchParams.entries()) {
      const lowerKey = key.trim().toLowerCase();
      if (FORBIDDEN_MAILTO_QUERY_KEYS.has(lowerKey)) return null;
      if (lowerKey.length > 0 || value.trim().length > 0) {
        hasQueryContent = true;
      }
    }
    if (!hasRecipient && !hasQueryContent) return null;
  }
  if (parsed.protocol === "tel:") {
    if (parsed.search !== "" || parsed.hash !== "") return null;
    const [number = "", ...params] = parsed.pathname.split(";");
    if (!number || number.startsWith("-") || !/\d/.test(number) || !/^[0-9+\-.()*#,]+$/.test(number)) {
      return null;
    }
    for (const param of params) {
      const eq = param.indexOf("=");
      if (eq <= 0 || eq === param.length - 1) return null;
      const key = param.slice(0, eq);
      const value = param.slice(eq + 1);
      if (!/^[A-Za-z0-9-]+$/.test(key) || !/^[A-Za-z0-9+\-._()*#]+$/.test(value)) {
        return null;
      }
    }
  }
  return parsed.href;
}

function hasTauriInternals(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export function safeHttpUrl(url: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch (err) {
    if (err instanceof TypeError) return null;
    throw err;
  }
  return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed.href : null;
}

export async function openHttpUrl(url: string): Promise<boolean> {
  const safe = safeHttpUrl(url);
  if (!safe) return false;
  if (isMobileCompanion() && hasTauriInternals()) {
    const { openUrl } = await import("@tauri-apps/plugin-opener");
    await openUrl(safe);
    return true;
  }
  window.open(safe, "_blank", "noopener,noreferrer");
  return true;
}

/** Opens a `mailto:` or `tel:` URI via the native OS handler (desktop/mobile) or web fallback. */
export async function openContactUrl(url: string): Promise<boolean> {
  const safe = safeContactUrl(url);
  if (!safe) return false;
  if (hasTauriInternals()) {
    if (isMobileCompanion()) {
      const { openUrl } = await import("@tauri-apps/plugin-opener");
      await openUrl(safe);
      return true;
    }
    const { openContactUri } = await import("./browserTauri");
    await openContactUri(safe);
    return true;
  }
  if (typeof document !== "undefined" && document.body) {
    const anchor = document.createElement("a");
    anchor.href = safe;
    anchor.rel = "noopener noreferrer";
    anchor.style.display = "none";
    document.body.appendChild(anchor);
    try {
      anchor.click();
    } finally {
      anchor.remove();
    }
    return true;
  }
  window.open(safe, "_blank", "noopener,noreferrer");
  return true;
}

/** Opens `url` outside the app. Resolves false when the URL is refused. */
export async function openExternal(url: string): Promise<boolean> {
  const safe = safeExternalUrl(url);
  if (!safe) return false;
  if (isMobileCompanion() && hasTauriInternals()) {
    const { openUrl } = await import("@tauri-apps/plugin-opener");
    await openUrl(safe);
    return true;
  }
  window.open(safe, "_blank", "noopener,noreferrer");
  return true;
}

/**
 * onClick for an `<a href target="_blank">`: the href stays for long-press and accessibility,
 * the click itself routes through openExternal. Modified clicks and refused schemes keep browser behavior.
 */
export function handleExternalLinkClick(event: MouseEvent<HTMLAnchorElement>): void {
  if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  // A refused scheme (blob:, data:, relative) keeps the browser's own handling.
  const href = event.currentTarget.href;
  if (!safeExternalUrl(href)) return;
  event.preventDefault();
  void openExternal(href).catch((err: unknown) => {
    console.warn("Failed to open external link", err instanceof Error ? err.message : String(err));
  });
}
