import { send, type View } from "./bridge";
import { mark, rangesOf, reveal } from "./find";
import type { PdfPage } from "./pdfPage";

interface Hit {
  page: number;
  /** Which match of its page. */
  nth: number;
}

/** Searches the whole document, page by page, and draws the page of a match before marking it. */
export function pdfFinder(pages: readonly PdfPage[], show: (page: number) => Promise<void>): { find: NonNullable<View["find"]>; remark(): void } {
  const words: (Promise<string> | undefined)[] = [];
  let query = "";
  let hits: Hit[] = [];
  let index = 0;
  let search = 0;

  const tell = () => send({ on: "found", query, count: hits.length, index: hits.length > 0 ? index + 1 : 0, more: false });

  async function collect(mine: number): Promise<void> {
    const wanted = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "giu");
    const found: Hit[] = [];
    for (const [at, page] of pages.entries()) {
      let text: string;
      try {
        text = await (words[at] ??= page.words());
      } catch {
        delete words[at];
        if (mine !== search) return;
        continue;
      }
      if (mine !== search) return;
      const count = [...text.matchAll(wanted)].length;
      for (let nth = 0; nth < count; nth += 1) found.push({ page: at, nth });
    }
    hits = found;
  }

  async function point(mine: number): Promise<void> {
    const hit = hits[index];
    tell();
    if (!hit) return mark([], undefined);
    await show(hit.page + 1);
    if (mine !== search) return;
    const layer = pages[hit.page]?.element.querySelector(".textLayer");
    if (!layer) return;
    const { ranges } = rangesOf(layer, query);
    mark(ranges, ranges[hit.nth]);
    const range = ranges[hit.nth];
    if (range) reveal(range);
  }

  const run = async (next: string, step: number) => {
    const mine = (search += 1);
    if (next !== query || step === 0) {
      query = next;
      hits = [];
      index = 0;
      if (query !== "") await collect(mine);
    } else if (hits.length > 0) {
      index = (index + step + hits.length) % hits.length;
    }
    if (mine === search) await point(mine);
  };

  return {
    find: (command) => void run(command.query, command.step).catch(() => {}),
    /** A page that was drawn anew lost its marks. */
    remark() {
      if (query !== "" && hits.length > 0) void point(search).catch(() => {});
    },
  };
}
