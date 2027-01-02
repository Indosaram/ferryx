#!/usr/bin/env bun
// Expo writes the launcher icon and the splash picture as PNG, in files named .webp as well: half a
// megabyte of every download. This packs them as the WebP that every supported Android reads.
//
//   bun scripts/release/shrink-images.mjs <res directory>
import { rmSync } from "node:fs";
import { join } from "node:path";

const QUALITY = 92;

export async function shrinkImages(res) {
  let saved = 0;
  for (const name of new Bun.Glob("{mipmap,drawable}*/*.{png,webp}").scanSync(res)) {
    if (name.endsWith(".9.png")) continue;
    const file = join(res, name);
    const before = await Bun.file(file).bytes();
    const packed = await new Bun.Image(before).webp({ quality: QUALITY }).bytes();
    if (packed.length >= before.length) continue;
    rmSync(file);
    await Bun.write(file.replace(/\.png$/, ".webp"), packed);
    saved += before.length - packed.length;
  }
  return saved;
}

if (import.meta.main) console.log(`shrink-images: ${await shrinkImages(process.argv[2])} bytes saved`);
