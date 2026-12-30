// @vitest-environment node
// Bun's Blob reads its bytes (`arrayBuffer`); jsdom's does not, and nothing here needs a DOM.
import { describe, expect, it } from "vitest";

import type { ReferenceFileSource } from "./referenceFiles";
import {
  REFERENCE_CONVERTED_MAX_EDGE,
  referenceConvertedFrom,
  referenceReadableImage,
  type ReferenceImageDecoder,
} from "./referenceImageConvert";

function source(name: string, type: string, bytes = new Uint8Array([1, 2, 3])): ReferenceFileSource {
  return { name, type, size: bytes.byteLength, arrayBuffer: async () => bytes.slice().buffer };
}

type Encoded = { readonly width: number; readonly height: number; readonly mediaType: string };

function decoder(width: number, height: number, sizeOf: (encoded: Encoded) => number) {
  const encoded: Encoded[] = [];
  let closed = 0;
  const decode: ReferenceImageDecoder = async () => ({
    width,
    height,
    close: () => {
      closed += 1;
    },
    encode: async (w, h, mediaType) => {
      const entry = { width: w, height: h, mediaType };
      encoded.push(entry);
      return new Blob([new Uint8Array(sizeOf(entry))], { type: mediaType });
    },
  });
  return { decode, encoded, closed: () => closed };
}

describe("pictures no agent reads", () => {
  it("knows them by type, or by extension when the type is missing", () => {
    expect(referenceConvertedFrom({ name: "a.jpg", type: "image/heic" })).toBe("image/heic");
    expect(referenceConvertedFrom({ name: "IMG_1.HEIC", type: "" })).toBe("image/heic");
    expect(referenceConvertedFrom({ name: "scan.tif", type: "application/octet-stream" })).toBe("image/tiff");
    expect(referenceConvertedFrom({ name: "shot.png", type: "image/png" })).toBeNull();
    expect(referenceConvertedFrom({ name: "x.heic", type: "image/png" })).toBeNull();
  });

  it("sends a photo as JPEG, scaled to the longest side, under its shown name", async () => {
    const { decode, encoded, closed } = decoder(4032, 3024, () => 1000);
    const sent = await referenceReadableImage(source("IMG_0001.HEIC", "image/heic"), 10_000, decode);
    expect(sent).toMatchObject({ name: "IMG_0001.jpg", type: "image/jpeg", size: 1000 });
    expect(encoded).toEqual([{ width: REFERENCE_CONVERTED_MAX_EDGE, height: 1536, mediaType: "image/jpeg" }]);
    expect((await sent.arrayBuffer()).byteLength).toBe(1000);
    expect(closed()).toBe(1);
  });

  it("sends TIFF and BMP as PNG, and as JPEG when the PNG is above the per-file limit", async () => {
    const small = decoder(800, 600, () => 10);
    expect(await referenceReadableImage(source("scan.tiff", "image/tiff"), 100, small.decode)).toMatchObject({
      name: "scan.png",
      type: "image/png",
    });
    const large = decoder(800, 600, ({ mediaType, width }) => (mediaType === "image/png" ? 500 : width / 10));
    const sent = await referenceReadableImage(source("big.bmp", "image/bmp"), 60, large.decode);
    expect(sent).toMatchObject({ name: "big.jpg", type: "image/jpeg" });
    expect(sent.size).toBeLessThanOrEqual(60);
    expect(large.encoded.map((entry) => entry.mediaType)).toEqual(["image/png", "image/jpeg", "image/jpeg"]);
  });

  it("sends the file as it is when this device cannot decode or shrink it", async () => {
    const original = source("IMG_2.HEIC", "image/heic");
    expect(await referenceReadableImage(original, 100, async () => null)).toBe(original);
    const failing: ReferenceImageDecoder = async () => {
      throw new Error("no decoder");
    };
    expect(await referenceReadableImage(original, 100, failing)).toBe(original);
    const huge = decoder(100, 100, () => 1_000);
    expect(await referenceReadableImage(original, 10, huge.decode)).toBe(original);
    expect(huge.closed()).toBe(1);
  });

  it("leaves a type an agent reads alone", async () => {
    const png = source("shot.png", "image/png");
    const { decode, encoded } = decoder(10, 10, () => 1);
    expect(await referenceReadableImage(png, 100, decode)).toBe(png);
    expect(encoded).toHaveLength(0);
  });
});
