import { send, type View } from "./bridge";

/** More ranges than this cost more than they help; the count then shows a plus. */
const MOST = 2000;
const BLOCKS = "p,li,h1,h2,h3,h4,h5,h6,td,th,pre,.line,dt,dd,summary,.textLayer";

interface Search {
  query: string;
  ranges: Range[];
  index: number;
  more: boolean;
}

const escaped = (query: string) => query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** The text of one block may be split over many elements, such as the colors of a line of code. */
function blocksOf(root: Element): Map<Element, Text[]> {
  const blocks = new Map<Element, Text[]>();
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const text = node as Text;
    const parent = text.parentElement;
    if (!parent || parent.closest("button,[hidden],annotation,math")) continue;
    const block = parent.closest(BLOCKS) ?? root;
    const texts = blocks.get(block);
    if (texts) texts.push(text);
    else blocks.set(block, [text]);
  }
  return blocks;
}

function point(texts: readonly Text[], offset: number, atEnd: boolean): [Text, number] | null {
  let rest = offset;
  for (const text of texts) {
    if (atEnd ? rest <= text.length : rest < text.length) return [text, rest];
    rest -= text.length;
  }
  return null;
}

export function rangesOf(root: Element, query: string, most = MOST): { ranges: Range[]; more: boolean } {
  const ranges: Range[] = [];
  const pattern = new RegExp(escaped(query), "giu");
  for (const texts of blocksOf(root).values()) {
    for (const match of texts.map((text) => text.data).join("").matchAll(pattern)) {
      if (ranges.length === most) return { ranges, more: true };
      const from = point(texts, match.index, false);
      const to = point(texts, match.index + match[0].length, true);
      if (!from || !to) continue;
      const range = document.createRange();
      range.setStart(...from);
      range.setEnd(...to);
      ranges.push(range);
    }
  }
  return { ranges, more: false };
}

/** Marks without touching the document. WebViews too old for it select the current match instead. */
export function mark(ranges: readonly Range[], current: Range | undefined): void {
  if (typeof Highlight === "function" && "highlights" in CSS) {
    CSS.highlights.set("match", new Highlight(...ranges));
    CSS.highlights.set("current-match", current ? new Highlight(current) : new Highlight());
  } else if (current) {
    const selection = getSelection();
    selection?.removeAllRanges();
    selection?.addRange(current);
  }
}

export function reveal(range: Range): void {
  const holder = range.startContainer.parentElement;
  // First the block, which makes a skipped part of a long file lay out, then the match itself.
  holder?.scrollIntoView({ block: "center", inline: "nearest" });
  const { top, bottom } = range.getBoundingClientRect();
  if (top < 0 || bottom > innerHeight) scrollBy({ top: top - innerHeight / 2 });
}

/** Find in page over everything inside `root`. */
export function finder(root: HTMLElement): { find: NonNullable<View["find"]>; refresh(): void } {
  let search: Search = { query: "", ranges: [], index: 0, more: false };
  const tell = () => {
    const current = search.ranges[search.index];
    mark(search.ranges, current);
    if (current) reveal(current);
    send({ on: "found", query: search.query, count: search.ranges.length, index: current ? search.index + 1 : 0, more: search.more });
  };
  const look = (query: string) => {
    search = { query, index: 0, ...(query === "" ? { ranges: [], more: false } : rangesOf(root, query)) };
  };
  return {
    find({ query, step }) {
      if (query !== search.query || step === 0) look(query);
      else if (search.ranges.length > 0) search.index = (search.index + step + search.ranges.length) % search.ranges.length;
      tell();
    },
    /** After the document changed by itself, such as shown outputs. */
    refresh() {
      if (search.query === "") return;
      look(search.query);
      tell();
    },
  };
}
