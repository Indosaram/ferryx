/**
 * Helpers for the scripts that fetch pinned runtimes and stage them per target triple.
 */
import { createHash } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve, sep } from "node:path";
import { inflateRawSync } from "node:zlib";

export function hostTriple(platform = process.platform, arch = process.arch) {
  const cpu = { arm64: "aarch64", x64: "x86_64" }[arch];
  const os = { darwin: "apple-darwin", linux: "unknown-linux-gnu", win32: "pc-windows-msvc" }[platform];
  if (!cpu || !os) throw new Error(`unsupported host ${platform}/${arch}`);
  return `${cpu}-${os}`;
}

export function sha256(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

/** Verifies a bun zip against the pinned sha256 and the release's SHASUMS256.txt. */
export function verifyBunArchive({ archive, shasums, pin, triple }) {
  const asset = pin.bun.assets[triple];
  const actual = sha256(archive);
  if (actual !== asset.sha256) {
    throw new Error(`${asset.name}: sha256 ${actual} does not match the pinned ${asset.sha256}`);
  }
  const line = shasums
    .split(/\r?\n/)
    .map((text) => text.trim().split(/\s+\*?/))
    .find(([, name]) => name === asset.name);
  if (!line) throw new Error(`${asset.name}: missing from ${pin.bun.tag} SHASUMS256.txt`);
  if (line[0].toLowerCase() !== asset.sha256) {
    throw new Error(`${asset.name}: SHASUMS256.txt lists ${line[0]}, pinned ${asset.sha256}`);
  }
  return { sha256: actual };
}

/**
 * Extracts a zip (stored or deflated entries, no ZIP64) into `dest`, refusing entries that
 * escape it. Entries named in `executables` (relative paths) get mode 0755.
 */
export function extractZip(buffer, dest, executables = () => false) {
  let eocd = -1;
  for (let i = buffer.length - 22; i >= Math.max(0, buffer.length - 22 - 0xffff); i -= 1) {
    if (buffer.readUInt32LE(i) === 0x06054b50) {
      eocd = i;
      break;
    }
  }
  if (eocd < 0) throw new Error("zip: end of central directory not found");
  const entries = buffer.readUInt16LE(eocd + 10);
  let offset = buffer.readUInt32LE(eocd + 16);
  if (entries === 0xffff || offset === 0xffffffff) throw new Error("zip: ZIP64 archives are not supported");
  const root = resolve(dest);
  for (let n = 0; n < entries; n += 1) {
    if (buffer.readUInt32LE(offset) !== 0x02014b50) throw new Error("zip: bad central directory entry");
    const method = buffer.readUInt16LE(offset + 10);
    const compressedSize = buffer.readUInt32LE(offset + 20);
    const nameLength = buffer.readUInt16LE(offset + 28);
    const extraLength = buffer.readUInt16LE(offset + 30);
    const commentLength = buffer.readUInt16LE(offset + 32);
    const localOffset = buffer.readUInt32LE(offset + 42);
    const name = buffer.toString("utf8", offset + 46, offset + 46 + nameLength).replace(/\\/g, "/");
    offset += 46 + nameLength + extraLength + commentLength;

    const target = resolve(root, name);
    if (target !== root && !target.startsWith(root + sep)) throw new Error(`zip: entry ${name} escapes the destination`);
    if (name.endsWith("/")) {
      mkdirSync(target, { recursive: true });
      continue;
    }
    const start = localOffset + 30 + buffer.readUInt16LE(localOffset + 26) + buffer.readUInt16LE(localOffset + 28);
    const data = buffer.subarray(start, start + compressedSize);
    let content;
    if (method === 0) content = data;
    else if (method === 8) content = inflateRawSync(data);
    else throw new Error(`zip: entry ${name} uses unsupported method ${method}`);
    mkdirSync(dirname(target), { recursive: true });
    writeFileSync(target, content);
    if (executables(name)) chmodSync(target, 0o755);
  }
}

/** Removes every triple dir in `dest` that is not in `keep` (keeps dotfiles such as .gitkeep). */
export function pruneOthers(dest, keep) {
  if (!existsSync(dest)) return [];
  const removed = [];
  for (const name of readdirSync(dest)) {
    if (name.startsWith(".") || keep.includes(name)) continue;
    rmSync(join(dest, name), { recursive: true, force: true });
    removed.push(name);
  }
  return removed;
}
