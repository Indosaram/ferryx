// Entry of the page that shows PDF files.
import { getDocument, GlobalWorkerOptions, type PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
import worker from "pdf-worker";

import { fromBase64 } from "../../../../../ui/src/lib/previewAssets";

import type { Heading, PageSource } from "../protocol";
import { send, start, type View } from "./bridge";
import { h } from "./dom";
import { CarriedFiles } from "./pdfFiles";
import { pdfFinder } from "./pdfFind";
import { PdfPage } from "./pdfPage";

const STEP = 1.25;
const WIDEST = 5;
const RANGE = 256 * 1024;
const GAP = 8;

type OutlineNode = Awaited<ReturnType<PDFDocumentProxy["getOutline"]>>[number];
const isReference = (value: unknown): value is { num: number; gen: number } => typeof value === "object" && value !== null && "num" in value && "gen" in value;

GlobalWorkerOptions.workerSrc = URL.createObjectURL(new Blob([worker], { type: "text/javascript" }));

function load(source: PageSource): Promise<PDFDocumentProxy> {
  return getDocument({
    ...("url" in source ? { url: source.url, rangeChunkSize: RANGE, disableAutoFetch: true } : { data: fromBase64(source.base64) }),
    BinaryDataFactory: CarriedFiles,
    useWorkerFetch: false,
    // Fonts of the phone stand in for the ones a file only names.
    useSystemFonts: true,
    enableXfa: false,
  }).promise;
}

async function open(document: PDFDocumentProxy, root: HTMLElement): Promise<View> {
  const pages = Array.from({ length: document.numPages }, (_, index) => new PdfPage(document, index + 1));
  const first = await pages[0]?.size(0);
  if (!first) throw new Error("the file has no pages");
  let size = first;
  let turn = 0;
  let zoom = 1;
  let current = 1;
  const near = new Set<PdfPage>();
  const drawn = new Map<PdfPage, Promise<void>>();
  const fitting = () => (root.clientWidth - 2 * GAP) / size.width;
  const draw = (page: PdfPage): Promise<void> => {
    const existing = drawn.get(page);
    if (existing) return existing;
    const drawing = page.draw(fitting() * zoom, turn);
    drawn.set(page, drawing);
    void drawing.catch(() => {
      if (drawn.get(page) === drawing) drawn.delete(page);
    });
    return drawing;
  };

  root.classList.add("pdf");
  root.append(...pages.map((page) => page.element));
  const byElement = new Map(pages.map((page) => [page.element as Element, page]));

  /** Lays all pages out for a new size and keeps the place the person was reading. */
  const layout = () => {
    const before = pages[current - 1]?.element.getBoundingClientRect();
    const into = before && before.height > 0 ? -before.top / before.height : 0;
    const scale = fitting() * zoom;
    for (const page of pages) {
      page.clear();
      page.resize(size.width * scale, size.height * scale);
    }
    drawn.clear();
    for (const page of near) void draw(page).catch(() => {});
    const now = pages[current - 1]?.element;
    if (now) scrollTo({ top: now.offsetTop + into * now.offsetHeight });
    finder.remark();
  };

  const go = (number: number) => {
    const page = pages[Math.min(Math.max(number, 1), pages.length) - 1];
    if (!page) return;
    scrollTo({ top: page.element.offsetTop - GAP });
  };
  const finder = pdfFinder(pages, async (number) => {
    const page = pages[number - 1];
    if (!page) return;
    await draw(page);
    await page.text;
  });

  const observer = new IntersectionObserver((entries) => {
    for (const { target, isIntersecting } of entries) {
      const page = byElement.get(target);
      if (!page) continue;
      if (isIntersecting) {
        near.add(page);
        void draw(page).catch(() => {});
      } else if (near.delete(page)) {
        drawn.delete(page);
        page.clear();
        page.resize(size.width * fitting() * zoom, size.height * fitting() * zoom);
      }
    }
  }, { rootMargin: "100% 0px" });
  for (const page of pages) observer.observe(page.element);

  const tell = () => send({ on: "pages", number: current, count: pages.length });
  let asked = false;
  addEventListener("scroll", () => {
    if (asked) return;
    asked = true;
    requestAnimationFrame(() => {
      asked = false;
      const middle = innerHeight / 2;
      const number = pages.findIndex((page) => page.element.getBoundingClientRect().bottom + GAP >= middle) + 1 || pages.length;
      if (number === current) return;
      current = number;
      tell();
    });
  }, { passive: true });

  let width = root.clientWidth;
  new ResizeObserver(() => {
    if (root.clientWidth === width) return;
    width = root.clientWidth;
    layout();
  }).observe(root);

  layout();
  tell();
  const targets = new Map<string, number>();
  void outline(document, targets).then((headings) => send({ on: "outline", headings })).catch(() => {});
  return {
    find: finder.find,
    page: ({ number }) => go(number),
    jump: ({ id }) => go(targets.get(id) ?? current),
    rotate() {
      turn = (turn + 90) % 360;
      size = turn % 180 === 0 ? first : { width: first.height, height: first.width };
      layout();
    },
    zoom({ to }) {
      if (to === "in") zoom = Math.min(WIDEST, zoom * STEP);
      else if (to === "out") zoom = Math.max(0.5, zoom / STEP);
      else zoom = to === "fit" ? 1 : 96 / 72 / fitting();
      layout();
    },
  };
}

export async function outline(document: PDFDocumentProxy, targets: Map<string, number>): Promise<Heading[]> {
  const headings: Heading[] = [];
  const walk = async (nodes: readonly OutlineNode[], level: number): Promise<void> => {
    for (const node of nodes) {
      try {
        const target = typeof node.dest === "string" ? await document.getDestination(node.dest) : node.dest;
        const page: unknown = target?.[0];
        const number = isReference(page) ? (await document.getPageIndex(page)) + 1 : typeof page === "number" ? page + 1 : null;
        if (number !== null) {
          const id = `outline-${headings.length}`;
          targets.set(id, number);
          headings.push({ id, text: node.title, level });
        }
      } catch {
        // A broken outline destination must not fail the rest of the outline or the document.
      }
      await walk(node.items, level + 1);
    }
  };
  await walk((await document.getOutline()) ?? [], 1);
  return headings;
}

start((content, root) => {
  if (content.kind !== "pdf") throw new Error("this page shows PDF files only");
  let view: View = {};
  const waiting: (() => void)[] = [];
  const later = <Command>(pick: (view: View) => ((command: Command) => void) | undefined) => (command: Command) => {
    const run = () => pick(view)?.(command);
    if (Object.keys(view).length > 0) run();
    else waiting.push(run);
  };
  root.append(h("div", { class: "pdf-opening", role: "status" }));
  load(content.source).then(async (document) => {
    root.replaceChildren();
    view = await open(document, root);
    for (const run of waiting) run();
  }).catch((error: unknown) => {
    const locked = error instanceof Error && error.name === "PasswordException";
    send({ on: "failed", what: locked ? "password" : "file", detail: String(error) });
  });
  return {
    find: later((v) => v.find),
    page: later((v) => v.page),
    jump: later((v) => v.jump),
    rotate: later((v) => v.rotate),
    zoom: later((v) => v.zoom),
  };
});
