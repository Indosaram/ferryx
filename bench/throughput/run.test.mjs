import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, watch, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  CLI_COMMANDS, DEFAULT_CLI_RUNS, DEFAULT_PAYLOAD_BYTES, DEFAULT_RUNS, THROUGHPUT_SCHEMA, ThroughputError,
  FrameReader, SEED_SESSION_ID, SEED_TAB_ID, assertExecutables, benchEnv, bundleInfoPlist, calculateMiBps,
  HELPER_BUNDLE_NAME, createMarkerCounter, detectBuildProfile, ffmpegSourceCandidates, macosHelperBundle, isFfmpegLibrary, stageFfmpeg, doneMarker, exeProvenance, guiSessionSeed, parseArgs, payloadCommand,
  plistVersion, seedGuiLayout, summarizeLatency, summarizePty, validateThroughput, workspaceIdForRoot,
} from './run.mjs';

const RUN = fileURLToPath(new URL('./run.mjs', import.meta.url));
const COMMIT = '5d5499806a1b207849778f488b4e3e7b821a751b';

const SHA = 'a'.repeat(64);
const exe = (p, over = {}) => ({ path: p, sha256: SHA, version: '2026.1208.1', buildProfile: 'debug', commit: COMMIT, ...over });
const run = (over = {}) => ({ payloadBytes: 1024, receivedBytes: 1024, droppedChunks: 0, ms: 10, mibps: 0.1, ...over });
const pty = (samples = [run()]) => ({ payloadBytes: 1024, runs: samples.length, medianMiBps: 120.5, p95MiBps: 140.25, samples });
const doc = (over = {}) => ({
  schema: THROUGHPUT_SCHEMA,
  version: '2026.1208.1',
  commit: COMMIT,
  platform: 'macos',
  date: '2026-12-08T00:00:00.000Z',
  buildProfile: 'debug',
  executables: { daemon: exe('/t/debug/ferryx'), cli: exe('/t/debug/ferryx-cli') },
  sessionCount: 1,
  pty: pty(),
  cli: [{ argv: ['api', 'list'], runs: 20, p50Ms: 12.5, p95Ms: 20 }],
  coldStart: null,
  ...over,
});

const isUsage = (e) => e instanceof ThroughputError && e.code === 'THROUGHPUT_USAGE';

test('parseArgs defaults to a 256 MiB payload, 5 runs, 20 CLI runs and the sibling ferryx-cli', () => {
  const o = parseArgs(['--platform', 'linux', '--isolated-daemon', '--daemon-exe', '/x/debug/ferryx'], { host: 'linux' });
  assert.equal(o.payloadBytes, DEFAULT_PAYLOAD_BYTES);
  assert.equal(o.payloadBytes, 256 * 1024 * 1024);
  assert.equal(o.runs, DEFAULT_RUNS);
  assert.equal(o.cliRuns, DEFAULT_CLI_RUNS);
  assert.equal(o.out, 'throughput.json');
  assert.equal(o.cliExe, path.join('/x/debug', 'ferryx-cli'));
  assert.equal(o.guiExe, null);
  assert.equal(o.buildProfile, 'debug');
});

test('detectBuildProfile reads cargo target/<profile>; an unknown path needs --build-profile', () => {
  assert.equal(detectBuildProfile('/tmp/t/release/bundle/macos/F.app/Contents/MacOS/ferryx'), 'release');
  assert.equal(detectBuildProfile('/tmp/t/debug/ferryx'), 'debug');
  assert.equal(detectBuildProfile('/opt/ferryx'), null);
  assert.equal(parseArgs(['--platform', 'linux', '--isolated-daemon', '--daemon-exe', '/opt/ferryx'], { host: 'linux' }).buildProfile, null);
  assert.throws(() => parseArgs(['--platform', 'linux', '--isolated-daemon', '--daemon-exe', '/opt/ferryx', '--build-profile', 'fast'], { host: 'linux' }), isUsage);
  assert.equal(parseArgs(['--platform', 'linux', '--isolated-daemon', '--daemon-exe', '/opt/ferryx', '--build-profile', 'release'], { host: 'linux' }).buildProfile, 'release');
});

