import DOMPurify from "dompurify";

/**
 * Allowed HTML tags for email rendering.
 * Kept intentionally narrow — no script, no iframe, no object, no form.
 */
const ALLOWED_TAGS: string[] = [
  "p",
  "br",
  "b",
  "i",
  "u",
  "strong",
  "em",
  "a",
  "blockquote",
  "ul",
  "ol",
  "li",
  "pre",
  "code",
  "span",
  "div",
  "img",
  "table",
  "thead",
  "tbody",
  "tfoot",
  "tr",
  "td",
  "th",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "hr",
];

/**
 * Allowed attributes.
 * - `style` is kept so email layout is not destroyed (DOMPurify removes
 *   expression() and javascript: from style values by default).
 * - Event-handler attributes (on*) are never in this list so DOMPurify
 *   will strip them regardless of FORCE_BODY.
 */
const ALLOWED_ATTR: string[] = [
  "href",
  "src",
  "alt",
  "title",
  "class",
  "colspan",
  "rowspan",
  "style",
];

/**
 * Sanitize untrusted email HTML before embedding into Tiptap editor content
 * or SMTP bodies.  Call this once at the quote/signature construction boundary
 * — not on every render.
 *
 * Security properties:
 *  - Script tags and all on* event-handler attributes are removed.
 *  - javascript: scheme URLs are removed from href and src.
 *  - Only explicitly listed tags and attributes survive.
 *  - Inline base64 data: image URLs are preserved (DOMPurify allows
 *    data:image/* by default when ADD_DATA_URI_TAGS includes "img").
 *  - style values are kept but DOMPurify strips url(javascript:) and
 *    CSS expression() payloads.
 */
/**
 * Marks HTML produced by Maho's own sanitized pipeline (reader iframe wrapper,
 * print document). The Trusted Types default policy from bundle_react.mjs lets
 * marker-carrying strings pass — their untrusted payload is already sanitized
 * by sanitizeEmailHtml at the production boundary — and sanitizes anything
 * else at the sink boundary, so a future path that writes unsanitized email
 * HTML into a DOM sink is still defended.
 */
// Another one in every run, so that no message can carry it.
export const MAHO_SINK_MARKER = `<!--maho-tt-${Array.from(crypto.getRandomValues(new Uint32Array(4)), (part) => part.toString(36)).join("-")}-->`;

declare global {
  // Set on import below; consulted by the bundle's Trusted Types default
  // policy. Optional until this module loads (no DOM sink runs before then).
  // eslint-disable-next-line no-var
  var __mahoSanitizeHtml: ((html: string) => string) | undefined;
}

// DOMPurify parses its input with DOMParser, which is itself a Trusted Types
// HTML sink, so on chrome://maho-mail the default policy re-enters here while
// a sanitize is already running. Re-sanitizing that inner, inert parse recursed
// until DOMPurify returned an empty body (every reader iframe rendered blank).
// The inner string is DOMPurify's own working copy and is sanitized by the
// outer call, so it passes through.
let sanitizeDepth = 0;

globalThis.__mahoSanitizeHtml = (html: string): string => {
  if (sanitizeDepth > 0 || html.includes(MAHO_SINK_MARKER)) return html;
  sanitizeDepth++;
  try {
    return sanitizeEmailHtml(html);
  } finally {
    sanitizeDepth--;
  }
};

export function sanitizeEmailHtml(html: string): string {
  if (!html) return "";

  return DOMPurify.sanitize(html, {
    ALLOWED_TAGS,
    ALLOWED_ATTR,
    // Allow inline base64 image data URIs (legitimate email attachments)
    ADD_DATA_URI_TAGS: ["img"],
    // Prevent DOM clobbering
    SANITIZE_DOM: true,
    // Return a string, not a DOM node
    RETURN_DOM: false,
    RETURN_DOM_FRAGMENT: false,
  });
}

/**
 * Tags that never belong in a rendered email: active content, nested browsing contexts,
 * document-level redirects, and form controls (credential phishing inside the reader).
 */
const EMAIL_DOCUMENT_FORBID_TAGS: string[] = [
  "script",
  "noscript",
  "iframe",
  "frame",
  "frameset",
  "object",
  "embed",
  "applet",
  "portal",
  "track",
  "base",
  "meta",
  "link",
  "form",
  "input",
  "button",
  "textarea",
  "select",
  "option",
  "dialog",
];

/**
 * Sanitizes a whole email HTML document for the sandboxed reader iframe. The iframe sandbox and
 * its CSP are the first layer; this is the second (F0): scripts, event handlers, `javascript:`
 * URLs, nested frames, `<base>`/`<meta>` and forms are removed, while the presentational markup
 * mail is built from (tables, `<style>`, `<font>`, `bgcolor`, `width` ...) is kept, unlike the
 * narrow allowlist of `sanitizeEmailHtml` used for quotes and signatures.
 */
export function sanitizeEmailDocumentHtml(html: string): string {
  if (!html) return "";
  sanitizeDepth++;
  try {
    return DOMPurify.sanitize(html, {
      WHOLE_DOCUMENT: true,
      FORBID_TAGS: EMAIL_DOCUMENT_FORBID_TAGS,
      FORBID_ATTR: ["formaction", "action", "srcdoc", "ping"],
      ADD_DATA_URI_TAGS: ["img"],
      SANITIZE_DOM: true,
      RETURN_DOM: false,
      RETURN_DOM_FRAGMENT: false,
    });
  } finally {
    sanitizeDepth--;
  }
}

/**
 * Single-pass variant of `sanitizeEmailDocumentHtml` that returns the sanitized
 * DOM `Document` directly (`RETURN_DOM: true`), allowing downstream passes
 * (tracker blocking, link safety, email linkification, CSP injection) to mutate
 * the same DOM tree in place before a single final serialization.
 */
export function sanitizeEmailDocumentToDom(html: string): Document {
  if (!html) {
    return new DOMParser().parseFromString(
      "<!DOCTYPE html><html><head></head><body></body></html>",
      "text/html",
    );
  }
  sanitizeDepth++;
  try {
    const rootEl = DOMPurify.sanitize(html, {
      WHOLE_DOCUMENT: true,
      FORBID_TAGS: EMAIL_DOCUMENT_FORBID_TAGS,
      FORBID_ATTR: ["formaction", "action", "srcdoc", "ping"],
      ADD_DATA_URI_TAGS: ["img"],
      SANITIZE_DOM: true,
      RETURN_DOM: true,
      RETURN_DOM_FRAGMENT: false,
    }) as unknown as HTMLElement | null;
    const ownerDoc = rootEl?.ownerDocument;
    if (ownerDoc && ownerDoc.documentElement) {
      return ownerDoc;
    }
    const fallback = new DOMParser().parseFromString(
      "<!DOCTYPE html><html><head></head><body></body></html>",
      "text/html",
    );
    if (rootEl) {
      fallback.replaceChild(
        fallback.importNode(rootEl, true),
        fallback.documentElement,
      );
    }
    return fallback;
  } finally {
    sanitizeDepth--;
  }
}
