// Android draws icons with a font of 3,600 symbols, of which the app uses about fifty. metro.config.js
// has this file cut the font down to the symbols in src/ui/icons.ts every time a bundle is made.
const { mkdirSync, readFileSync, writeFileSync } = require("node:fs");
const path = require("node:path");

const ICONS = path.join(__dirname, "../src/ui/icons.ts");
const OUTPUT = path.join(__dirname, "../src/ui/generated/symbols.ttf");

function sourceFont() {
  const symbols = path.dirname(require.resolve("expo-symbols/package.json"));
  return readFileSync(require.resolve("@expo-google-fonts/material-symbols/400Regular/MaterialSymbols_400Regular.ttf", { paths: [symbols] }));
}

const iconCodes = () => [...readFileSync(ICONS, "utf8").matchAll(/android: "\\u([0-9a-f]{4})"/gi)].map(([, hex]) => Number.parseInt(hex, 16));

/** The tables of a font by name. */
function tablesOf(font) {
  const tables = new Map();
  for (let at = 12; at < 12 + font.readUInt16BE(4) * 16; at += 16) {
    const start = font.readUInt32BE(at + 8);
    tables.set(font.toString("latin1", at, at + 4), font.subarray(start, start + font.readUInt32BE(at + 12)));
  }
  return tables;
}

/** The glyph of a character, or 0 when the font has none. */
function glyphFinder(cmap) {
  for (let at = 4; at < 4 + cmap.readUInt16BE(2) * 8; at += 8) {
    const map = cmap.subarray(cmap.readUInt32BE(at + 4));
    if (map.readUInt16BE(0) !== 4) continue;
    const twice = map.readUInt16BE(6);
    return (code) => {
      for (let end = 14; end < 14 + twice; end += 2) {
        if (map.readUInt16BE(end) < code) continue;
        const start = end + twice + 2;
        if (map.readUInt16BE(start) > code) return 0;
        const delta = map.readUInt16BE(start + twice);
        const range = map.readUInt16BE(start + 2 * twice);
        if (range === 0) return (code + delta) & 0xffff;
        const glyph = map.readUInt16BE(start + 2 * twice + range + 2 * (code - map.readUInt16BE(start)));
        return glyph === 0 ? 0 : (glyph + delta) & 0xffff;
      }
      return 0;
    };
  }
  throw new Error("the symbol font has no character map this script can read");
}

function outlineFinder(tables) {
  const loca = tables.get("loca");
  const long = tables.get("head").readInt16BE(50) === 1;
  const offset = (glyph) => (long ? loca.readUInt32BE(glyph * 4) : loca.readUInt16BE(glyph * 2) * 2);
  return (glyph) => tables.get("glyf").subarray(offset(glyph), offset(glyph + 1));
}

/** A character map with one segment for each character. */
function characterMap(glyphs) {
  const segments = [...glyphs].sort(([a], [b]) => a - b).map(([code, glyph]) => ({ code, delta: (glyph - code) & 0xffff }));
  segments.push({ code: 0xffff, delta: 1 });
  const count = segments.length;
  const power = Math.floor(Math.log2(count));
  const length = 16 + count * 8;
  const words = [0, 1, 3, 1, 0, 12, 4, length, 0, count * 2, 2 ** (power + 1), power, count * 2 - 2 ** (power + 1)];
  words.push(...segments.map(({ code }) => code), 0, ...segments.map(({ code }) => code), ...segments.map(({ delta }) => delta), ...segments.map(() => 0));
  const map = Buffer.alloc(words.length * 2);
  words.forEach((word, index) => map.writeUInt16BE(word, index * 2));
  return map;
}

const padded = (table) => Buffer.concat([table, Buffer.alloc(-table.length & 3)]);
function checksum(table) {
  let sum = 0;
  const whole = padded(table);
  for (let at = 0; at < whole.length; at += 4) sum = (sum + whole.readUInt32BE(at)) >>> 0;
  return sum;
}

function fontOf(tables) {
  const names = [...tables.keys()].sort();
  const power = Math.floor(Math.log2(names.length));
  const header = Buffer.alloc(12 + names.length * 16);
  header.writeUInt32BE(0x00010000, 0);
  [names.length, 2 ** power * 16, power, names.length * 16 - 2 ** power * 16].forEach((word, index) => header.writeUInt16BE(word, 4 + index * 2));
  let at = header.length;
  let headAt = 0;
  const bodies = names.map((name, index) => {
    const table = tables.get(name);
    const entry = 12 + index * 16;
    header.write(name, entry, "latin1");
    [checksum(table), at, table.length].forEach((word, field) => header.writeUInt32BE(word, entry + 4 + field * 4));
    if (name === "head") headAt = at;
    at += padded(table).length;
    return padded(table);
  });
  const font = Buffer.concat([header, ...bodies]);
  font.writeUInt32BE((0xb1b0afba - checksum(font)) >>> 0, headAt + 8);
  return font;
}

/** The font with the outlines of these characters only. Glyphs keep their numbers; the others are empty. */
function subset(font, codes) {
  const tables = tablesOf(font);
  const glyphOf = glyphFinder(tables.get("cmap"));
  const outline = outlineFinder(tables);
  const glyphs = new Map(codes.map((code) => [code, glyphOf(code)]));
  const missing = [...glyphs].filter(([, glyph]) => glyph === 0 || outline(glyph).length === 0).map(([code]) => code.toString(16));
  if (missing.length > 0) throw new Error(`the symbol font has no icon for ${missing.join(", ")}`);
  const kept = new Set([0, ...glyphs.values()]);
  for (const glyph of kept) {
    if (outline(glyph).length > 0 && outline(glyph).readInt16BE(0) < 0) throw new Error(`glyph ${glyph} is made of others, which this script does not follow`);
  }
  const count = tables.get("maxp").readUInt16BE(4);
  const loca = Buffer.alloc((count + 1) * 4);
  const outlines = [];
  let at = 0;
  for (let glyph = 0; glyph < count; glyph += 1) {
    loca.writeUInt32BE(at, glyph * 4);
    if (!kept.has(glyph)) continue;
    outlines.push(padded(outline(glyph)));
    at += outlines.at(-1).length;
  }
  loca.writeUInt32BE(at, count * 4);
  const head = Buffer.from(tables.get("head"));
  head.writeUInt32BE(0, 8);
  head.writeInt16BE(1, 50);
  const post = Buffer.from(tables.get("post").subarray(0, 32));
  post.writeUInt32BE(0x00030000, 0);
  const same = ["OS/2", "hhea", "hmtx", "maxp", "name", "prep"].filter((name) => tables.has(name)).map((name) => [name, tables.get(name)]);
  return fontOf(new Map([...same, ["cmap", characterMap(glyphs)], ["glyf", Buffer.concat(outlines)], ["head", head], ["loca", loca], ["post", post]]));
}

/** How many bytes the outline of a character takes in a font; 0 when it would show as an empty box. */
function outlineBytes(font, code) {
  const tables = tablesOf(font);
  const glyph = glyphFinder(tables.get("cmap"))(code);
  return glyph === 0 ? 0 : outlineFinder(tables)(glyph).length;
}

const makeSymbolFont = () => subset(sourceFont(), iconCodes());

function writeSymbolFont() {
  mkdirSync(path.dirname(OUTPUT), { recursive: true });
  writeFileSync(OUTPUT, makeSymbolFont());
}

module.exports = { makeSymbolFont, outlineBytes, sourceFont, subset, writeSymbolFont };
