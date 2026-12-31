#!/usr/bin/env bun
// Inspects a finished artifact and fails on a secret or on a size above its budget.
//
//   bun scripts/release/inspect.mjs <app.apk | app.aab | App.app | directory> [--budget <name>]
//
// --budget names a row of size-budget.json; without it only the secret scan runs.
// Exit 0 clean, 1 a finding, 2 bad usage.
import { execFileSync } from "node:child_process";
import { lstatSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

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

/** An APK and an AAB are zips with compressed entries, so they are unpacked first. */
export function scan(artifact) {
  const packed = lstatSync(artifact).isFile() && /\.(apk|aab|ipa|zip)$/.test(artifact);
  const root = packed ? mkdtempSync(path.join(tmpdir(), "ferryx-inspect-")) : artifact;
  try {
    if (packed) execFileSync("unzip", ["-q", artifact, "-d", root]);
    const findings = [];
    for (const [file] of filesUnder(root)) {
      const name = path.relative(root, file) || path.basename(file);
      for (const label of findSecrets(name, readFileSync(file))) findings.push(`${label} in ${name}`);
    }
    return findings;
  } finally {
    if (packed) rmSync(root, { recursive: true, force: true });
  }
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
