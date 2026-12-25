// Renders the baystyle plates the landing page paints before (or instead of) the live canvas.
// Run from site/: bun scripts/render-plates.mjs (sharp comes with Astro).
import sharp from "sharp";
import "baystyle/plates";

// The dithered plate is far denser to encode, so it ships at a smaller size.
const WIDTHS = { coast: 2400, surf: 1600 };

for (const [kind, width] of Object.entries(WIDTHS)) {
  const height = (width * 9) / 16;
  const pixels = globalThis.BaystylePlates.renderPlateBuffer(kind, width, height, 0.12);
  await sharp(new Uint8Array(pixels), { raw: { width, height, channels: 4 } })
    .removeAlpha()
    .webp({ quality: 78 })
    .toFile(new URL(`../public/plates/${kind}.webp`, import.meta.url).pathname);
}
