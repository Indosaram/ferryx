import { pdfFinder } from "./pdfFind";
import type { PdfPage } from "./pdfPage";

const mockSend = jest.fn();
jest.mock("./bridge", () => ({ send: (...args: unknown[]) => mockSend(...args) }));
jest.mock("./find", () => ({ mark: jest.fn(), rangesOf: jest.fn(() => ({ ranges: [], more: false })), reveal: jest.fn() }));

const flush = () => Promise.resolve().then(() => Promise.resolve());

test("a transient page read failure does not break search or poison the cache", async () => {
  mockSend.mockClear();
  let attempts = 0;
  const pages = [
    {
      element: { querySelector: () => null } as unknown as HTMLElement,
      words: jest.fn(async () => {
        attempts += 1;
        if (attempts === 1) throw new Error("range failed");
        return "needle";
      }),
    },
    {
      element: { querySelector: () => null } as unknown as HTMLElement,
      words: jest.fn(async () => "needle"),
    },
  ] as unknown as PdfPage[];

  const finder = pdfFinder(pages, async () => {});
  finder.find({ do: "find", query: "needle", step: 0 });
  await flush();
  await flush();
  expect(mockSend).toHaveBeenLastCalledWith({ on: "found", query: "needle", count: 1, index: 1, more: false });

  finder.find({ do: "find", query: "needle", step: 0 });
  await flush();
  await flush();
  expect(mockSend).toHaveBeenLastCalledWith({ on: "found", query: "needle", count: 2, index: 1, more: false });
});
