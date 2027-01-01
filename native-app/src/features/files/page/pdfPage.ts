import { type PDFDocumentProxy, type PDFPageProxy, type RenderTask, TextLayer } from "pdfjs-dist/legacy/build/pdf.mjs";

import { h } from "./dom";

/** Phones stop drawing canvases far larger than this. */
const MOST_PIXELS = 12_000_000;

/** One page: an empty box of the right size until it nears the screen. */
export class PdfPage {
  readonly element: HTMLElement;
  /** Done when the text can be searched. */
  text: Promise<void> | null = null;
  readonly #document: PDFDocumentProxy;
  readonly #number: number;
  #page: PDFPageProxy | null = null;
  #task: RenderTask | null = null;
  #drawing = 0;

  constructor(document: PDFDocumentProxy, number: number) {
    this.#document = document;
    this.#number = number;
    this.element = h("section", { class: "pdf-page", "data-page": String(number), "aria-label": String(number) });
  }

  resize(width: number, height: number): void {
    this.element.style.width = `${width}px`;
    this.element.style.height = `${height}px`;
  }

  async size(turn: number): Promise<{ width: number; height: number }> {
    this.#page ??= await this.#document.getPage(this.#number);
    const { width, height } = this.#page.getViewport({ scale: 1, rotation: (this.#page.rotate + turn) % 360 });
    return { width, height };
  }

  async draw(scale: number, turn: number): Promise<void> {
    this.clear();
    const drawing = this.#drawing;
    const { width, height } = await this.size(turn);
    const page = this.#page;
    if (!page || drawing !== this.#drawing) return;
    this.resize(width * scale, height * scale);
    const viewport = page.getViewport({ scale, rotation: (page.rotate + turn) % 360 });
    const sharp = Math.min(devicePixelRatio, Math.sqrt(MOST_PIXELS / (viewport.width * viewport.height)));
    const canvas = h("canvas", { "aria-hidden": "true" });
    canvas.width = Math.floor(viewport.width * sharp);
    canvas.height = Math.floor(viewport.height * sharp);
    const layer = h("div", { class: "textLayer" });
    layer.style.setProperty("--total-scale-factor", String(scale));
    this.element.replaceChildren(canvas, layer);
    this.#task = page.render({ canvas, viewport, transform: sharp === 1 ? undefined : [sharp, 0, 0, sharp, 0, 0] });
    this.text = new TextLayer({ textContentSource: page.streamTextContent(), container: layer, viewport }).render().then(() => undefined);
    const ended = (error: unknown) => {
      // Scrolling past a page ends its drawing; that is no failure.
      if (!(error instanceof Error && /^(RenderingCancelled|Abort)/.test(error.name))) throw error;
    };
    await Promise.all([this.#task.promise.catch(ended), this.text.catch(ended)]);
  }

  clear(): void {
    this.#drawing += 1;
    this.#task?.cancel();
    this.#task = null;
    this.text = null;
    // Gives the memory of the canvas back at once instead of when the collector gets to it.
    const canvas = this.element.querySelector("canvas");
    if (canvas) canvas.width = canvas.height = 0;
    this.element.replaceChildren();
  }

  async words(): Promise<string> {
    this.#page ??= await this.#document.getPage(this.#number);
    const { items } = await this.#page.getTextContent();
    return items.map((item) => ("str" in item ? item.str : "")).join("");
  }
}
