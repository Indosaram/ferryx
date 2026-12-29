import "@testing-library/jest-dom/vitest";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen } from "@testing-library/react";
import type { ReferenceImageRef, ReferenceImageResponse } from "./referenceTypes";
import { useReferenceImageCache } from "./useReferenceImageCache";

const refs = (from: number, to: number): string[] =>
  Array.from({ length: to - from }, (_, index) => `img-${from + index}`);

function Gallery({
  shown,
  loadImage,
}: {
  shown: readonly string[];
  loadImage: (image: ReferenceImageRef) => Promise<ReferenceImageResponse | null>;
}) {
  const resolve = useReferenceImageCache({ enabled: true, targetKey: "pane", loadImage });
  return (
    <>
      {shown.map((ref) => {
        const src = resolve({ ref, mediaType: "image/png" });
        return src === null ? <span key={ref} data-testid="blank" /> : <img key={ref} alt={ref} src={src} />;
      })}
    </>
  );
}

describe("useReferenceImageCache", () => {
  const createObjectURL = URL.createObjectURL;
  const revokeObjectURL = URL.revokeObjectURL;
  const revoked = vi.fn<(url: string) => void>();
  /** Loads the test has not answered yet, in request order. */
  let waiting: Array<() => void>;
  const loadImage = vi.fn(
    (_image: ReferenceImageRef) =>
      new Promise<ReferenceImageResponse | null>((resolve) => {
        waiting.push(() => resolve({ mediaType: "image/png", contentBase64: "AA==", byteLength: 1 }));
      }),
  );
  const answerNext = () => act(async () => waiting.shift()?.());

  beforeEach(() => {
    let created = 0;
    waiting = [];
    loadImage.mockClear();
    revoked.mockClear();
    URL.createObjectURL = () => `blob:${created++}`;
    URL.revokeObjectURL = revoked;
  });
  afterEach(() => {
    cleanup();
    URL.createObjectURL = createObjectURL;
    URL.revokeObjectURL = revokeObjectURL;
  });

  it("loads each image once when more than the cache bound are on screen", async () => {
    render(<Gallery shown={refs(0, 33)} loadImage={loadImage} />);
    for (let answered = 0; answered < 33; answered += 1) await answerNext();

    expect(loadImage).toHaveBeenCalledTimes(33);
    expect(screen.getAllByRole("img")).toHaveLength(33);
    expect(screen.queryByTestId("blank")).not.toBeInTheDocument();
    expect(revoked).not.toHaveBeenCalled();
  });

  it("evicts images that left the screen once the cache is over its bound", async () => {
    const { rerender } = render(<Gallery shown={refs(0, 32)} loadImage={loadImage} />);
    for (let answered = 0; answered < 32; answered += 1) await answerNext();
    const oldest = screen.getByAltText("img-0").getAttribute("src");

    rerender(<Gallery shown={refs(1, 33)} loadImage={loadImage} />);
    await answerNext();

    expect(screen.getAllByRole("img")).toHaveLength(32);
    expect(revoked.mock.calls).toEqual([[oldest]]);
  });

  it("asks for the original only once an image is opened", async () => {
    const image = { ref: "img", mediaType: "image/png" };
    const load = vi.fn(async (_image: ReferenceImageRef, _signal: AbortSignal, original: boolean) => ({
      mediaType: "image/png", contentBase64: "AA==", byteLength: 1, thumbnail: !original,
    }));
    function One({ open }: { open: boolean }) {
      const resolve = useReferenceImageCache({ enabled: true, targetKey: "pane", loadImage: load });
      return <img alt="one" src={(open ? resolve(image, true) : resolve(image)) ?? undefined} />;
    }
    const { rerender } = render(<One open={false} />);
    await act(async () => {});
    expect(load.mock.calls.map((call) => call[2])).toEqual([false]);
    const preview = screen.getByAltText("one").getAttribute("src");

    rerender(<One open />);
    await act(async () => {});
    expect(load.mock.calls.map((call) => call[2])).toEqual([false, true]);
    expect(screen.getByAltText("one").getAttribute("src")).not.toBe(preview);
  });

  it("does not fetch an original the host already sent", async () => {
    const image = { ref: "img", mediaType: "image/png" };
    const load = vi.fn(async () => ({ mediaType: "image/png", contentBase64: "AA==", byteLength: 1 }));
    function One({ open }: { open: boolean }) {
      const resolve = useReferenceImageCache({ enabled: true, targetKey: "pane", loadImage: load });
      return <img alt="one" src={resolve(image, open) ?? undefined} />;
    }
    const { rerender } = render(<One open={false} />);
    await act(async () => {});
    rerender(<One open />);
    await act(async () => {});
    expect(load).toHaveBeenCalledTimes(1);
    expect(screen.getByAltText("one")).toHaveAttribute("src");
  });
});
