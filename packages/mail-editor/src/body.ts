// The signature and the quote of a message body. Both are found again by their markers after the
// editor wrote the HTML anew.
import { sanitizeEmailHtml } from "../../mail-html/src/sanitizeHtml";
import { blockExternalResources } from "../../mail-html/src/trackerBlocker";

/** The attribution line above a quoted reply or forward. */
export type QuoteHeader = (date: string, from: string) => string;
/** The message that is answered or forwarded. */
export type QuoteSource = { original_from: string; original_date: string; original_body_text: string | null; original_body_html: string | null };
export type SignatureBody = { body_html: string; body_text: string };

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/\"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

export function plainTextToHtml(text: string): string {
  return escapeHtml(text).replace(/\n/g, "<br>");
}

export function buildQuoteText(ctx: QuoteSource | undefined, headerLine: QuoteHeader): string {
  if (!ctx) return "";

  const dateStr = new Date(ctx.original_date).toLocaleString();
  const header = `\n\n${headerLine(dateStr, ctx.original_from)}\n> `;
  const quoted = (ctx.original_body_text ?? "").replace(/\n/g, "\n> ");
  return header + quoted;
}

export function buildQuoteHtml(ctx: QuoteSource | undefined, headerLine: QuoteHeader): string {
  if (!ctx) return "";

  const dateStr = new Date(ctx.original_date).toLocaleString();
  // data-maho-quote marks the quote so signature edits can find it after the
  // rich-text editor re-serializes the body.
  const header = `<br><br><p data-maho-quote="true">${escapeHtml(headerLine(dateStr, ctx.original_from))}</p>`;
  const rawBody = ctx.original_body_html ?? plainTextToHtml(ctx.original_body_text ?? "");
  // The quote renders in the editor (TipTap Image) the moment compose opens: remote images and
  // tracking pixels would load there even when the reader blocked them (F5).
  const body = blockExternalResources(sanitizeEmailHtml(rawBody), { blockImages: true, blockTrackers: true }).html;
  return header + `<blockquote data-maho-quote="true">${body}</blockquote>`;
}

export function buildSignatureHtml(sig: SignatureBody): string {
  const safeBody = sanitizeEmailHtml(sig.body_html);
  return `<br><br><div data-maho-signature="true" class="email-signature">--<br>${safeBody}</div>`;
}

/**
 * The nodes of the blank-line separator that buildSignatureHtml/buildQuoteHtml
 * emit directly before a marked block: raw `<br><br>`, or the `<p><br><br></p>`
 * the editor normalizes it into. Returns [] when `node` is not preceded by one.
 */
function separatorBefore(node: Element): ChildNode[] {
  const nodes: ChildNode[] = [];
  let prev = node.previousSibling;
  while (prev && prev.nodeType === Node.TEXT_NODE && !prev.textContent?.trim()) {
    nodes.push(prev);
    prev = prev.previousSibling;
  }
  if (
    prev instanceof HTMLParagraphElement &&
    !prev.textContent?.trim() &&
    prev.children.length === 2 &&
    [...prev.children].every((child) => child.tagName === "BR")
  ) {
    return [...nodes, prev];
  }
  const second = prev;
  const first = second?.previousSibling ?? null;
  if (second instanceof HTMLBRElement && first instanceof HTMLBRElement) {
    return [...nodes, second, first];
  }
  return [];
}

/**
 * Swaps the signature in editor HTML by its structural markers instead of
 * exact string matching: once the rich-text editor normalizes the markup, the
 * originally inserted signature/quote strings no longer match verbatim.
 */
export function replaceSignatureHtml(html: string, signatureHtml: string, fallbackQuoteHtml: string): string {
  const doc = new DOMParser().parseFromString(`<body>${html}</body>`, "text/html");
  // Each marked block owns the separator emitted in front of it, so it is
  // removed (signature) or moved (quote) together with the block; otherwise
  // every swap leaves one more blank gap behind.
  doc.body.querySelectorAll("[data-maho-signature]").forEach((node) => {
    // A signature inside the quote belongs to the quoted sender (any mail
    // sent from Maho carries the marker) and must be quoted verbatim.
    if (node.closest("[data-maho-quote]")) return;
    // Drafts saved before the quote header became an isolating editor node
    // can hold the header inside the signature; it outlives the signature.
    node.after(...[...node.querySelectorAll("[data-maho-quote]")].filter((quote) => !quote.parentElement?.closest("[data-maho-quote]")));
    separatorBefore(node).forEach((sep) => sep.remove());
    node.remove();
  });
  const quoteStart = doc.body.querySelector("[data-maho-quote]");
  let userHtml: string;
  let quoteHtml: string;
  if (quoteStart) {
    const tail = doc.createElement("div");
    const quoteSeparator = separatorBefore(quoteStart).reverse();
    let node: ChildNode | null = quoteSeparator[0] ?? quoteStart;
    while (node) {
      const next: ChildNode | null = node.nextSibling;
      tail.appendChild(node);
      node = next;
    }
    userHtml = doc.body.innerHTML;
    quoteHtml = tail.innerHTML;
  } else {
    userHtml = fallbackQuoteHtml ? doc.body.innerHTML.replace(fallbackQuoteHtml, "") : doc.body.innerHTML;
    quoteHtml = fallbackQuoteHtml;
  }
  return userHtml + signatureHtml + quoteHtml;
}

export function buildSignatureText(sig: SignatureBody): string {
  return `\n\n--\n${sig.body_text}`;
}
