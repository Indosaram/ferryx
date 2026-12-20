import { afterAll, describe, expect, test } from 'bun:test';
import { mkdirSync, mkdtempSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { initialChunks, main, parseArgs, staticImports } from './ui-bundle-budget.mjs';

const tempDirs = [];
afterAll(() => {
  for (const dir of tempDirs) rmSync(dir, { recursive: true, force: true });
});

/** A built-dist lookalike: index.html plus minified Rollup-style chunks under assets/. */
function mockDist(files, preloads = []) {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'ui-bundle-budget-'));
  tempDirs.push(dir);
  mkdirSync(path.join(dir, 'assets'));
  const links = preloads.map((href) => `<link rel="modulepreload" crossorigin href="${href}">`).join('');
  writeFileSync(
    path.join(dir, 'index.html'),
    `<!doctype html><html><head><script type="module" crossorigin src="/assets/index-Ab12_x-Z.js"></script>${links}<link rel="stylesheet" href="/assets/index-Cs5.css"></head><body></body></html>`,
  );
  writeFileSync(path.join(dir, 'assets', 'index-Cs5.css'), 'body{}');
  for (const [name, code] of Object.entries(files)) writeFileSync(path.join(dir, 'assets', name), code);
  return dir;
}

function capture() {
  const lines = { log: [], error: [] };
  return { lines, out: { log: (line) => lines.log.push(line), error: (line) => lines.error.push(line) } };
}

const RECHARTS_CHAIN = 'index.html -> assets/index-Ab12_x-Z.js -> assets/charts-Q1.js -> assets/vendor-recharts-Rc9-Kd.js';

describe('ui-bundle-budget', () => {
  test('parses --dist and --report-only', () => {
    expect(parseArgs([])).toEqual({ dist: 'ui/dist', reportOnly: false });
    expect(parseArgs(['--dist', 'x/dist', '--report-only'])).toEqual({ dist: 'x/dist', reportOnly: true });
    expect(parseArgs(['--dist=y'])).toEqual({ dist: 'y', reportOnly: false });
    expect(() => parseArgs(['--dist'])).toThrow('--dist needs a directory');
    expect(() => parseArgs(['--bogus'])).toThrow('unknown argument --bogus');
  });

  test('reads module scripts and modulepreload links from built html', () => {
    const html = `<script type="module" crossorigin src="/assets/index-A.js"></script>
      <script src="/legacy.js"></script>
      <link rel="modulepreload" crossorigin href="/assets/react-B.js">
      <link href='/assets/c-C.js' rel='modulepreload'><link rel="stylesheet" href="/assets/i.css">`;
    expect(initialChunks(html)).toEqual({ entries: ['/assets/index-A.js'], preloads: ['/assets/react-B.js', '/assets/c-C.js'] });
  });

  test('follows static imports and re-exports but not dynamic import()', () => {
    const code =
      'import{a as b}from"./x-1.js";import"./y-2.js";export{c}from"./z-3.js";export*from"./w-4.js";' +
      'const s="from\\"./str.js\\"";const q=()=>import("./lazy-5.js");console.log(b,s,q);';
    expect(staticImports(code).sort()).toEqual(['./w-4.js', './x-1.js', './y-2.js', './z-3.js']);
  });

  test('passes a clean dist and reports exact entry and graph bytes', () => {
    const entry = 'import{r}from"./react-Rx.js";const l=()=>import("./vendor-recharts-Rc9-Kd.js");r(l);';
    const dist = mockDist(
      {
        'index-Ab12_x-Z.js': entry,
        'react-Rx.js': 'export const r=t=>t;',
        'vendor-recharts-Rc9-Kd.js': 'export const chart=1;',
      },
      ['/assets/react-Rx.js'],
    );
    const { lines, out } = capture();
    expect(main(['--dist', dist], out)).toBe(0);
    const report = lines.log.join('\n');
    const entryBytes = statSync(path.join(dist, 'assets', 'index-Ab12_x-Z.js')).size;
    const reactBytes = statSync(path.join(dist, 'assets', 'react-Rx.js')).size;
    expect(report).toContain(`entry assets/index-Ab12_x-Z.js raw=${entryBytes} gzip=`);
    expect(report).toContain(`initial static JS graph: 2 files raw=${entryBytes + reactBytes} gzip=`);
    expect(report).toContain('  assets/vendor-recharts-Rc9-Kd.js raw=');
    expect(report).toContain('optional vendors in initial graph: none');
    expect(lines.error).toEqual([]);
  });

  test('fails with the import chain when recharts loads with the entry', () => {
    const dist = mockDist({
      'index-Ab12_x-Z.js': 'import{c}from"./charts-Q1.js";c();',
      'charts-Q1.js': 'import{B as b}from"./vendor-recharts-Rc9-Kd.js";export const c=()=>b;',
      'vendor-recharts-Rc9-Kd.js': 'export const B=1;',
    });
    const { lines, out } = capture();
    expect(main(['--dist', dist], out)).toBe(1);
    expect(lines.log.join('\n')).toContain(`recharts (assets/vendor-recharts-Rc9-Kd.js): ${RECHARTS_CHAIN}`);
    expect(lines.error.join('\n')).toContain('FAIL 1 optional vendor(s)');

    const reportOnly = capture();
    expect(main(['--dist', dist, '--report-only'], reportOnly.out)).toBe(0);
    expect(reportOnly.lines.log.join('\n')).toContain(RECHARTS_CHAIN);
    expect(reportOnly.lines.error).toEqual([]);
  });

  test('fails on a bare excluded package specifier left in the output', () => {
    const dist = mockDist({ 'index-Ab12_x-Z.js': 'import{BarChart as b}from"recharts";import"@tiptap/core";b();' });
    const { lines, out } = capture();
    expect(main(['--dist', dist], out)).toBe(1);
    const report = lines.log.join('\n');
    expect(report).toContain('recharts (recharts): index.html -> assets/index-Ab12_x-Z.js -> recharts');
    expect(report).toContain('@tiptap (@tiptap/core): index.html -> assets/index-Ab12_x-Z.js -> @tiptap/core');
  });

  test('fails when the dist or a referenced chunk is missing', () => {
    const missing = capture();
    expect(main(['--dist', path.join(os.tmpdir(), 'ui-bundle-budget-does-not-exist')], missing.out)).toBe(2);
    expect(missing.lines.error.join('\n')).toContain('index.html: build the UI first');

    const broken = capture();
    const dist = mockDist({ 'index-Ab12_x-Z.js': 'import"./gone-1.js";' });
    expect(main(['--dist', dist, '--report-only'], broken.out)).toBe(2);
    expect(broken.lines.error.join('\n')).toContain('assets/gone-1.js is referenced by assets/index-Ab12_x-Z.js but missing');
  });

  test('the CLI exits non-zero for a missing dist', async () => {
    const proc = Bun.spawn([process.execPath, path.join(import.meta.dir, 'ui-bundle-budget.mjs'), '--dist', '/nonexistent'], {
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const [code, stderr] = await Promise.all([proc.exited, new Response(proc.stderr).text()]);
    expect(code).toBe(2);
    expect(stderr).toContain('missing /nonexistent/index.html');
  });
});