test('parseArgs reads every flag; --gui-exe also serves as the daemon', () => {
  const o = parseArgs(['--platform', 'macos', '--gui-exe', '/qa/Ferryx.app/Contents/MacOS/ferryx', '--payload', '4096', '--runs', '3', '--cli-runs', '2', '--out', 'x.json', '--commit', COMMIT], { host: 'macos' });
  assert.equal(o.daemonExe, '/qa/Ferryx.app/Contents/MacOS/ferryx');
  assert.equal(o.cliExe, '/qa/Ferryx.app/Contents/MacOS/ferryx-cli');
  assert.deepEqual([o.payloadBytes, o.runs, o.cliRuns, o.out, o.commit], [4096, 3, 2, 'x.json', COMMIT]);
  const w = parseArgs(['--platform', 'windows', '--isolated-daemon', '--daemon-exe', 'C:/b/ferryx.exe', '--cli-exe', 'C:/b/cli.exe'], { host: 'windows' });
  assert.equal(w.cliExe, 'C:/b/cli.exe');
});

test('parseArgs refuses bad input with THROUGHPUT_USAGE', () => {
  const bad = [
    ['--platform', 'bsd', '--isolated-daemon', '--daemon-exe', 'x'],
    ['--platform', 'linux'],
    ['--platform', 'linux', '--isolated-daemon'],
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--gui-exe', 'y'],
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--payload', '0'],
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--runs', '1.5'],
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--cli-runs', 'a'],
    ['--platform', 'windows', '--isolated-daemon', '--daemon-exe', 'x'],
    ['--platform', 'linux', '--out'],
    ['--bogus'],
  ];
  for (const argv of bad) assert.throws(() => parseArgs(argv, { host: 'linux' }), isUsage, argv.join(' '));
});

test('assertExecutables refuses a missing executable with THROUGHPUT_EXE_MISSING', () => {
  assert.throws(
    () => assertExecutables({ daemonExe: '/nonexistent', cliExe: '/nonexistent-cli', guiExe: null }),
    (e) => e.code === 'THROUGHPUT_EXE_MISSING' && /--daemon-exe \/nonexistent/.test(e.message),
  );
});

test('payloadCommand emits exactly the payload and then the done marker', () => {
  assert.equal(payloadCommand('linux', 268435456, 'r0'), "head -c 268435456 /dev/zero | tr '\\0' 'a'; printf 'FXB_%s_DONE\\n' 'r0'\n");
  assert.equal(payloadCommand('macos', 10, 'r1'), "head -c 10 /dev/zero | tr '\\0' 'a'; printf 'FXB_%s_DONE\\n' 'r1'\n");
  const win = payloadCommand('windows', 65536 * 2 + 5, 'r2');
  assert.match(win, /1\.\.2 \| ForEach-Object/);
  assert.match(win, /'a' \* 5\)/);
  assert.match(win, /'FXB_\{0\}_DONE' -f 'r2'/);
  assert.ok(win.endsWith('\r'));
  // The echoed command line must never contain the literal marker, or counting would stop early.
  for (const platform of ['linux', 'macos', 'windows']) assert.ok(!payloadCommand(platform, 1, 'r3').includes(doneMarker('r3')), platform);
});

test('FrameReader cuts newline-delimited JSON across arbitrary Buffer splits', () => {
  const seen = [];
  const r = new FrameReader((v) => seen.push(v));
  const wire = Buffer.from('{"type":"output","data":"YQ=="}\n{"type":"writeOk"}\n{"a":1');
  for (let i = 0; i < wire.length; i += 7) r.push(wire.subarray(i, i + 7));
  r.push(Buffer.from('}\n'));
  assert.deepEqual(seen, [{ type: 'output', data: 'YQ==' }, { type: 'writeOk' }, { a: 1 }]);
});

test('createMarkerCounter counts bytes before the marker, including a marker split across chunks', () => {
  const c = createMarkerCounter(doneMarker('r0'));
  assert.equal(c.feed(Buffer.from('aaaa')), false);
  assert.equal(c.feed(Buffer.from('aaFXB_r')), false);
  assert.equal(c.feed(Buffer.from('0_DONE\r\n$ ')), true);
  assert.equal(c.bytes, 6);
  assert.equal(c.feed('more'), true, 'stays done');
  assert.equal(c.bytes, 6);
  const raw = createMarkerCounter('MARK');
  assert.equal(raw.feed(Buffer.from([0xff, 0xfe, 0x4d])), false);
  assert.equal(raw.feed('ARK'), true);
  assert.equal(raw.bytes, 2, 'non-UTF-8 bytes count one each');
});

