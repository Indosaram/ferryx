// Reads the picture an Xvfb started with -fbdir keeps of its screen (an XWD file, 24-bit color).
import { deflateSync, crc32 } from 'node:zlib';

const HEADER_WORDS = { headerSize: 0, width: 4, height: 5, byteOrder: 7, bitsPerPixel: 11, bytesPerLine: 12, colors: 19 };
const COLOR_BYTES = 12;

export function readScreen(xwd) {
  const header = Object.fromEntries(Object.entries(HEADER_WORDS).map(([name, word]) => [name, xwd.readUInt32BE(word * 4)]));
  if (header.bitsPerPixel !== 32) throw new Error(`a screen of ${header.bitsPerPixel} bits per pixel`);
  const { width, height, bytesPerLine } = header;
  const start = header.headerSize + header.colors * COLOR_BYTES;
  const pixel = (x, y) => {
    const at = start + y * bytesPerLine + x * 4;
    return (header.byteOrder === 0 ? xwd.readUInt32LE(at) : xwd.readUInt32BE(at)) & 0xffffff;
  };
  return {
    width,
    height,
    /** Different colors inside a rectangle, its border left out. */
    colorsIn({ x, y, width: across, height: down }) {
      const seen = new Set();
      const edge = 4;
      for (let row = Math.max(0, Math.ceil(y) + edge); row < Math.min(height, y + down - edge); row++) {
        for (let column = Math.max(0, Math.ceil(x) + edge); column < Math.min(width, x + across - edge); column++) seen.add(pixel(column, row));
      }
      return seen.size;
    },
    png() {
      const rows = Buffer.alloc(height * (1 + width * 3));
      for (let y = 0; y < height; y++) {
        for (let x = 0; x < width; x++) rows.writeUIntBE(pixel(x, y), y * (1 + width * 3) + 1 + x * 3, 3);
      }
      const size = Buffer.alloc(13);
      size.writeUInt32BE(width, 0);
      size.writeUInt32BE(height, 4);
      size.set([8, 2], 8);
      return Buffer.concat([Buffer.from('89504e470d0a1a0a', 'hex'), chunk('IHDR', size), chunk('IDAT', deflateSync(rows)), chunk('IEND', Buffer.alloc(0))]);
    },
  };
}

function chunk(type, data) {
  const body = Buffer.concat([Buffer.from(type), data]);
  const frame = Buffer.alloc(8);
  frame.writeUInt32BE(data.length, 0);
  frame.writeUInt32BE(crc32(body), 4);
  return Buffer.concat([frame.subarray(0, 4), body, frame.subarray(4)]);
}
