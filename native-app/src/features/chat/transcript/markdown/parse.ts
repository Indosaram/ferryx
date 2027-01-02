import type { Nodes, Root, RootContent } from "mdast";
import { fromMarkdown } from "mdast-util-from-markdown";
import { gfmFromMarkdown } from "mdast-util-gfm";
import { mathFromMarkdown } from "mdast-util-math";
import { gfm } from "micromark-extension-gfm";
import { math } from "micromark-extension-math";

const KEPT = 400;
const kept = new Map<string, Root>();

/** Reads a piece of markdown; what was read last is at hand when its row comes back. A text that still grows is not kept. */
export function parseMarkdown(text: string, keep = true): Root {
  const known = kept.get(text);
  if (known) {
    kept.delete(text);
    kept.set(text, known);
    return known;
  }
  const root = fromMarkdown(text, { extensions: [gfm(), math()], mdastExtensions: [gfmFromMarkdown(), mathFromMarkdown()] });
  if (!keep) return root;
  kept.set(text, root);
  if (kept.size > KEPT) kept.delete(kept.keys().next().value!);
  return root;
}

const hasMath = (node: Nodes): boolean => node.type === "math" || node.type === "inlineMath" || ("children" in node && (node.children as Nodes[]).some(hasMath));

export type Section = { readonly kind: "node"; readonly node: RootContent } | { readonly kind: "math"; readonly text: string };

/** The blocks of a text. Those with a formula in them are kept as text, joined, for the page that draws formulas. */
export function sectionsOf(text: string, drawsMath: boolean, keep = true): readonly Section[] {
  const sections: Section[] = [];
  for (const node of parseMarkdown(text, keep).children) {
    if (!drawsMath || !hasMath(node)) {
      sections.push({ kind: "node", node });
      continue;
    }
    const source = text.slice(node.position!.start.offset, node.position!.end.offset);
    const last = sections.at(-1);
    if (last?.kind === "math") sections[sections.length - 1] = { kind: "math", text: `${last.text}\n\n${source}` };
    else sections.push({ kind: "math", text: source });
  }
  return sections;
}

export const plainText = (node: Nodes): string => ("value" in node ? node.value : node.type === "break" ? "\n" : node.type === "image" ? (node.alt ?? "") : "children" in node ? (node.children as Nodes[]).map(plainText).join("") : "");