test('summaries use the shared median/percentile helpers', () => {
  assert.equal(calculateMiBps(1024 * 1024, 500), 2);
  assert.throws(() => calculateMiBps(1, 0), (e) => e.code === 'THROUGHPUT_INVALID');
  const mib = 1024 * 1024;
  const s = summarizePty(mib, [100, 20, 33.333, 50, 25].map((ms) => ({ payloadBytes: mib, receivedBytes: mib, droppedChunks: 0, ms })));
  assert.deepEqual([s.runs, s.medianMiBps, s.p95MiBps], [5, 30, 50]);
  assert.deepEqual(s.samples[0], { payloadBytes: mib, receivedBytes: mib, droppedChunks: 0, ms: 100, mibps: 10 });
  const ms = Array.from({ length: 20 }, (_, i) => i + 1);
  assert.deepEqual(summarizeLatency(CLI_COMMANDS[0], ms), { argv: ['api', 'list'], runs: 20, p50Ms: 11, p95Ms: 20 });
  assert.deepEqual(CLI_COMMANDS.map((a) => a.join(' ')), ['api list', 'agents list --json']);
});

test('validateThroughput accepts both modes and refuses nulls and bad shapes', () => {
  assert.equal(validateThroughput(doc()).coldStart, null);
  const gui = { ...doc().executables, gui: exe('/t/debug/bundle/macos/F.app/Contents/MacOS/ferryx') };
  assert.equal(validateThroughput(doc({ executables: gui, coldStart: { runs: 5, medianMs: 812.4 } })).coldStart.medianMs, 812.4);
  assert.throws(() => validateThroughput(doc({ coldStart: { runs: 5, medianMs: 812.4 } })), (e) => e.code === 'THROUGHPUT_INVALID' && /executables.gui/.test(e.message));
  const nullField = (e) => e.code === 'THROUGHPUT_NULL_FIELD';
  assert.throws(() => validateThroughput(doc({ commit: null })), nullField);
  assert.throws(() => validateThroughput(doc({ pty: { payloadBytes: 1, runs: 5, medianMiBps: null, p95MiBps: 1 } })), (e) => nullField(e) && /medianMiBps/.test(e.message));
  assert.throws(() => validateThroughput(doc({ cli: [{ argv: ['api', 'list'], runs: 20, p50Ms: Number.NaN, p95Ms: 1 }] })), nullField);
  assert.throws(() => validateThroughput(doc({ coldStart: { runs: 5, medianMs: null } })), nullField);
  const invalid = (e) => e.code === 'THROUGHPUT_INVALID';
  const { coldStart, ...noCold } = doc();
  assert.equal(coldStart, null);
  assert.throws(() => validateThroughput(noCold), invalid);
  assert.throws(() => validateThroughput(doc({ schema: 'ferryx-footprint/v1' })), invalid);
  assert.throws(() => validateThroughput(doc({ platform: 'bsd' })), invalid);
  assert.throws(() => validateThroughput(doc({ date: 'yesterday' })), invalid);
  assert.throws(() => validateThroughput(doc({ pty: { payloadBytes: 1024, runs: 5, medianMiBps: 0, p95MiBps: 1 } })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: [] })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: [{ argv: [], runs: 20, p50Ms: 1, p95Ms: 2 }] })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: [{ argv: ['api'], runs: 20, p50Ms: 3, p95Ms: 2 }] })), invalid);
  assert.throws(() => validateThroughput(doc({ coldStart: { runs: 0, medianMs: 1 } })), invalid);
  assert.throws(() => validateThroughput(doc({ buildProfile: 'fast' })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: exe('/x', { sha256: 'nope' }), cli: exe('/y') } })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: exe('/x', { version: '' }), cli: exe('/y') } })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: exe('/x', { buildProfile: 'fast' }), cli: exe('/y') } })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: exe('/x', { commit: null }), cli: exe('/y') } })), (e) => e.code === 'THROUGHPUT_NULL_FIELD');
  assert.throws(() => validateThroughput(doc({ sessionCount: 0 })), invalid);
  assert.throws(() => validateThroughput(doc({ pty: { ...pty(), runs: 2 } })), invalid);
});

