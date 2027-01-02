/**
 * Email HTML processing utilities for security and display
 */

import { blockExternalResources, blockExternalResourcesInDocument } from './trackerBlocker';
import { isHomographDomain } from './languageDetect';
import { sanitizeEmailDocumentToDom } from './sanitizeHtml';

export { stripTrackers, type TrackerBlockResult } from './trackerBlocker';

// CSS for link safety tooltips and suspicious link highlighting
export const LINK_SAFETY_CSS = `
  a[href] { position: relative; }
  a[href]:hover::after {
    content: attr(href);
    position: absolute;
    left: 0;
    top: 100%;
    z-index: 10000;
    max-width: 400px;
    padding: 4px 8px;
    border-radius: 4px;
    font-size: 11px;
    line-height: 1.4;
    word-break: break-all;
    white-space: normal;
    pointer-events: none;
    background: #1e1e2e;
    color: #cdd6f4;
    border: 1px solid #45475a;
    box-shadow: 0 2px 8px rgba(0,0,0,0.3);
  }
  a.maho-suspicious-link {
    outline: 2px dashed #f38ba8 !important;
    outline-offset: 2px;
  }
  a.maho-suspicious-link::before {
    content: "\\26A0\\FE0F ";
  }
`;

/**
 * Strips remote (http/https) images from HTML, preserving data: and cid: URIs.
 * Returns the processed HTML and the count of blocked images.
 */
export function stripRemoteImages(html: string): { html: string; blockedCount: number } {
  const result = blockExternalResources(html, { blockImages: true, blockTrackers: false });
  return {
    html: result.html,
    blockedCount: result.imagesBlocked
  };
}

/**
 * Extracts the hostname portion from a raw URL-like string WITHOUT
 * triggering the browser's IDN Punycode canonicalisation. Returns the
 * literal characters as the user sees them.
 */
function extractRawHostname(raw: string): string {
  let s = raw.trim();
  if (s.startsWith("http://")) s = s.slice("http://".length);
  else if (s.startsWith("https://")) s = s.slice("https://".length);
  s = s.replace(/^www\./i, "");
  const slash = s.indexOf("/");
  if (slash !== -1) s = s.slice(0, slash);
  const query = s.indexOf("?");
  if (query !== -1) s = s.slice(0, query);
  return s.toLowerCase();
}

/**
 * Decides whether an anchor's (href, visibleText) pair is suspicious in
 * the sense of phishing / IDN homograph attacks. The rules are:
 *
 *  - If visible text is not a URL-shaped token, do not classify (caller
 *    pre-filters those).
 *  - If the canonical hostnames differ, suspicious (existing behaviour).
 *  - If the href hostname is in Punycode form (xn--) and the visible
 *    text hostname is plain ASCII, suspicious — the visible text
 *    misrepresents the destination.
 *  - If the *raw* visible hostname mixes scripts in a homograph-prone
 *    way (Latin + Cyrillic / Greek / Armenian / Cherokee), suspicious
 *    even when canonical hostnames happen to match.
 */
function isSuspiciousLinkPair(href: string, visibleText: string): boolean {
  const urlPattern = /^(?:https?:\/\/|www\.|[\p{Letter}\p{Number}][\p{Letter}\p{Number}-]*\.[\p{Letter}]{2,})/u;
  if (!urlPattern.test(visibleText)) return false;

  let hrefDomain = "";
  try {
    const hrefUrl = href.startsWith("http") ? href : `https://${href}`;
    hrefDomain = new URL(hrefUrl).hostname.replace(/^www\./, "").toLowerCase();
  } catch {
    return false;
  }

  let textDomain = "";
  try {
    const textUrl = visibleText.startsWith("http") ? visibleText : `https://${visibleText}`;
    textDomain = new URL(textUrl).hostname.replace(/^www\./, "").toLowerCase();
  } catch {
    return false;
  }

  if (!hrefDomain || !textDomain) return false;

  if (hrefDomain !== textDomain) return true;

  const rawVisibleHostname = extractRawHostname(visibleText);
  const hrefIsPunycode = hrefDomain.startsWith("xn--") || hrefDomain.includes(".xn--");
  const rawTextHasNonAscii = /[^\p{ASCII}]/u.test(rawVisibleHostname);

  // Case 1: href is Punycode but visible text is pure ASCII → the visible
  // text is impersonating an ASCII-looking domain that the href doesn't
  // actually point to.
  if (hrefIsPunycode && !rawTextHasNonAscii) return true;

  // Case 2: raw visible hostname mixes Latin with a lookalike script.
  if (isHomographDomain(rawVisibleHostname)) return true;

  return false;
}

