#!/usr/bin/env bun
// Desktop initial-bundle budget for the built UI (Bun only).
//
//   bun scripts/perf/ui-bundle-budget.mjs [--dist ui/dist] [--report-only]
//
// Reads <dist>/index.html, takes every `<script type="module" src>` and
// `<link rel="modulepreload" href>` as an initial chunk, and walks the static
// `import` / `export ... from` graph of those chunks inside the dist. Dynamic
// `import()` edges are lazy and are not followed, with one exception: the desktop
// boot chunk. ui/src/main.tsx loads App.tsx with `import("./App")` on every
// desktop start, so an `App-<hash>.js` chunk that the initial graph imports
// dynamically is walked too, as the desktop App boot graph. It prints the raw and
// gzip bytes of the entry chunk(s), the initial static graph and the App boot
// graph, and fails when an optional vendor graph is part of either. The mobile
// build keeps main.tsx's desktop branch, so it reports an App boot graph too; a
// dist with no App boot chunk is checked on its initial graph alone. Exit codes:
// 0 within budget (or --report-only), 1 an optional vendor is loaded at startup,
// 2 usage error or an unreadable dist.

import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';

/**
 * Optional vendor packages the first desktop paint must not load. `chunk` is the
 * name `manualChunks` in ui/vite.config.ts gives the package; keep the two in sync.
 * A bare specifier left in the output (an externalized package) counts as well.
 */
export const EXCLUDED_VENDORS = [
  { pkg: 'mermaid', chunk: 'vendor-mermaid' },
  { pkg: 'katex', chunk: 'vendor-katex' },
  { pkg: '@tiptap', chunk: 'vendor-tiptap' },
  { pkg: 'react-big-calendar', chunk: 'vendor-big-calendar' },
  { pkg: 'recharts', chunk: 'vendor-recharts' },
  { pkg: 'highlight.js', chunk: 'vendor-highlight' },
  { pkg: 'react-markdown', chunk: 'vendor-markdown' },
];

const USAGE = 'usage: bun scripts/perf/ui-bundle-budget.mjs [--dist <dir>] [--report-only]';

/** The chunk Rollup emits for ui/src/App.tsx, which ui/src/main.tsx imports dynamically at desktop boot. */
const APP_BOOT_CHUNK = /^App-[A-Za-z0-9_-]+\.js$/;

export class BudgetError extends Error {}

export function parseArgs(argv) {
  const opts = { dist: 'ui/dist', reportOnly: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--report-only') opts.reportOnly = true;
    else if (arg === '--dist') {
      const value = argv[i + 1];
      if (!value || value.startsWith('--')) throw new BudgetError(`--dist needs a directory\n${USAGE}`);
      opts.dist = value;
      i += 1;
    } else if (arg.startsWith('--dist=')) opts.dist = arg.slice('--dist='.length);
    else throw new BudgetError(`unknown argument ${arg}\n${USAGE}`);
  }
  return opts;
}

function attr(tag, name) {
  const match = new RegExp(`\\s${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s>]+))`, 'i').exec(tag);
  return match ? (match[1] ?? match[2] ?? match[3]) : undefined;
}

/** Initial module scripts and modulepreload links of a built index.html, in document order. */
export function initialChunks(html) {
  const entries = [];
  const preloads = [];
  for (const [tag] of html.matchAll(/<script\b[^>]*>/gi)) {
    const src = attr(tag, 'src');
    if (src && attr(tag, 'type')?.toLowerCase() === 'module') entries.push(src);
  }
  for (const [tag] of html.matchAll(/<link\b[^>]*>/gi)) {
    const href = attr(tag, 'href');
    const rel = attr(tag, 'rel')?.toLowerCase().split(/\s+/) ?? [];
    if (href && rel.includes('modulepreload')) preloads.push(href);
  }
  return { entries, preloads };
}

const transpiler = new Bun.Transpiler({ loader: 'js' });

function importsOfKind(code, kind) {
  return transpiler
    .scanImports(code)
    .filter((record) => record.kind === kind)
    .map((record) => record.path);
}

/** Static import / re-export specifiers of an ES module; dynamic import() is excluded. */
export function staticImports(code) {
  return importsOfKind(code, 'import-statement');
}

/** Specifiers of the dynamic `import()` calls of an ES module. */
export function dynamicImports(code) {
  return importsOfKind(code, 'dynamic-import');
}