test('validateThroughput rejects a lossy PTY run: short read or dropped chunks', () => {
  const lossy = (e) => e.code === 'THROUGHPUT_LOSSY';
  assert.throws(() => validateThroughput(doc({ pty: pty([run(), run({ receivedBytes: 1023 })]) })), (e) => lossy(e) && /run 1: received 1023 of 1024/.test(e.message));
  assert.throws(() => validateThroughput(doc({ pty: pty([run({ droppedChunks: 3 })]) })), (e) => lossy(e) && /3 output chunks were dropped/.test(e.message));
});

test('exeProvenance: a cargo build is this checkout, an installed bundle reports its own version', () => {
  const plist = '<plist><dict><key>CFBundleShortVersionString</key>\n\t<string>2026.1208.1</string></dict></plist>';
  assert.equal(plistVersion(plist), '2026.1208.1');
  assert.equal(plistVersion('<plist/>'), null);
  assert.equal(bundleInfoPlist('/Applications/Ferryx.app/Contents/MacOS/ferryx'), '/Applications/Ferryx.app/Contents/Info.plist');
  assert.equal(bundleInfoPlist('/t/debug/ferryx'), null);
  const deps = { readPlist: () => plist, branchVersion: () => '2026.1208.2', headCommit: () => COMMIT };
  assert.deepEqual(
    exeProvenance('/Applications/Ferryx.app/Contents/MacOS/ferryx', { buildProfile: 'release' }, deps),
    { version: '2026.1208.1', buildProfile: 'release', commit: 'installed-app:2026.1208.1' },
    'an installed app never claims HEAD',
  );
  assert.deepEqual(exeProvenance('/t/debug/ferryx', {}, deps), { version: '2026.1208.2', buildProfile: 'debug', commit: COMMIT });
  assert.deepEqual(
    exeProvenance('/t/debug/bundle/macos/Q.app/Contents/MacOS/ferryx', {}, deps),
    { version: '2026.1208.1', buildProfile: 'debug', commit: COMMIT },
    'a QA bundle from a cargo target is a checkout build with its bundle version',
  );
  assert.equal(exeProvenance('/Applications/Ferryx.app/Contents/MacOS/ferryx', { buildProfile: 'release', commit: 'abc' }, deps).commit, 'abc');
});

test('benchEnv drops every inherited Ferryx variable and points each location at the run', () => {
  const layout = { root: '/r/ferryx-throughput-x', runtime: '/tmp/ffp-x', data: '/r/data', sessions: '/r/sessions' };
  const env = benchEnv(layout, 'macos', {
    PATH: '/bin', FERRYX_SESSION_ID: 'user-pane', FERRYX_AGENT_STATE_PORT: '1', FERRYX_AGENT_STATE_TOKEN: 't',
    FERRYX_LEGACY_RUNTIME_DIR: '/tmp/rorca-501', FERRYX_FORWARDER_SOCKET: '/s', RORCA_X: '1', ORCA_Y: '1', FERRYX_DATA_DIR: '/user',
  });
  assert.equal(env.PATH, '/bin');
  for (const key of ['FERRYX_SESSION_ID', 'FERRYX_AGENT_STATE_PORT', 'FERRYX_AGENT_STATE_TOKEN', 'FERRYX_LEGACY_RUNTIME_DIR', 'FERRYX_FORWARDER_SOCKET', 'RORCA_X', 'ORCA_Y']) {
    assert.equal(key in env, false, key);
  }
  assert.deepEqual([env.FERRYX_DATA_DIR, env.FERRYX_RUNTIME_DIR, env.FERRYX_SESSION_DIR, env.FERRYX_DAEMON_PLIST_PATH], ['/r/data', '/tmp/ffp-x', '/r/sessions', path.join('/r/ferryx-throughput-x', 'LaunchAgents')]);
});

