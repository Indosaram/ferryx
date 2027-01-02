import type { PageEvent, PageLook, PageWords } from "../protocol";

const WORDS: PageWords = {
  imageFailed: "No picture",
  input: "In",
  output: "Out",
  showOutput: "Show output",
  hideOutput: "Hide output",
  copyCode: "Copy code",
  expandImage: "Expand",
  closeImage: "Close",
  copyRow: "Copy row",
  sortColumn: "Sort by",
  resizeColumn: "Resize",
  rowNumber: "Row",
};
export const LOOK: PageLook = { scheme: "light", colors: {}, fontSize: 17, bottomInset: 0, words: WORDS };

/** What the page told the app, in order. */
export const sent: PageEvent[] = [];
export const last = <On extends PageEvent["on"]>(on: On) => sent.filter((event): event is Extract<PageEvent, { on: On }> => event.on === on).at(-1);

/** An empty page. jsdom lays nothing out, so every box is `side` pixels wide and high. */
export function emptyPage(side: number): HTMLElement {
  sent.length = 0;
  window.ReactNativeWebView = { postMessage: (message) => sent.push(JSON.parse(message)) };
  for (const name of ["clientWidth", "clientHeight"]) Object.defineProperty(Element.prototype, name, { configurable: true, get: () => side });
  Element.prototype.scrollIntoView = jest.fn();
  Element.prototype.setPointerCapture = jest.fn();
  Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 1, 1);
  window.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  const root = document.createElement("main");
  root.id = "root";
  document.body.replaceChildren(root);
  return root;
}

/** A finger or a mouse button at a place; jsdom knows no pointer events of its own. */
export const pointer = (target: Element, type: string, clientX: number, clientY = 0) =>
  target.dispatchEvent(Object.assign(new MouseEvent(type, { bubbles: true, cancelable: true, clientX, clientY }), { pointerId: 1 }));
