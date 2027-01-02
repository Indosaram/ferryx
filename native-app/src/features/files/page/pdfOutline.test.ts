import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";

const mockStart = jest.fn();
const mockSend = jest.fn();
jest.mock("pdf-worker", () => "", { virtual: true });
jest.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  getDocument: jest.fn(),
  GlobalWorkerOptions: { workerSrc: "" },
}));
jest.mock("./bridge", () => ({ start: (...args: unknown[]) => mockStart(...args), send: (...args: unknown[]) => mockSend(...args) }));
jest.mock("./pdfFiles", () => ({ CarriedFiles: class {} }));
jest.mock("./pdfFind", () => ({ pdfFinder: jest.fn() }));
jest.mock("./pdfPage", () => ({ PdfPage: class {} }));

const originalCreateObjectURL = URL.createObjectURL;

beforeAll(() => {
  if (typeof URL.createObjectURL !== "function") {
    Object.defineProperty(URL, "createObjectURL", { value: () => "blob:mock", configurable: true, writable: true });
  }
});

afterAll(() => {
  if (originalCreateObjectURL === undefined) {
    delete (URL as { createObjectURL?: unknown }).createObjectURL;
  }
});

test("a broken outline destination is skipped instead of rejecting the whole outline", async () => {
  const { outline } = await import("./pdf");
  const doc = {
    getOutline: async () => [
      { title: "Broken", dest: [{ num: 99, gen: 0 }], items: [] },
      { title: "Valid", dest: [{ num: 1, gen: 0 }], items: [] },
    ],
    getDestination: async () => null,
    getPageIndex: async (ref: { num: number }) => {
      if (ref.num === 99) throw new Error("dangling reference");
      return 0;
    },
  } as unknown as PDFDocumentProxy;
  const targets = new Map<string, number>();
  const headings = await outline(doc, targets);
  expect(headings).toEqual([{ id: "outline-0", text: "Valid", level: 1 }]);
  expect(targets.get("outline-0")).toBe(1);
});