/**
 * In-place: mark every <a href> in `doc` whose visible text creates a
 * phishing-shaped mismatch with the href. Used by both the legacy
 * `processLinksForSafety` helper and by `prepareIframeHtml`'s pipeline.
 */
function markSuspiciousLinks(doc: Document): void {
  const links = doc.querySelectorAll("a[href]");
  links.forEach((a) => {
    const href = a.getAttribute("href") ?? "";
    const visibleText = a.textContent?.trim() ?? "";
    if (isSuspiciousLinkPair(href, visibleText)) {
      a.classList.add("maho-suspicious-link");
      a.setAttribute("data-maho-warning", "suspicious");
    }
  });
}

/**
 * Wrap every plain-text email address occurrence in <a class="maho-email-link">
 * so the host can intercept clicks: the parent of the iframe by the class (see EmailBodyView), the
 * phone app by the address `href` gives the link. Skips
 * text already inside an <a>, <script>, or <style>. The regex matches common
 * RFC 5322 local-part + domain shapes without supporting full RFC 5322
 * obscurities (folding, comments, quoted local-parts) — those are extremely
 * rare in body text and a false-negative is harmless.
 */
function linkifyEmailAddresses(doc: Document, href: (address: string) => string): void {
  if (!doc.body) return;
  const EMAIL_RE = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
  const walker = doc.createTreeWalker(doc.body, NodeFilter.SHOW_TEXT, {
    acceptNode(node) {
      if (!node.nodeValue || !node.nodeValue.includes("@")) {
        return NodeFilter.FILTER_REJECT;
      }
      let parent = node.parentElement;
      while (parent) {
        const tag = parent.tagName;
        if (tag === "A" || tag === "SCRIPT" || tag === "STYLE") {
          return NodeFilter.FILTER_REJECT;
        }
        parent = parent.parentElement;
      }
      return NodeFilter.FILTER_ACCEPT;
    },
  });

  const candidates: Text[] = [];
  for (let current = walker.nextNode(); current; current = walker.nextNode()) {
    candidates.push(current as Text);
  }

  for (const text of candidates) {
    const content = text.nodeValue ?? "";
    EMAIL_RE.lastIndex = 0;
    const matches: { index: number; length: number; email: string }[] = [];
    for (;;) {
      const m = EMAIL_RE.exec(content);
      if (!m) break;
      matches.push({ index: m.index, length: m[0].length, email: m[0] });
    }
    if (matches.length === 0) continue;

    const frag = doc.createDocumentFragment();
    let cursor = 0;
    for (const match of matches) {
      if (match.index > cursor) {
        frag.appendChild(doc.createTextNode(content.slice(cursor, match.index)));
      }
      const a = doc.createElement("a");
      a.className = "maho-email-link";
      a.setAttribute("data-email", match.email);
      a.setAttribute("href", href(match.email));
      a.setAttribute("role", "button");
      a.textContent = match.email;
      frag.appendChild(a);
      cursor = match.index + match.length;
    }
    if (cursor < content.length) {
      frag.appendChild(doc.createTextNode(content.slice(cursor)));
    }
    text.parentNode?.replaceChild(frag, text);
  }
}

/**
 * Marks links as suspicious when visible text is a URL whose domain
 * differs from the href domain, or when an IDN homograph attack is
 * detected via Punycode / mixed-script analysis.
 */