function isUrl(specifier) {
  return /^[a-z][a-z0-9+.-]*:/i.test(specifier) || specifier.startsWith('//');
}

function isBare(specifier) {
  return !specifier.startsWith('.') && !specifier.startsWith('/') && !isUrl(specifier);
}

/** A dist-relative posix path for an HTML reference or an import from `importer`. */
function resolveRef(specifier, importer) {
  const clean = specifier.split(/[?#]/)[0];
  if (clean.startsWith('/')) return path.posix.normalize(clean.slice(1));
  const base = importer ? path.posix.dirname(importer) : '.';
  return path.posix.normalize(path.posix.join(base, clean));
}

function vendorOf(node) {
  if (node.bare) {
    return EXCLUDED_VENDORS.find(({ pkg }) => node.id === pkg || node.id.startsWith(`${pkg}/`));
  }
  const name = path.posix.basename(node.id);
  return EXCLUDED_VENDORS.find(({ chunk }) => name.startsWith(`${chunk}-`) && name.endsWith('.js'));
}

function gzipBytes(data) {
  return Bun.gzipSync(data, { level: 9 }).length;
}

/** Every non-bare node reachable from `start` along static imports, `start` included. */
function staticClosure(nodes, start) {
  const seen = new Set();
  const pending = [...start];
  while (pending.length > 0) {
    const id = pending.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    pending.push(...nodes.get(id).imports);
  }
  return [...seen].map((id) => nodes.get(id)).filter((node) => !node.bare);
}

function totalOf(files) {
  return {
    raw: files.reduce((sum, node) => sum + node.raw, 0),
    gzip: files.reduce((sum, node) => sum + node.gzip, 0),
  };
}

/**
 * Walk the initial static graph of a built dist and the static graph of the desktop App boot
 * chunk. Throws BudgetError when the dist cannot be read.
 */
export function analyzeDist(distDir) {
  const dist = path.resolve(distDir);
  const htmlPath = path.join(dist, 'index.html');
  if (!existsSync(htmlPath)) throw new BudgetError(`missing ${htmlPath}: build the UI first (bun run --cwd ui build)`);
  const { entries, preloads } = initialChunks(readFileSync(htmlPath, 'utf8'));
  if (entries.length === 0) throw new BudgetError(`${htmlPath} has no <script type="module" src>`);

  const nodes = new Map();
  const queue = [];
  const visit = (id, parent, { bare = false, dynamic = false } = {}) => {
    if (nodes.has(id)) return;
    const node = { id, parent, bare, dynamic, raw: 0, gzip: 0, imports: [], lazy: [] };
    nodes.set(id, node);
    if (!bare) queue.push(node);
  };
  const drain = () => {
    while (queue.length > 0) {
      const node = queue.shift();
      const file = path.join(dist, node.id);
      if (!existsSync(file)) throw new BudgetError(`${node.id} is referenced by ${node.parent} but missing from ${dist}`);
      const data = readFileSync(file);
      node.raw = data.length;
      node.gzip = gzipBytes(data);
      if (!node.id.endsWith('.js') && !node.id.endsWith('.mjs')) continue;
      const code = data.toString('utf8');
      for (const specifier of staticImports(code)) {
        if (isUrl(specifier)) continue;
        const id = isBare(specifier) ? specifier : resolveRef(specifier, node.id);
        visit(id, node.id, { bare: isBare(specifier) });
        node.imports.push(id);
      }
      for (const specifier of dynamicImports(code)) {
        if (!isUrl(specifier) && !isBare(specifier)) node.lazy.push(resolveRef(specifier, node.id));
      }
    }
  };
  for (const src of entries) if (!isUrl(src)) visit(resolveRef(src), 'index.html');
  for (const href of preloads) if (!isUrl(href)) visit(resolveRef(href), 'index.html (modulepreload)');
  drain();
  const initialIds = [...nodes.keys()];

  const appBootIds = [];
  for (const id of initialIds) {
    for (const lazy of nodes.get(id).lazy) {
      if (!APP_BOOT_CHUNK.test(path.posix.basename(lazy)) || appBootIds.includes(lazy)) continue;
      appBootIds.push(lazy);
      visit(lazy, id, { dynamic: true });
    }
  }
  drain();

  // Parents form the BFS tree, so this always ends at the index.html reference that started it.
  const label = (node) => (node.dynamic ? `import() ${node.id}` : node.id);
  const chainOf = (node) => {
    const chain = [];
    let at = node;
    for (; nodes.has(at.parent); at = nodes.get(at.parent)) chain.unshift(label(at));
    chain.unshift(at.parent, label(at));
    return chain;
  };

  const files = initialIds.map((id) => nodes.get(id)).filter((node) => !node.bare);
  const appFiles = staticClosure(nodes, appBootIds);
  const bootFiles = [...nodes.values()].filter((node) => !node.bare);
  const entryNodes = entries.filter((src) => !isUrl(src)).map((src) => nodes.get(resolveRef(src)));
  const violations = [];
  for (const node of nodes.values()) {
    const vendor = vendorOf(node);
    if (vendor) violations.push({ pkg: vendor.pkg, chunk: vendor.chunk, id: node.id, chain: chainOf(node) });
  }
  return {
    dist,
    entries: entryNodes,
    files,
    total: totalOf(files),
    appBoot: appBootIds.map((id) => nodes.get(id)),
    appFiles,
    appTotal: totalOf(appFiles),
    bootFiles,
    bootTotal: totalOf(bootFiles),
    violations,
  };
}

/** Optional vendor chunks present anywhere in <dist>/assets, with their sizes. */
function optionalVendorChunks(dist) {
  const assets = path.join(dist, 'assets');
  if (!existsSync(assets)) return [];
  const found = [];
  for (const name of new Bun.Glob('*.js').scanSync({ cwd: assets })) {
    const vendor = EXCLUDED_VENDORS.find(({ chunk }) => name.startsWith(`${chunk}-`));
    if (!vendor) continue;
    const data = readFileSync(path.join(assets, name));
    found.push({ name: `assets/${name}`, raw: data.length, gzip: gzipBytes(data) });
  }
  return found.sort((a, b) => a.name.localeCompare(b.name));
}

export function formatReport(result) {
  const lines = [`ui-bundle-budget: dist ${result.dist}`];
  for (const node of result.entries) lines.push(`entry ${node.id} raw=${node.raw} gzip=${node.gzip}`);
  lines.push(`initial static JS graph: ${result.files.length} files raw=${result.total.raw} gzip=${result.total.gzip}`);
  const listFiles = (files) => {
    for (const node of [...files].sort((a, b) => b.raw - a.raw)) lines.push(`  ${node.id} raw=${node.raw} gzip=${node.gzip}`);
  };
  listFiles(result.files);
  if (result.appBoot.length === 0) {
    lines.push('desktop App boot chunk: none (the initial graph has no import() of an App-*.js chunk)');
  } else {
    for (const node of result.appBoot) lines.push(`desktop App boot chunk ${node.id} raw=${node.raw} gzip=${node.gzip}`);
    lines.push(`desktop App static boot graph: ${result.appFiles.length} files raw=${result.appTotal.raw} gzip=${result.appTotal.gzip}`);
    listFiles(result.appFiles);
  }
  lines.push(`desktop boot graph (initial + App): ${result.bootFiles.length} files raw=${result.bootTotal.raw} gzip=${result.bootTotal.gzip}`);
  const optional = optionalVendorChunks(result.dist);
  lines.push(`optional vendor chunks in dist: ${optional.length}`);
  for (const chunk of optional) lines.push(`  ${chunk.name} raw=${chunk.raw} gzip=${chunk.gzip}`);
  if (result.violations.length === 0) {
    lines.push('optional vendors in boot graph: none');
  } else {
    lines.push(`optional vendors in boot graph: ${result.violations.length}`);
    for (const violation of result.violations) {
      lines.push(`  ${violation.pkg} (${violation.id}): ${violation.chain.join(' -> ')}`);
    }
  }
  return lines.join('\n');
}

export function main(argv, out = console) {
  let opts;
  let result;
  try {
    opts = parseArgs(argv);
    result = analyzeDist(opts.dist);
  } catch (err) {
    if (!(err instanceof BudgetError)) throw err;
    out.error(`ui-bundle-budget: ${err.message}`);
    return 2;
  }
  out.log(formatReport(result));
  if (result.violations.length === 0) return 0;
  if (opts.reportOnly) {
    out.log('ui-bundle-budget: --report-only, not failing');
    return 0;
  }
  out.error(`ui-bundle-budget: FAIL ${result.violations.length} optional vendor(s) load with the desktop entry or App boot graph`);
  return 1;
}

if (import.meta.main) process.exit(main(Bun.argv.slice(2)));
