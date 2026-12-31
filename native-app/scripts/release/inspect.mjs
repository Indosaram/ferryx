#!/usr/bin/env bun
// Inspects a finished artifact and fails on a secret or on a size above its budget.
//
//   bun scripts/release/inspect.mjs <app.apk | app.aab | App.app | directory> [--budget <name>]
//
// --budget names a row of size-budget.json; without it only the secret scan runs.
// Exit 0 clean, 1 a finding, 2 bad usage.
import { lstatSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { parseArgs } from "node:util";
import { inflateRawSync } from "node:zlib";

/** Content that no shipped file may hold. A PEM header counts only with key material after it. */
const SECRETS = [
  ["Google client secret", /GOCSPX-[A-Za-z0-9_-]{8,}/],
  ["private key", /-----BEGIN (?:RSA |EC |OPENSSH |ENCRYPTED )?PRIVATE KEY-----(?:\\n|\s)+[A-Za-z0-9+/]{32,}/],
  ["AWS access key", /\bAKIA[0-9A-Z]{16}\b/],
  ["GitHub token", /\b(?:ghp|gho|ghs|ghr)_[A-Za-z0-9]{36}\b|\bgithub_pat_[A-Za-z0-9_]{60,}/],
  ["Slack token", /\bxox[abprs]-[0-9]{8,}-[A-Za-z0-9-]{10,}/],
  ["API secret key", /\bsk-(?:proj-|ant-)[A-Za-z0-9_-]{32,}/],
  ["Stripe live key", /\b[rs]k_live_[A-Za-z0-9]{24,}/],
];
/** Files that must never ship, whatever they hold. */
const FORBIDDEN_FILES = /(?:^|\/)(?:[^/]*\.(?:jks|keystore|p8|p12|pem)|keystore\.properties|\.env(?:\.[^/]*)?)$/i;

function* filesUnder(root) {
  const info = lstatSync(root);
  if (info.isFile()) yield [root, info.size];
  if (info.isDirectory()) for (const name of readdirSync(root)) yield* filesUnder(path.join(root, name));
}

export function findSecrets(name, content) {
  const found = FORBIDDEN_FILES.test(name) ? ["forbidden file"] : [];
  // latin1 keeps every byte, so text inside bytecode and native libraries is still matched.
  const text = content.toString("latin1");
  for (const [label, pattern] of SECRETS) if (pattern.test(text)) found.push(label);
  return found;
}

/**
 * The entries of a zip, read in memory. Unpacking to disk would lose entries whose names differ only
 * in case (R8 names resources res/2f.xml and res/2F.xml) on the owner's Mac.
 */
export function* zipEntries(archive) {
  const end = archive.lastIndexOf(Buffer.from([0x50, 0x4b, 5, 6]));
  if (end < 0) throw new Error("not a zip file");
  let at = archive.readUInt32LE(end + 16);
  for (let index = 0; index < archive.readUInt16LE(end + 10); index++) {
    if (archive.readUInt32LE(at) !== 0x02014b50) throw new Error("damaged zip directory");
    const method = archive.readUInt16LE(at + 10);
    const size = archive.readUInt32LE(at + 20);
    const nameLength = archive.readUInt16LE(at + 28);
    const name = archive.toString("utf8", at + 46, at + 46 + nameLength);
    const local = archive.readUInt32LE(at + 42);
    const start = local + 30 + archive.readUInt16LE(local + 26) + archive.readUInt16LE(local + 28);
    const data = archive.subarray(start, start + size);
    if (method !== 0 && method !== 8) throw new Error(`${name}: unknown zip compression ${method}`);
    yield [name, method === 8 ? inflateRawSync(data) : data];
    at += 46 + nameLength + archive.readUInt16LE(at + 30) + archive.readUInt16LE(at + 32);
  }
}

function* contents(artifact) {
  if (lstatSync(artifact).isFile() && /\.(apk|aab|ipa|zip)$/.test(artifact)) {
    yield* zipEntries(readFileSync(artifact));
    return;
  }
  for (const [file] of filesUnder(artifact)) yield [path.relative(artifact, file) || path.basename(file), readFileSync(file)];
}

export function scan(artifact) {
  const findings = [];
  for (const [name, content] of contents(artifact)) {
    for (const label of findSecrets(name, content)) findings.push(`${label} in ${name}`);
  }
  return findings;
}

export const sizeOf = artifact => [...filesUnder(artifact)].reduce((total, [, size]) => total + size, 0);

export function overBudget(bytes, budgets, name) {
  const limit = budgets[name];
  if (!Number.isInteger(limit)) throw new Error(`size-budget.json has no budget "${name}"`);
  return bytes > limit ? `${name} is ${bytes} bytes, ${bytes - limit} over its budget of ${limit}` : undefined;
}

export function inspect(artifact, budget) {
  const findings = scan(artifact);
  const bytes = sizeOf(artifact);
  if (budget) {
    const budgets = JSON.parse(readFileSync(path.join(import.meta.dir, "size-budget.json"), "utf8"));
    const problem = overBudget(bytes, budgets, budget);
    if (problem) findings.push(problem);
  }
  return { bytes, findings };
}

if (import.meta.main) {
  const { values, positionals } = parseArgs({ allowPositionals: true, options: { budget: { type: "string" } } });
  if (positionals.length !== 1) {
    console.error("usage: inspect.mjs <artifact> [--budget <name>]");
    process.exit(2);
  }
  const { bytes, findings } = inspect(positionals[0], values.budget);
  for (const finding of findings) console.error(`FAIL ${finding}`);
  if (findings.length) process.exit(1);
  console.log(`inspect: ${positionals[0]} ${bytes} bytes, no secret${values.budget ? `, within "${values.budget}"` : ""}`);
}