export function processLinksForSafety(html: string): string {
  const parser = new DOMParser();
  const doc = parser.parseFromString(html, "text/html");
  markSuspiciousLinks(doc);
  return doc.documentElement.innerHTML;
}

/**
 * The URL a remote http(s) image loads from once the reader allows remote images: the image
 * itself, inside the reader iframe's own CSP (`img-src https:`). Non-http(s) URLs
 * (data:, cid:, blob:) are left to the caller.
 */
export function toSanitizedImageUrl(url: string | null | undefined): string | null {
  if (!url) return null;
  const trimmed = url.trim();
  if (!/^https?:\/\//i.test(trimmed)) return null;
  return trimmed;
}

/**
 * Routes surviving external images through the sanitizing proxy so they can
 * actually load inside the trusted WebUI iframe. Operates on img/src,
 * img|source/srcset, and inline style url() references.
 */
export function proxyRemoteImages(doc: Document): void {
  const rewriteSrcset = (value: string): string =>
    value
      .split(",")
      .map((part) => {
        const match = part.trim().match(/^(\S+)(.*)$/);
        if (!match) return part;
        const proxied = toSanitizedImageUrl(match[1]);
        return proxied ? `${proxied}${match[2]}` : part;
      })
      .join(", ");

  for (const img of Array.from(doc.querySelectorAll("img"))) {
    const proxied = toSanitizedImageUrl(img.getAttribute("src"));
    if (proxied) img.setAttribute("src", proxied);
    const srcset = img.getAttribute("srcset");
    if (srcset) img.setAttribute("srcset", rewriteSrcset(srcset));
  }
  for (const source of Array.from(doc.querySelectorAll("source"))) {
    const srcset = source.getAttribute("srcset");
    if (srcset) source.setAttribute("srcset", rewriteSrcset(srcset));
  }
  for (const el of Array.from(doc.querySelectorAll<HTMLElement>("[style]"))) {
    const style = el.getAttribute("style");
    if (!style || !/url\(/i.test(style)) continue;
    const rewritten = style.replace(
      /url\(\s*(['"]?)([^)]*)\1\s*\)/gi,
      (match, _quote, rawUrl) => {
        const proxied = toSanitizedImageUrl(rawUrl);
        return proxied ? `url("${proxied}")` : match;
      },
    );
    if (rewritten !== style) el.setAttribute("style", rewritten);
  }
}

type PrepareIframeHtmlResult = {
  html: string;
  blockedCount: number;
  trackersBlocked: number;
  trackerDomains: string[];
};

const PREPARE_IFRAME_CACHE_MAX = 32;
const PREPARE_IFRAME_CACHE_MAX_HTML_CHARS = 512_000;
const prepareIframeHtmlCache = new Map<string, PrepareIframeHtmlResult>();

/** Clears the bounded LRU cache for `prepareIframeHtml` (used in tests). */
export function clearPrepareIframeHtmlCache(): void {
  prepareIframeHtmlCache.clear();
}

const THEME_STYLE_PLACEHOLDER = '<style data-maho-theme-style="1"></style>';

function computeDarkInvertBg(): string {
  const fallback = "#e8e8e8";
  if (typeof window === "undefined" || typeof document === "undefined") return fallback;
  try {
    const raw = window.getComputedStyle(document.documentElement).getPropertyValue("--background").trim();
    if (!raw) return fallback;
    const hexMatch = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(raw);
    if (hexMatch) {
      const hex = hexMatch[1];
      const full = hex.length === 3 ? hex.split("").map((c) => c + c).join("") : hex;
      const r = 255 - parseInt(full.slice(0, 2), 16);
      const g = 255 - parseInt(full.slice(2, 4), 16);
      const b = 255 - parseInt(full.slice(4, 6), 16);
      return `#${r.toString(16).padStart(2, "0")}${g.toString(16).padStart(2, "0")}${b.toString(16).padStart(2, "0")}`;
    }
    const rgbMatch = /^rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)/i.exec(raw);
    if (rgbMatch) {
      const r = 255 - Math.min(255, Math.max(0, Number(rgbMatch[1])));
      const g = 255 - Math.min(255, Math.max(0, Number(rgbMatch[2])));
      const b = 255 - Math.min(255, Math.max(0, Number(rgbMatch[3])));
      return `#${r.toString(16).padStart(2, "0")}${g.toString(16).padStart(2, "0")}${b.toString(16).padStart(2, "0")}`;
    }
  } catch {
    // Fallback for non-browser environments.
  }
  return fallback;
}

/**
 * Viewport heights in the CSS of a page that is as tall as its content would make it grow for ever:
 * they count against a phone screen of fixed size instead.
 */
const VIEWPORT_LENGTH_RE = /(-?\d*\.?\d+)[sld]?v(h|b|min|max)\b/gi;
const PHONE_SCREEN = { width: 390, height: 750 };
const fixViewportLengths = (css: string): string =>
  css.replace(VIEWPORT_LENGTH_RE, (_match, percent: string, unit: string) => {
    const side = unit.toLowerCase() === "min" ? PHONE_SCREEN.width : PHONE_SCREEN.height;
    return `${Math.round((Number(percent) * side) / 100)}px`;
  });

/**
 * Makes `doc` a page of its own instead of the content of an iframe: laid out at the width of the
 * screen, exactly as tall as its content, and without looking up the hosts of its links.
 */
function makeStandalone(doc: Document, head: Element): void {
  for (const [name, value, content] of [
    ["name", "viewport", "width=device-width, initial-scale=1, maximum-scale=1"],
    ["http-equiv", "x-dns-prefetch-control", "off"],
  ] as const) {
    const meta = doc.createElement("meta");
    meta.setAttribute(name, value);
    meta.setAttribute("content", content);
    head.appendChild(meta);
  }
  for (const element of Array.from(doc.querySelectorAll("style"))) {
    element.textContent = fixViewportLengths(element.textContent ?? "");
  }
  for (const element of Array.from(doc.querySelectorAll("[style]"))) {
    element.setAttribute("style", fixViewportLengths(element.getAttribute("style") ?? ""));
  }
  const fit = doc.createElement("style");
  fit.textContent = "html, body { height: auto !important; min-height: 0 !important; }";
  head.appendChild(fit);
}

function buildIframeThemeCss(
  fontFamilyOption?: "system-ui" | "Georgia" | "Courier New",
  fontSizeOption?: number,
): string {
  const fontFamily = fontFamilyOption === "Georgia"
    ? "Georgia, 'Times New Roman', serif"
    : fontFamilyOption === "Courier New"
      ? "'Courier New', Courier, monospace"
      : "-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif";
  const fontSize = Math.min(Math.max(fontSizeOption ?? 14, 10), 24);
  // Compute the exact RGB inverse of Ferryx's active `--background` token so the inverted
  // email surface matches Charcoal (#171717 -> #e8e8e8), Pure Dark (#111111 -> #eeeeee), and
  // custom themes seamlessly without any zinc seam.
  const darkInvertBg = computeDarkInvertBg();
  return `
    /*
     * The body is laid out as a light page (emails are authored for one, and
     * very commonly hardcode color:#000 on spans/divs/font tags). A forced
     * dark background cannot recolor those, which once left dark-authored text
     * invisible, so do not reintroduce one. Dark rendering instead inverts the
     * whole rendered page (html.dark below): every color the email set flips
     * together, so its own contrast is kept, and hue-rotate keeps hues
     * recognizable. Pictures are inverted back so photos and logos stay true.
     * color-scheme:light keeps UA defaults (form controls, canvas) light so
     * the inversion turns them dark consistently.
     */
    html { color-scheme: light; background: #ffffff; }
    html.dark { filter: invert(1) hue-rotate(180deg); background: ${darkInvertBg}; }
    html.dark body { background: ${darkInvertBg}; }
    html.dark img, html.dark picture, html.dark video, html.dark svg image,
    html.dark [style*="background-image"], html.dark [background] {
      filter: invert(1) hue-rotate(180deg);
    }
    body {
      font-family: ${fontFamily};
      font-size: ${fontSize}px;
      margin: 0;
      padding: 16px;
      /* Korean, Japanese and Chinese wrap between words, not inside them; long unbroken strings still break. */
      word-break: keep-all;
      overflow-wrap: anywhere;
      background: #ffffff;
      color: #18181b;
    }
    a { color: #2563eb; }
    .maho-email-link { cursor: pointer; text-decoration: underline; }
    .maho-email-link:hover { opacity: 0.8; }
    img { max-width: 100%; height: auto; }
    pre { overflow-x: auto; }
    ${LINK_SAFETY_CSS}
  `;
}

/**
 * Single-pass sanitization, tracker/image blocking, link safety, email linkification,
 * and CSP injection on one DOM tree (`RETURN_DOM: true`). Decoupled from theme/font
 * styling so toggling dark mode or font settings never re-runs DOMPurify or DOMParser.
 */
export function prepareSanitizedIframeDocument(
  html: string,
  options: {
    readonly blockImages: boolean;
    readonly blockTrackers: boolean;
    /** The page is shown by itself in a web view that runs no script, not in an iframe. */
    readonly standalone?: boolean;
  },
): { html: string; blockedCount: number; trackersBlocked: number; trackerDomains: string[] } {
  if (!html) {
    return { html: "", blockedCount: 0, trackersBlocked: 0, trackerDomains: [] };
  }

  // 0. Sanitize directly into a live inert DOM Document (single parse!).
  const doc = sanitizeEmailDocumentToDom(html);

  // 1. Block external resources / trackers in place on the same Document.
  const trackerResult = blockExternalResourcesInDocument(doc, {
    blockImages: options.blockImages,
    blockTrackers: options.blockTrackers,
  });

  // 2. Process links for safety (homograph + domain mismatch) and linkify addresses.
  for (const element of doc.querySelectorAll('meta[http-equiv="refresh" i], base')) {
    element.remove();
  }
  markSuspiciousLinks(doc);
  linkifyEmailAddresses(doc, options.standalone ? (address) => `mailto:${address}` : () => "#");

  // 2b. When remote images are allowed, keep only http(s) image sources.
  if (!options.blockImages) {
    proxyRemoteImages(doc);
  }

  // 3. Inject CSP meta tag and theme style placeholder into head.
  let head = doc.querySelector("head");
  if (!head) {
    head = doc.createElement("head");
    doc.documentElement.insertBefore(head, doc.body);
  }

  const cspMeta = doc.createElement("meta");
  cspMeta.setAttribute("http-equiv", "Content-Security-Policy");
  // Remote images load over https only: plain http (and so http://127.0.0.1 or LAN hosts) is refused.
  const imgCSP = options.blockImages ? "data: blob: cid:" : "https: data: blob: cid:";
  cspMeta.setAttribute(
    "content",
    `default-src 'none'; img-src ${imgCSP}; style-src 'unsafe-inline'; script-src 'none'; form-action 'none'; base-uri 'none'; frame-src 'none';`,
  );
  // First of all: a policy does not hold back what the styles before it load.
  head.insertBefore(cspMeta, head.firstChild);
  if (options.standalone) makeStandalone(doc, head);

  const stylePlaceholder = doc.createElement("style");
  stylePlaceholder.setAttribute("data-maho-theme-style", "1");
  head.appendChild(stylePlaceholder);

  doc.documentElement.classList.remove("dark");

  return {
    html: "<!DOCTYPE html>\n" + doc.documentElement.outerHTML,
    blockedCount: trackerResult.imagesBlocked,
    trackersBlocked: trackerResult.trackersBlocked,
    trackerDomains: trackerResult.trackerDomains,
  };
}

/**
 * Cheap O(1) string-level theme/font wrapper over a pre-sanitized document from
 * `prepareSanitizedIframeDocument`. Performs zero DOM parsing or sanitization.
 */
export function applyIframeThemeAndFont(
  sanitizedDocHtml: string,
  options: {
    readonly isDark: boolean;
    readonly fontFamily?: "system-ui" | "Georgia" | "Courier New";
    readonly fontSize?: number;
  },
): string {
  if (!sanitizedDocHtml) return "";
  const css = buildIframeThemeCss(options.fontFamily, options.fontSize);
  let out = sanitizedDocHtml.replace(
    THEME_STYLE_PLACEHOLDER,
    () => `<style data-maho-theme-style="1">${css}</style>`,
  );
  if (options.isDark) {
    out = out.replace(/<html\b([^>]*)>/i, (_full, attrs: string) => {
      if (/\bclass\s*=\s*"([^"]*)"/i.test(attrs)) {
        return `<html${attrs.replace(/\bclass\s*=\s*"([^"]*)"/i, (_m, cls: string) => `class="${cls ? `${cls} dark` : "dark"}"`)}>`;
      }
      if (/\bclass\s*=\s*'([^']*)'/i.test(attrs)) {
        return `<html${attrs.replace(/\bclass\s*=\s*'([^']*)'/i, (_m, cls: string) => `class='${cls ? `${cls} dark` : "dark"}'`)}>`;
      }
      return `<html${attrs} class="dark">`;
    });
  }
  return out;
}

