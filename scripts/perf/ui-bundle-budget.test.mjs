import { afterAll, describe, expect, test } from 'bun:test';
import { mkdirSync, mkdtempSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { dynamicImports, initialChunks, main, parseArgs, staticImports } from './ui-bundle-budget.mjs';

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
const KATEX_APP_CHAIN =
  'index.html -> assets/index-Ab12_x-Z.js -> import() assets/App-Bt7_q.js -> assets/math-K0.js -> assets/vendor-katex-K1.js';

async function runCli(dist) {
  const proc = Bun.spawn([process.execPath, path.join(import.meta.dir, 'ui-bundle-budget.mjs'), '--dist', dist], {
    stdout: 'pipe',
    stderr: 'pipe',
  });
  const [code, stdout, stderr] = await Promise.all([proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text()]);
  return { code, stdout, stderr };
}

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
    expect(dynamicImports(code)).toEqual(['./lazy-5.js']);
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
    expect(report).toContain('desktop App boot chunk: none');
    expect(report).toContain('optional vendors in boot graph: none');
    expect(lines.error).toEqual([]);
  });

  test('walks the desktop App boot chunk main.tsx imports dynamically, but no other lazy chunk', () => {
    const dist = mockDist({
      'index-Ab12_x-Z.js':
        'import{r}from"./react-Rx.js";const a=()=>import("./App-Bt7_q.js");const m=()=>import("./RemoteApp-Rm1.js");r(a,m);',
      'react-Rx.js': 'export const r=t=>t;',
      'App-Bt7_q.js': 'import{r}from"./react-Rx.js";import{p}from"./panes-P2.js";const d=()=>import("./vendor-mermaid-M3.js");r(p,d);',
      'panes-P2.js': 'export const p=2;',
      'RemoteApp-Rm1.js': 'import"./vendor-markdown-Md4.js";',
      'vendor-markdown-Md4.js': 'export const md=1;',
      'vendor-mermaid-M3.js': 'export const mm=1;',
    });
    const { lines, out } = capture();
    expect(main(['--dist', dist], out)).toBe(0);
    const report = lines.log.join('\n');
    const size = (name) => statSync(path.join(dist, 'assets', name)).size;
    const [entry, react, app, panes] = ['index-Ab12_x-Z.js', 'react-Rx.js', 'App-Bt7_q.js', 'panes-P2.js'].map(size);
    expect(report).toContain(`initial static JS graph: 2 files raw=${entry + react} gzip=`);
    expect(report).toContain(`desktop App boot chunk assets/App-Bt7_q.js raw=${app} gzip=`);
    expect(report).toContain(`desktop App static boot graph: 3 files raw=${app + react + panes} gzip=`);
    expect(report).toContain(`desktop boot graph (initial + App): 4 files raw=${entry + react + app + panes} gzip=`);
    expect(report).toContain('optional vendors in boot graph: none');
    expect(lines.error).toEqual([]);
  });

  test('fails when an optional vendor loads with the desktop App boot chunk', () => {
    const dist = mockDist({
      'index-Ab12_x-Z.js': 'const a=()=>import("./App-Bt7_q.js");a();',
      'App-Bt7_q.js': 'import{k}from"./math-K0.js";k();',
      'math-K0.js': 'import{K}from"./vendor-katex-K1.js";export const k=()=>K;',
      'vendor-katex-K1.js': 'export const K=1;',
    });
    const { lines, out } = capture();
    expect(main(['--dist', dist], out)).toBe(1);
    expect(lines.log.join('\n')).toContain(`katex (assets/vendor-katex-K1.js): ${KATEX_APP_CHAIN}`);
    expect(lines.error.join('\n')).toContain('FAIL 1 optional vendor(s)');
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
    const missingDir = path.join(os.tmpdir(), 'ui-bundle-budget-cli-nonexistent');
    const { code, stderr } = await runCli(missingDir);
    expect(code).toBe(2);
    expect(stderr).toContain(`missing ${path.join(path.resolve(missingDir), 'index.html')}`);
  });

  test('the CLI exits 1 when an optional vendor chunk joins the entry or the App boot graph', async () => {
    const viaEntry = mockDist({
      'index-Ab12_x-Z.js': 'import"./vendor-highlight-H1.js";const a=()=>import("./App-Bt7_q.js");a();',
      'App-Bt7_q.js': 'export default 1;',
      'vendor-highlight-H1.js': 'export const h=1;',
    });
    const entry = await runCli(viaEntry);
    expect(entry.code).toBe(1);
    expect(entry.stdout).toContain('highlight.js (assets/vendor-highlight-H1.js): index.html -> assets/index-Ab12_x-Z.js -> assets/vendor-highlight-H1.js');

    const viaApp = mockDist({
      'index-Ab12_x-Z.js': 'const a=()=>import("./App-Bt7_q.js");a();',
      'App-Bt7_q.js': 'import{t}from"./vendor-tiptap-T1.js";export default t;',
      'vendor-tiptap-T1.js': 'export const t=1;',
    });
    const app = await runCli(viaApp);
    expect(app.code).toBe(1);
    expect(app.stdout).toContain(
      '@tiptap (assets/vendor-tiptap-T1.js): index.html -> assets/index-Ab12_x-Z.js -> import() assets/App-Bt7_q.js -> assets/vendor-tiptap-T1.js',
    );
    expect(app.stderr).toContain('FAIL 1 optional vendor(s) load with the desktop entry or App boot graph');
  });
});
