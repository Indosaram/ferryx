import { expect, test } from 'bun:test';

import { readScreen } from './screen.mjs';

/** A screen of 12 by 10 pixels with one color entry, as Xvfb writes it: a big-endian header, little-endian pixels. */
function xwd(colorAt) {
  const [width, height, headerSize] = [12, 10, 112];
  const file = Buffer.alloc(headerSize + 12 + width * height * 4);
  for (const [word, value] of Object.entries({ 0: headerSize, 4: width, 5: height, 7: 0, 11: 32, 12: width * 4, 19: 1 })) file.writeUInt32BE(value, word * 4);
  for (let y = 0; y < height; y++) for (let x = 0; x < width; x++) file.writeUInt32LE(colorAt(x, y), headerSize + 12 + (y * width + x) * 4);
  return file;
}

test('counts the colors inside a pane without its border', () => {
  const screen = readScreen(xwd((x, y) => (x === 5 && y === 5 ? 0xffffff : x === 0 ? 0xff0000 : 0x101010)));
  expect(screen.colorsIn({ x: 0, y: 0, width: 12, height: 10 })).toBe(2);
  expect(screen.colorsIn({ x: 0, y: 0, width: 8, height: 8 })).toBe(0);
});

test('writes the screen as a PNG of its size and colors', async () => {
  const file = readScreen(xwd(() => 0x336699)).png();
  const { inflateSync } = await import('node:zlib');
  expect(file.readUInt32BE(16)).toBe(12);
  expect(file.readUInt32BE(20)).toBe(10);
  const rows = inflateSync(file.subarray(41, 41 + file.readUInt32BE(33)));
  expect([...rows.subarray(0, 4)]).toEqual([0, 0x33, 0x66, 0x99]);
});