/**
 * Prepares fully sandboxed HTML content for iframe rendering, wrapping styling and observers.
 */
export function prepareIframeHtml(
  html: string,
  options: {
    readonly blockImages: boolean;
    readonly blockTrackers: boolean;
    readonly standalone?: boolean;
    readonly isDark: boolean;
    readonly fontFamily?: "system-ui" | "Georgia" | "Courier New";
    readonly fontSize?: number;
  },
): PrepareIframeHtmlResult {
  const fontSize = Math.min(Math.max(options.fontSize ?? 14, 10), 24);
  const darkInvertBg = computeDarkInvertBg();
  const cacheable = html.length <= PREPARE_IFRAME_CACHE_MAX_HTML_CHARS;
  const cacheKey = cacheable
    ? `${options.standalone ? 1 : 0}|${options.blockImages ? 1 : 0}|${options.blockTrackers ? 1 : 0}|${options.isDark ? 1 : 0}|${options.fontFamily ?? "system-ui"}|${fontSize}|${darkInvertBg}|${html}`
    : null;

  if (cacheKey !== null) {
    const hit = prepareIframeHtmlCache.get(cacheKey);
    if (hit) {
      prepareIframeHtmlCache.delete(cacheKey);
      prepareIframeHtmlCache.set(cacheKey, hit);
      return {
        html: hit.html,
        blockedCount: hit.blockedCount,
        trackersBlocked: hit.trackersBlocked,
        trackerDomains: [...hit.trackerDomains],
      };
    }
  }

  const sanitized = prepareSanitizedIframeDocument(html, {
    blockImages: options.blockImages,
    blockTrackers: options.blockTrackers,
    standalone: options.standalone,
  });
  const result: PrepareIframeHtmlResult = {
    html: applyIframeThemeAndFont(sanitized.html, {
      isDark: options.isDark,
      fontFamily: options.fontFamily,
      fontSize,
    }),
    blockedCount: sanitized.blockedCount,
    trackersBlocked: sanitized.trackersBlocked,
    trackerDomains: sanitized.trackerDomains,
  };

  if (cacheKey !== null) {
    if (prepareIframeHtmlCache.size >= PREPARE_IFRAME_CACHE_MAX) {
      const oldest = prepareIframeHtmlCache.keys().next().value;
      if (oldest !== undefined) prepareIframeHtmlCache.delete(oldest);
    }
    prepareIframeHtmlCache.set(cacheKey, {
      html: result.html,
      blockedCount: result.blockedCount,
      trackersBlocked: result.trackersBlocked,
      trackerDomains: [...result.trackerDomains],
    });
  }

  return result;
}