test('stageFfmpeg copies a bundle\'s FFmpeg libraries beside the staged daemon like runtime_stage.rs', () => {
  assert.ok(isFfmpegLibrary('libavcodec.63.dylib', 'macos'));
  assert.ok(!isFfmpegLibrary('libavcodecx.dylib', 'macos'));
  assert.ok(isFfmpegLibrary('libswscale.so.10', 'linux'));
  assert.ok(isFfmpegLibrary('avutil-61.dll', 'windows'));
  assert.ok(!isFfmpegLibrary('webview2loader.dll', 'windows'));
  assert.equal(ffmpegSourceCandidates('/A.app/Contents/MacOS/ferryx', 'macos')[0], '/A.app/Contents/Frameworks');
  const root = mkdtempSync(path.join(tmpdir(), 'ferryx-throughput-test-'));
  try {
    const macos = path.join(root, 'A.app/Contents/MacOS');
    const fw = path.join(root, 'A.app/Contents/Frameworks');
    mkdirSync(macos, { recursive: true });
    mkdirSync(fw);
    for (const n of ['libavcodec.63.dylib', 'libavutil.61.dylib', 'Other.framework']) writeFileSync(path.join(fw, n), n);
    const dest = path.join(root, 'data/daemon-runtime/g/ffmpeg');
    assert.deepEqual(stageFfmpeg(path.join(macos, 'ferryx'), dest, 'macos'), ['libavcodec.63.dylib', 'libavutil.61.dylib']);
    assert.equal(readFileSync(path.join(dest, 'libavutil.61.dylib'), 'utf8'), 'libavutil.61.dylib');
    assert.deepEqual(stageFfmpeg(path.join(root, 'debug/ferryx'), path.join(root, 'none'), 'macos'), [], 'a cargo build has nothing to copy');
    assert.equal(macosHelperBundle(path.join(macos, 'ferryx')), null, 'no helper bundle');
    const helperExe = path.join(root, 'A.app/Contents/Helpers', HELPER_BUNDLE_NAME, 'Contents/MacOS/ferryx');
    mkdirSync(path.dirname(helperExe), { recursive: true });
    writeFileSync(helperExe, '');
    assert.equal(macosHelperBundle(path.join(macos, 'ferryx')), path.join(root, 'A.app/Contents/Helpers', HELPER_BUNDLE_NAME));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('workspaceIdForRoot mirrors derive_workspace_id', () => {
  assert.equal(workspaceIdForRoot('/private/var/x/repo'), 'repo');
  assert.equal(workspaceIdForRoot('/a/my repo.v2'), 'my-repo-v2');
  assert.equal(workspaceIdForRoot('/a/-x_y-'), 'x_y');
  assert.equal(workspaceIdForRoot('/a/...'), 'project');
});

test('guiSessionSeed is a v3 window session with one terminal tab to restore in the repo', () => {
  const s = guiSessionSeed('/private/tmp/ferryx-throughput-gui-a/repo', 1700000000000);
  assert.deepEqual([s.version, s.timestamp, s.activeWorkspaceId, Object.keys(s.workspaces)], [3, 1700000000000, 'repo', ['repo']]);
  const ws = s.workspaces.repo;
  assert.equal(ws.workspaceId, 'repo');
  assert.equal(ws.repoRoot, '/private/tmp/ferryx-throughput-gui-a/repo');
  assert.deepEqual(ws.target, { kind: 'local' });
  assert.equal(ws.activeWorktreePath, ws.repoRoot);
  assert.deepEqual(ws.worktrees, [{ path: ws.repoRoot, branch: '', head: '', isMain: true, isLocked: false }]);
  assert.deepEqual(ws.layout, {
    splitMode: 'none', primaryTabId: SEED_TAB_ID, secondaryTabId: null, activeTabId: SEED_TAB_ID,
    tabs: [{ id: SEED_TAB_ID, label: 'Terminal', kind: 'terminal', sessionId: SEED_SESSION_ID }],
  });
  const sess = ws.terminalSessions[SEED_SESSION_ID];
  // No backend id: the restored active pane starts a fresh shell instead of reattaching.
  assert.equal(sess.backendSessionId, null);
  assert.deepEqual([sess.localSessionId, sess.cwd, sess.worktreePath, sess.createdAt], [SEED_SESSION_ID, ws.repoRoot, ws.repoRoot, 1700000000000]);
  // Every field the Rust PersistedWorkspaceSession requires is present.
  for (const key of ['version', 'timestamp', 'activeWorkspaceId', 'workspaces']) assert.ok(key in s, key);
  for (const key of ['workspaceId', 'repoRoot', 'layout']) assert.ok(key in ws, key);
  assert.equal(typeof ws.layout.splitMode, 'string');
});

test('seedGuiLayout writes the seed into the session dir for a committed repo', () => {
  const root = mkdtempSync(path.join(tmpdir(), 'ferryx-throughput-test-'));
  try {
    const layout = { repo: path.join(root, 'repo'), sessions: path.join(root, 'sessions') };
    mkdirSync(layout.repo);
    const seed = seedGuiLayout(layout);
    const written = JSON.parse(readFileSync(path.join(layout.sessions, 'session_state.json'), 'utf8'));
    assert.deepEqual(written, seed);
    assert.equal(written.workspaces.repo.repoRoot, realpathSync.native(layout.repo), 'canonical root, as the app registers it');
    const head = spawnSync('git', ['-C', layout.repo, 'rev-parse', 'HEAD'], { encoding: 'utf8' });
    assert.equal(head.status, 0, head.stderr);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

function runBench(args) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [RUN, ...args], { stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => { stdout += d; });
    child.stderr.on('data', (d) => { stderr += d; });
    child.once('error', reject);
    child.once('close', (status) => resolve({ status, stdout, stderr }));
  });
}

const host = { darwin: 'macos', linux: 'linux', win32: 'windows' }[process.platform];

test('a missing --daemon-exe exits 1 with a typed error and writes no file', async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'ferryx-throughput-test-'));
  try {
    const out = path.join(dir, 'throughput.json');
    const r = await runBench(['--platform', host, '--isolated-daemon', '--daemon-exe', '/nonexistent', '--out', out, '--commit', COMMIT]);
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stderr, /^THROUGHPUT_EXE_MISSING: --daemon-exe \/nonexistent/m);
    assert.equal(existsSync(out), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a usage error exits 2', async () => {
  const r = await runBench(['--platform', 'bsd']);
  assert.equal(r.status, 2);
  assert.match(r.stderr, /THROUGHPUT_USAGE/);
});

test('SIGTERM mid-run removes the isolated dirs and stops the staged daemon', { skip: process.platform === 'win32' ? 'POSIX signals' : false, timeout: 60_000 }, async () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'ferryx-throughput-test-'));
  // A daemon that starts and never reports ready: the bench is parked inside its isolated run.
  const exe = path.join(dir, 'debug', 'ferryx');
  const pidFile = path.join(dir, 'daemon.pid');
  mkdirSync(path.dirname(exe));
  writeFileSync(exe, `#!/bin/sh\necho $$ > '${pidFile}'\nexec sleep 300\n`);
  chmodSync(exe, 0o755);
  writeFileSync(path.join(dir, 'debug', 'ferryx-cli'), '');
  const before = new Set(readdirSync(tmpdir()).filter((n) => n.startsWith('ferryx-throughput-') && n !== path.basename(dir)));
  const child = spawn(process.execPath, [RUN, '--platform', host, '--isolated-daemon', '--daemon-exe', exe, '--commit', COMMIT, '--out', path.join(dir, 'out.json')], { stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', (d) => { stderr += d; });
  try {
    // The fake daemon writes its pid once the bench has staged and launched it.
    await new Promise((resolve) => {
      const w = watch(dir, () => { if (existsSync(pidFile)) { w.close(); resolve(); } });
      if (existsSync(pidFile)) { w.close(); resolve(); }
    });
    const mine = readdirSync(tmpdir()).filter((n) => n.startsWith('ferryx-throughput-') && n !== path.basename(dir) && !before.has(n));
    assert.equal(mine.length, 1, 'the run created exactly one isolated root');
    const daemonPid = Number((await import('node:fs')).readFileSync(pidFile, 'utf8').trim());
    const exited = new Promise((resolve) => child.once('close', resolve));
    child.kill('SIGTERM');
    assert.equal(await exited, 143, stderr);
    assert.match(stderr, /THROUGHPUT_INTERRUPTED: SIGTERM/);
    assert.equal(existsSync(path.join(tmpdir(), mine[0])), false, 'isolated root removed');
    assert.throws(() => process.kill(daemonPid, 0), (e) => e.code === 'ESRCH', 'staged daemon stopped');
    assert.equal(existsSync(path.join(dir, 'out.json')), false);
  } finally {
    child.kill('SIGKILL');
    rmSync(dir, { recursive: true, force: true });
  }
});
