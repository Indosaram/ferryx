// Pictures an agent cannot read (HEIC, HEIF, AVIF, TIFF, BMP) are turned into JPEG or PNG on the
// sending device when its web view can decode them, so a phone photo reaches any holder readable.
// What this device cannot decode goes as it is: the holder converts it or refuses it by type.

import type { ReferenceFileSource } from "./referenceFiles";

/** The types converted here, and what each becomes: photos to JPEG, the rest to lossless PNG. */
const CONVERTED: Readonly<Record<string, "image/jpeg" | "image/png">> = {
  "image/heic": "image/jpeg",
  "image/heif": "image/jpeg",
  "image/avif": "image/jpeg",
  "image/tiff": "image/png",
  "image/bmp": "image/png",
};

const BY_EXTENSION: Readonly<Record<string, string>> = {
  heic: "image/heic",
  heif: "image/heif",
  avif: "image/avif",
  tif: "image/tiff",
  tiff: "image/tiff",
  bmp: "image/bmp",
};

/** The longest side sent: larger pictures are scaled down, as agents scale them down anyway. */
export const REFERENCE_CONVERTED_MAX_EDGE = 2048;

const JPEG_QUALITY = 0.88;

/** A decoded picture: its upright size and a way to draw it. */
export interface ReferenceDecodedImage {
  readonly width: number;
  readonly height: number;
  /** Encodes the picture scaled to `width` x `height` as `mediaType`, or null when it cannot. */
  readonly encode: (width: number, height: number, mediaType: string, quality: number) => Promise<Blob | null>;
  readonly close: () => void;
}

/** Decodes a picture, upright by its orientation, or null when this device cannot. */
export type ReferenceImageDecoder = (file: Blob) => Promise<ReferenceDecodedImage | null>;

/** The type a file names, by its type or else its extension, when it is one converted here. */
export function referenceConvertedFrom(file: Pick<ReferenceFileSource, "name" | "type">): string | null {
  const type = file.type.toLowerCase().trim();
  if (type in CONVERTED) return type;
  const dot = file.name.lastIndexOf(".");
  const byName = dot >= 0 ? BY_EXTENSION[file.name.slice(dot + 1).toLowerCase()] : undefined;
  return type === "" || type === "application/octet-stream" ? (byName ?? null) : null;
}

/**
 * The file as JPEG or PNG when it is a picture an agent cannot read and this device decodes it,
 * named as shown with the new extension; otherwise the file itself. `maxBytes` is the per-file
 * limit: a picture still above it is scaled down further, then sent as JPEG.
 */
export async function referenceReadableImage(
  file: ReferenceFileSource,
  maxBytes: number,
  decode: ReferenceImageDecoder = browserImageDecoder,
): Promise<ReferenceFileSource> {
  const from = referenceConvertedFrom(file);
  if (from === null) return file;
  let image: ReferenceDecodedImage | null = null;
  try {
    image = await decode(new Blob([await file.arrayBuffer()], { type: from }));
    if (image === null || image.width <= 0 || image.height <= 0) return file;
    let scale = Math.min(1, REFERENCE_CONVERTED_MAX_EDGE / Math.max(image.width, image.height));
    let mediaType: string = CONVERTED[from]!;
    for (let attempt = 0; attempt < 6; attempt += 1) {
      const width = Math.max(1, Math.round(image.width * scale));
      const height = Math.max(1, Math.round(image.height * scale));
      const blob = await image.encode(width, height, mediaType, JPEG_QUALITY);
      if (blob === null || blob.type !== mediaType) return file;
      if (blob.size <= maxBytes) return convertedSource(file.name, mediaType, blob);
      // Too large: PNG gives way to JPEG first, then the picture shrinks.
      if (mediaType === "image/png") mediaType = "image/jpeg";
      else scale *= 0.7;
    }
    return file;
  } catch {
    return file;
  } finally {
    image?.close();
  }
}

function convertedSource(name: string, mediaType: string, blob: Blob): ReferenceFileSource {
  const dot = name.lastIndexOf(".");
  const stem = dot > 0 ? name.slice(0, dot) : name;
  return {
    name: `${stem}.${mediaType === "image/png" ? "png" : "jpg"}`,
    type: mediaType,
    size: blob.size,
    arrayBuffer: () => blob.arrayBuffer(),
  };
}

/** The web view's own decoder: createImageBitmap, else an img element, drawn on a canvas. */
export const browserImageDecoder: ReferenceImageDecoder = async (file) => {
  if (typeof document === "undefined") return null;
  if (typeof createImageBitmap === "function") {
    const bitmap = await createImageBitmap(file, { imageOrientation: "from-image" }).catch(() => null);
    if (bitmap !== null) return drawable(bitmap, bitmap.width, bitmap.height, () => bitmap.close());
  }
  const url = URL.createObjectURL(file);
  const img = new Image();
  img.src = url;
  const decoded = await img.decode().then(() => true, () => false);
  if (!decoded) {
    URL.revokeObjectURL(url);
    return null;
  }
  // An img element is drawn upright by default (`image-orientation: from-image`).
  return drawable(img, img.naturalWidth, img.naturalHeight, () => URL.revokeObjectURL(url));
};

function drawable(source: CanvasImageSource, width: number, height: number, close: () => void): ReferenceDecodedImage {
  return {
    width,
    height,
    close,
    encode: (w, h, mediaType, quality) => {
      const canvas = document.createElement("canvas");
      canvas.width = w;
      canvas.height = h;
      const context = canvas.getContext("2d");
      if (context === null) return Promise.resolve(null);
      if (mediaType === "image/jpeg") {
        context.fillStyle = "#fff";
        context.fillRect(0, 0, w, h);
      }
      context.drawImage(source, 0, 0, w, h);
      return new Promise((resolve) => canvas.toBlob(resolve, mediaType, quality));
    },
  };
}
