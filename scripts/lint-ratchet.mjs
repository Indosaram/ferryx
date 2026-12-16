#!/usr/bin/env node
/**
 * Lint suppression ratchet (inspired by Dori's lint-ratchet.ts).
 *
 * Counts lint/type suppression directives across Rust (`crates/`, `src-tauri/src/`)
 * and TypeScript (`ui/src/`) and compares them against `scripts/lint-ratchet-baseline.json`.
 * - If any counter increases above baseline -> exits 1 (CI failure).
 * - If any counter decreases below baseline -> prints a notice to tighten the baseline
 *   with `node scripts/lint-ratchet.mjs --update`.
 * - `--update` rewrites `scripts/lint-ratchet-baseline.json` with current counts.
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');
const BASELINE_PATH = path.join(__dirname, 'lint-ratchet-baseline.json');

const SKIP_DIRS = new Set([
  '.git',
  'node_modules',
  'target',
  'dist',
  'out',
  'build',
  'vendor',
  'gen',
]);

const RULES = [
  {
    id: 'rust_allow_clippy',
    roots: ['crates', 'src-tauri/src'],
    exts: new Set(['.rs']),
    regex: /#!?\[allow\([^)]*clippy::/g,
  },
  {
    id: 'ts_eslint_disable',
    roots: ['ui/src'],
    exts: new Set(['.ts', '.tsx', '.js', '.jsx']),
    regex: /eslint-disable(?:-next-line|-line)?/g,
  },
  {
    id: 'ts_ignore',
    roots: ['ui/src'],
    exts: new Set(['.ts', '.tsx']),
    regex: /@ts-ignore\b/g,
  },
  {
    id: 'ts_expect_error',
    roots: ['ui/src'],
    exts: new Set(['.ts', '.tsx']),
    regex: /@ts-expect-error\b/g,
  },
];

function walkFiles(dir, exts, out) {
  if (!fs.existsSync(dir)) return;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (SKIP_DIRS.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walkFiles(full, exts, out);
    } else if (entry.isFile() && exts.has(path.extname(entry.name))) {
      out.push(full);
    }
  }
}

export function measureCounts(repoRoot = REPO_ROOT) {
  const counts = {};
  for (const rule of RULES) {
    let total = 0;
    const files = [];
    for (const rel of rule.roots) {
      walkFiles(path.join(repoRoot, rel), rule.exts, files);
    }
    for (const f of files) {
      const text = fs.readFileSync(f, 'utf8');
      const matches = text.match(rule.regex);
      if (matches) total += matches.length;
    }
    counts[rule.id] = total;
  }
  return counts;
}

export function evaluateRatchet(current, baseline) {
  const regressions = [];
  const improvements = [];
  for (const [key, count] of Object.entries(current)) {
    const base = baseline[key];
    if (typeof base !== 'number') {
      regressions.push(`${key}: missing from baseline (current=${count})`);
    } else if (count > base) {
      regressions.push(`${key}: increased from ${base} to ${count} (+${count - base})`);
    } else if (count < base) {
      improvements.push(`${key}: decreased from ${base} to ${count} (-${base - count})`);
    }
  }
  return { regressions, improvements };
}

function main() {
  const args = new Set(process.argv.slice(2));
  const current = measureCounts(REPO_ROOT);

  if (args.has('--update')) {
    const payload = {
      schemaVersion: 1,
      counts: current,
    };
    fs.writeFileSync(BASELINE_PATH, `${JSON.stringify(payload, null, 2)}\n`, 'utf8');
    console.log('Updated lint-ratchet baseline:', current);
    return;
  }

  if (!fs.existsSync(BASELINE_PATH)) {
    console.error(`Missing baseline file: ${BASELINE_PATH}. Run with --update first.`);
    process.exit(1);
  }

  const baseline = JSON.parse(fs.readFileSync(BASELINE_PATH, 'utf8')).counts ?? {};
  const { regressions, improvements } = evaluateRatchet(current, baseline);

  if (regressions.length > 0) {
    console.error('Lint ratchet FAILED — suppression directives increased:');
    for (const r of regressions) console.error(`  - ${r}`);
    process.exit(1);
  }

  if (improvements.length > 0) {
    console.log('Lint ratchet passed with improvements (run `--update` to tighten baseline):');
    for (const i of improvements) console.log(`  - ${i}`);
  } else {
    console.log('Lint ratchet OK:', current);
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  main();
}
