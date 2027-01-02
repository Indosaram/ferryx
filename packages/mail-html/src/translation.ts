import { sanitizeEmailDocumentToDom } from "./sanitizeHtml";

/** The text a reader sees, piece by piece and in order. */
function textNodes(doc: Document): Text[] {
  const walker = doc.createTreeWalker(doc.body, NodeFilter.SHOW_TEXT, {
    acceptNode: (node) =>
      node.nodeValue?.trim() && node.parentElement?.closest("style, script") === null ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_REJECT,
  });
  const nodes: Text[] = [];
  for (let node = walker.nextNode(); node; node = walker.nextNode()) nodes.push(node as Text);
  return nodes;
}

export function translatableSegments(html: string): string[] {
  return textNodes(sanitizeEmailDocumentToDom(html)).map((node) => node.data.trim());
}

/** `html` with each of its pieces of text replaced; everything else, such as its layout, stays. */
export function withTranslation(html: string, segments: readonly string[]): string {
  const doc = sanitizeEmailDocumentToDom(html);
  const nodes = textNodes(doc);
  if (nodes.length !== segments.length) throw new Error(`${segments.length} translations for ${nodes.length} pieces of text`);
  nodes.forEach((node, index) => {
    // Translators drop the spaces that separate a piece from the word beside it.
    const { data } = node;
    const start = data.length - data.trimStart().length;
    node.data = data.slice(0, start) + segments[index] + data.slice(data.trimEnd().length);
  });
  return doc.documentElement.outerHTML;
}
