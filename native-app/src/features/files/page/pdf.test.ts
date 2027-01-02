import { emptyPage, last, LOOK, sent } from "./testing";

const SIDE = 616;
/** With 8 pixels on each side, a page of 300 by 400 points fits the screen at twice its size. */
const mockWords = ["a needle here", "nothing", "needle needle"];
const mockReference = { num: 7, gen: 0 };
let mockRenderCalls = 0;
let mockRenderError: Error | null = null;
let onIntersect: IntersectionObserverCallback | null = null;
let openedScroll: unknown;

jest.mock("pdf-worker", () => "", { virtual: true });
jest.mock("pdf-files", () => ({}), { virtual: true });
jest.mock("pdfjs-dist/legacy/build/pdf.mjs", () => {
  const page = (number: number) => ({
    rotate: 0,
    getViewport: ({ scale, rotation }: { scale: number; rotation: number }) => (rotation % 180 === 0 ? { width: 300 * scale, height: 400 * scale } : { width: 400 * scale, height: 300 * scale }),
    render: () => {
      mockRenderCalls += 1;
      const error = mockRenderError;
      mockRenderError = null;
      return { promise: error ? Promise.reject(error) : Promise.resolve(), cancel() {} };
    },
    streamTextContent: () => mockWords[number - 1],
    getTextContent: async () => ({ items: [{ str: mockWords[number - 1] }] }),
  });
  const pdf = {
    numPages: 3,
    getPage: async (number: number) => page(number),
    getOutline: async () => [{ title: "Start", dest: [0], items: [{ title: "End", dest: "end", items: [] }] }],
    getDestination: async () => [mockReference],
    getPageIndex: async () => 2,
  };
  return {
    GlobalWorkerOptions: {},
    getDocument: () => ({ promise: Promise.resolve(pdf) }),
    TextLayer: class {
      constructor(readonly mockGiven: { container: HTMLElement; textContentSource: string }) {}
      async render() {
        this.mockGiven.container.append(this.mockGiven.textContentSource);
      }
    },
  };
});

const command = (given: Parameters<NonNullable<typeof window.ferryxCommand>>[0]) => window.ferryxCommand!(given);
const box = (number: number) => document.querySelector<HTMLElement>(`[data-page="${number}"]`)!;
const scrolled = jest.fn();

/** Resolves with the next message of that kind. */
const told = <On extends NonNullable<(typeof sent)[number]>["on"]>(on: On) =>
  new Promise<NonNullable<ReturnType<typeof last<On>>>>((resolve) => {
    const before = window.ReactNativeWebView!.postMessage;
    window.ReactNativeWebView!.postMessage = (message) => {
      before(message);
      if (JSON.parse(message).on !== on) return;
      window.ReactNativeWebView!.postMessage = before;
      resolve(last(on)!);
    };
  });

beforeEach(async () => {
  emptyPage(SIDE);
  const high = (element: HTMLElement) => Number.parseFloat(element.style.height) || 0;
  Object.defineProperty(HTMLElement.prototype, "offsetHeight", { configurable: true, get(this: HTMLElement) { return high(this); } });
  Object.defineProperty(HTMLElement.prototype, "offsetTop", { configurable: true, get(this: HTMLElement) { return (Number(this.dataset.page) - 1) * high(this); } });
  mockRenderCalls = 0;
  window.IntersectionObserver = class {
    constructor(callback: IntersectionObserverCallback) {
      onIntersect = callback;
    }
    observe() {}
  } as unknown as typeof IntersectionObserver;
  window.scrollTo = scrolled as typeof window.scrollTo;
  URL.createObjectURL = () => "blob:worker";
  const script = document.createElement("script");
  script.id = "document";
  script.type = "application/json";
  script.textContent = JSON.stringify({ content: { kind: "pdf", name: "a.pdf", source: { url: "http://127.0.0.1:1/a" } }, look: LOOK });
  document.body.append(script);
  jest.resetModules();
  const outlined = told("outline");
  jest.requireActual("./pdf");
  await outlined;
  openedScroll = scrolled.mock.calls.at(-1)?.[0];
  scrolled.mockClear();
});

test("the contents of a PDF lead to the page of each section", () => {
  const headings = last("outline")!.headings;
  expect(headings.map(({ text, level }) => [text, level])).toEqual([["Start", 1], ["End", 2]]);
  command({ do: "jump", id: headings[1]!.id });
  expect(scrolled).toHaveBeenLastCalledWith({ top: 2 * 800 - 8 });
});

test("a PDF goes to a page, and no further than its last", () => {
  expect(last("pages")).toEqual({ on: "pages", number: 1, count: 3 });
  command({ do: "page", number: 2 });
  expect(scrolled).toHaveBeenLastCalledWith({ top: 800 - 8 });
  command({ do: "page", number: 9 });
  expect(scrolled).toHaveBeenLastCalledWith({ top: 2 * 800 - 8 });
});

test("a PDF zooms in, out and back to the width of the screen", () => {
  expect(box(1).style.width).toBe("600px");
  command({ do: "zoom", to: "in" });
  expect(box(1).style.width).toBe("750px");
  command({ do: "zoom", to: "out" });
  command({ do: "zoom", to: "out" });
  expect(box(3).style.width).toBe("480px");
  command({ do: "zoom", to: "fit" });
  expect(box(1).style.width).toBe("600px");
});

test("a turned PDF fits the width with its other side", () => {
  command({ do: "rotate" });
  expect([box(1).style.width, box(1).style.height]).toEqual(["600px", "450px"]);
  command({ do: "rotate" });
  expect([box(1).style.width, box(1).style.height]).toEqual(["600px", "800px"]);
});

test("the search of a PDF steps through the matches of all pages and around", async () => {
  const find = async (step: -1 | 0 | 1) => {
    const answer = told("found");
    command({ do: "find", query: "needle", step });
    return answer;
  };
  expect(await find(0)).toMatchObject({ count: 3, index: 1 });
  expect(await find(1)).toMatchObject({ count: 3, index: 2 });
  expect(await find(1)).toMatchObject({ count: 3, index: 3 });
  expect(await find(1)).toMatchObject({ count: 3, index: 1 });
  expect(await find(-1)).toMatchObject({ count: 3, index: 3 });
});

test("opening a PDF scrolls to the top instead of dividing by zero height", () => {
  expect(openedScroll).toEqual({ top: 0 });
});

test("a failed PDF page draw is evicted so a later draw retries", async () => {
  mockRenderError = new Error("transient");
  const entry = { target: box(1), isIntersecting: true } as IntersectionObserverEntry;
  onIntersect!([entry], {} as IntersectionObserver);
  for (let i = 0; i < 6; i++) await Promise.resolve();
  expect(mockRenderCalls).toBe(1);
  onIntersect!([entry], {} as IntersectionObserver);
  for (let i = 0; i < 6; i++) await Promise.resolve();
  expect(mockRenderCalls).toBe(2);
});
