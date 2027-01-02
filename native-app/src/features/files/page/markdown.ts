import rehypeKatex from "rehype-katex";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import remarkParse from "remark-parse";
import remarkRehype from "remark-rehype";
import { unified } from "unified";

import { markdownTextHasMath, remarkCjkStrong, remarkStrictDollars } from "../../../../../ui/src/components/markdown/remarkSyntax";
import { classifyAssetReference } from "../../../../../ui/src/lib/previewAssets";
import { previewAnchorId, remarkLiteralHtml } from "../../../../../ui/src/lib/previewMarkdown";

import type { Heading } from "../protocol";
import { button, h } from "./dom";
import { openLinksInApp, readAsset, send, type View, words } from "./bridge";
import { finder } from "./find";
import { openLightbox } from "./lightbox";
import { codeBlock } from "./text";

/** What the tree of a parsed document holds; raw HTML was turned into text before. */
type Hast = { type: string; tagName?: string; value?: string; properties?: Record<string, unknown>; children?: Hast[] };

const MATH = "http://www.w3.org/1998/Math/MathML";
/** Nothing else is ever created, whatever a plugin puts into the tree. */
const TAGS = new Set(
  "a,blockquote,br,code,del,div,em,h1,h2,h3,h4,h5,h6,hr,img,input,li,ol,p,pre,section,span,strong,sup,table,tbody,td,th,thead,tr,ul".split(","),
);
const MATH_TAGS = new Set(
  "math,semantics,mrow,mi,mn,mo,ms,mtext,mspace,msup,msub,msubsup,mfrac,mroot,msqrt,mstyle,merror,mpadded,mphantom,munder,mover,munderover,mtable,mtr,mtd,mmultiscripts,mprescripts,none,menclose".split(","),
);
const ATTRIBUTES = new Map([["className", "class"], ["start", "start"], ["colSpan", "colspan"], ["align", "align"]]);
const MATH_ATTRIBUTES = /^(display|mathvariant|stretchy|fence|separator|accent|accentunder|columnalign|columnspacing|rowspacing|displaystyle|scriptlevel|linethickness|width|height|depth|lspace|rspace|minsize|maxsize|movablelimits|columnlines|rowlines|notation|encoding)$/;

const parse = (text: string): Hast => {
  const base = unified().use(remarkParse).use(remarkGfm, { singleTilde: false }).use(remarkCjkStrong).use(remarkLiteralHtml);
  const processor = markdownTextHasMath(text)
    ? base.use(remarkMath).use(remarkStrictDollars).use(remarkRehype).use(rehypeKatex, { output: "mathml", strict: false })
    : base.use(remarkRehype);
  return processor.runSync(processor.parse(text)) as Hast;
};

const textOf = (node: Hast): string => node.value ?? (node.children ?? []).map(textOf).join("");

/** Draws markdown into `root`; `ids` keeps heading ids unique over several documents of a page. */
export function drawMarkdown(text: string, root: HTMLElement, ids: Map<string, number>): Heading[] {
  const headings: Heading[] = [];

  function add(parent: Element, node: Hast): void {
    if (node.type === "text") return void parent.append(node.value ?? "");
    const tag = node.tagName ?? "";
    if (parent.namespaceURI === MATH || tag === "math") return addMath(parent, node, tag);
    if (!TAGS.has(tag)) return addAll(parent, node);
    if (tag === "img") return void parent.append(image(String(node.properties?.src ?? ""), String(node.properties?.alt ?? "")));
    if (tag === "pre") return void parent.append(code(node));
    const element = document.createElement(tag);
    for (const [name, value] of Object.entries(node.properties ?? {})) {
      const attribute = ATTRIBUTES.get(name);
      if (attribute) element.setAttribute(attribute, Array.isArray(value) ? value.join(" ") : String(value));
    }
    if (element instanceof HTMLInputElement) {
      element.type = "checkbox";
      element.disabled = true;
      element.checked = node.properties?.checked === true;
    }
    if (tag === "a") {
      const href = String(node.properties?.href ?? "");
      const target = classifyAssetReference(href);
      if (target.kind === "fragment") element.setAttribute("href", `#${target.id}`);
      else if (target.kind !== "unsafe" && target.kind !== "inline") element.setAttribute("href", href);
      else if (/^mailto:/i.test(href)) element.setAttribute("href", href);
    }
    if (/^h[1-6]$/.test(tag)) {
      const title = textOf(node);
      const plain = previewAnchorId(title);
      const before = ids.get(plain) ?? 0;
      ids.set(plain, before + 1);
      element.id = before === 0 ? plain : `${plain}-${before}`;
      headings.push({ id: element.id, text: title, level: Number(tag[1]) });
    } else if (typeof node.properties?.id === "string") {
      element.id = previewAnchorId(node.properties.id);
    }
    addAll(element, node);
    parent.append(tag === "table" ? h("div", { class: "scrolls" }, element) : element);
  }

  function addAll(parent: Element, node: Hast): void {
    for (const child of node.children ?? []) add(parent, child);
  }

  function addMath(parent: Element, node: Hast, tag: string): void {
    // The source of a formula, which screen readers would read a second time.
    if (!MATH_TAGS.has(tag)) return;
    const element = document.createElementNS(MATH, tag);
    for (const [name, value] of Object.entries(node.properties ?? {})) if (MATH_ATTRIBUTES.test(name)) element.setAttribute(name, String(value));
    addAll(element, node);
    parent.append(element);
  }

  addAll(root, parse(text));
  return headings;
}

function code(node: Hast): HTMLElement {
  const inner = node.children?.[0];
  const names = inner?.properties?.className;
  const language = Array.isArray(names) ? String(names[0] ?? "").replace(/^language-/, "") : "";
  const source = textOf(node).replace(/\n$/, "");
  return h(
    "div",
    { class: "fence" },
    button(words().copyCode, "copy", () => send({ on: "copy", text: source, what: "code" }), words().copyCode),
    codeBlock(source, language || null, false).code,
  );
}

function image(src: string, alt: string): HTMLElement {
  const picture = h("img", { alt });
  const holder = button(`${words().expandImage}${alt && `: ${alt}`}`, "picture", () => { if (picture.src) openLightbox(picture.src, alt); }, picture);
  const fail = (reason: string) => holder.replaceWith(h("span", { class: "note", role: "note" }, `${words().imageFailed} ${alt || src}${reason && ` (${reason})`}`));
  const { kind } = classifyAssetReference(src);
  picture.addEventListener("error", () => fail(""));
  if (kind === "local") {
    readAsset([src]).then(
      (asset) => void (picture.src = `data:${asset.mediaType};base64,${asset.base64}`),
      (error: Error) => fail(error.message),
    );
  } else if (kind === "remote" || /^data:image\//i.test(src)) {
    picture.src = src;
  } else {
    queueMicrotask(() => fail(""));
  }
  return holder;
}

export function openMarkdown(text: string, root: HTMLElement): View {
  const article = h("article", { class: "prose" });
  root.append(article);
  const headings = drawMarkdown(text, article, new Map());
  openLinksInApp(article);
  send({ on: "outline", headings });
  return { find: finder(article).find, jump: ({ id }) => Array.from(article.querySelectorAll("[id]")).find((el) => el.id === id)?.scrollIntoView({ block: "start" }) };
}
