import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, watch, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  CLI_COMMANDS, CLI_MEASURES, DEFAULT_CLI_RUNS, DEFAULT_PAYLOAD_BYTES, DEFAULT_RUNS, THROUGHPUT_SCHEMA, ThroughputError,
  FrameReader, HELPER_BUNDLE_NAME, SEED_SESSION_ID, SEED_TAB_ID, assertExecutables, benchEnv, buildLabel, bundleInfoPlist,
  calculateMiBps, countPayloadBytes, createPayloadCounter, detectBuildProfile, doneMarker, exeProvenance,
  ffmpegSourceCandidates, guiSessionSeed, isFfmpegLibrary, macosHelperBundle, parseArgs, payloadCommand, plistVersion,
  prepareBenchHome, seedGuiLayout, stageFfmpeg, startMarker, summarizeColdStart, summarizeLatency, summarizePty,
  validateThroughput, workspaceIdForRoot,
} from './run.mjs';

const RUN = fileURLToPath(new URL('./run.mjs', import.meta.url));
const COMMIT = '5d5499806a1b207849778f488b4e3e7b821a751b';

const SHA = 'a'.repeat(64);
const MIB = 1024 * 1024;
const prov = (over = {}) => {
  const r = { source: 'cargo-target', version: '2026.1208.1', buildProfile: 'debug', commit: 'unknown', tree: 'unknown', ...over };
  return { ...r, label: buildLabel(r) };
};
const exe = (p, over = {}) => ({ path: p, sha256: SHA, ...prov(over) });
const DAEMON = exe('/t/debug/ferryx');
const GUI = exe('/t/debug/bundle/macos/Q.app/Contents/MacOS/ferryx', { tree: 'dirty' });
const sample = (ms, over = {}) => ({ payloadBytes: MIB, receivedBytes: MIB, droppedChunks: 0, ms, ...over });
const pty = (rows = [100, 20, 33.333, 50, 25].map((ms) => sample(ms))) => summarizePty(MIB, rows, DAEMON.label);
const cli = (runs = 20) => CLI_COMMANDS.map((argv) => summarizeLatency(argv, Array.from({ length: runs }, (_, i) => i + 1), DAEMON.label));
const doc = (over = {}) => ({
  schema: THROUGHPUT_SCHEMA,
  version: '2026.1208.1',
  commit: 'unknown',
  tree: 'unknown',
  platform: 'macos',
  date: '2026-12-08T00:00:00.000Z',
  buildProfile: 'debug',
  requested: { payloadBytes: MIB, runs: 5, cliRuns: 20 },
  executables: { daemon: DAEMON, cli: exe('/t/debug/ferryx-cli') },
  sessionCount: 1,
  pty: pty(),
  cli: cli(),
  coldStart: null,
  ...over,
});
const guiDoc = (over = {}) => doc({ executables: { ...doc().executables, gui: GUI }, coldStart: summarizeColdStart([2305, 1908.8, 1789.1, 2393.3, 1819.5], GUI.label), ...over });

const host = { darwin: 'macos', linux: 'linux', win32: 'windows' }[process.platform];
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
  const g = parseArgs(['--platform', 'macos', '--gui-exe', '/q/debug/Q.app/Contents/MacOS/ferryx', '--daemon-exe', '/A.app/Contents/MacOS/ferryx', '--build-profile', 'release', '--gui-dirty', '--gui-commit', 'unknown', '--clean'], { host: 'macos' });
  assert.deepEqual([g.daemonExe, g.cliExe, g.guiTree, g.guiCommit, g.tree, g.buildProfile], ['/A.app/Contents/MacOS/ferryx', '/A.app/Contents/MacOS/ferryx-cli', 'dirty', 'unknown', 'clean', 'release']);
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
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--commit', 'HEAD'],
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--gui-dirty'],
    ['--platform', 'linux', '--isolated-daemon', '--daemon-exe', 'x', '--gui-commit', 'abcdef1'],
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

test('payloadCommand emits the start marker, exactly the payload, then the done marker', () => {
  assert.equal(payloadCommand('linux', 268435456, 'r0'), "printf 'FXB_%s_GO\\n' 'r0'; head -c 268435456 /dev/zero | tr '\\0' 'a'; printf 'FXB_%s_DONE\\n' 'r0'\n");
  assert.equal(payloadCommand('macos', 10, 'r1'), "printf 'FXB_%s_GO\\n' 'r1'; head -c 10 /dev/zero | tr '\\0' 'a'; printf 'FXB_%s_DONE\\n' 'r1'\n");
  const win = payloadCommand('windows', 65536 * 2 + 5, 'r2');
  assert.match(win, /1\.\.2 \| ForEach-Object/);
  assert.match(win, /\[Console\]::Out\.Write\('a' \* 5\)/);
  assert.match(win, /'FXB_\{0\}_GO' -f 'r2'.*'FXB_\{0\}_DONE' -f 'r2'/);
  assert.ok(win.endsWith('\r') && !win.endsWith('\n'));
  // Echoed command lines must never contain the literal markers, or counting would start/stop early.
  for (const platform of ['linux', 'macos', 'windows']) {
    for (const bytes of [1, 4096, 65536, 65537]) {
      const line = payloadCommand(platform, bytes, 'r3');
      assert.ok(!line.includes(doneMarker('r3')) && !line.includes(startMarker('r3')), `${platform} ${bytes}`);
    }
  }
  assert.throws(() => payloadCommand('linux', 1, 'ra'), (e) => e.code === 'THROUGHPUT_INVALID', "a token holding 'a' would count");
});

test('payloadCommand on Windows emits no loop when the payload is under one chunk', () => {
  // PowerShell's `1..0` enumerates 1 and 0, which would write two extra chunks.
  const seed = payloadCommand('windows', 4096, 'seed');
  assert.ok(!/\.\./.test(seed), seed);
  assert.match(seed, /\[Console\]::Out\.Write\('a' \* 4096\)/);
  const exact = payloadCommand('windows', 65536, 'r0');
  assert.match(exact, /1\.\.1 \| ForEach-Object/);
  assert.ok(!/'a' \* 0\)/.test(exact), 'no empty tail write');
});

test('createPayloadCounter counts only 0x61 between its own markers, split anywhere', () => {
  const c = createPayloadCounter('r0');
  // Echo of the command (holds 'a's), a previous run's prompt and the start marker split in two.
  assert.equal(c.feed(Buffer.from("$ printf 'FXB_%s_GO' 'r0'; head ... tr '\\0' 'a'\r\nFXB_r")), false);
  assert.equal(c.bytes, 0, 'nothing counts before the start marker');
  assert.equal(c.feed(Buffer.from('0_GO\r\naaaa\x1b[K')), false);
  assert.equal(c.feed(Buffer.from('aa\r\nFXB_r')), false);
  assert.equal(c.feed(Buffer.from('0_DONE\r\n$ aaa')), true);
  assert.equal(c.bytes, 6, 'control sequences and CRLF are not payload');
  assert.equal(c.feed('aaaa'), true, 'stays done');
  assert.equal(c.bytes, 6);
  const big = createPayloadCounter('r1');
  big.feed(Buffer.from('FXB_r1_GO\n'));
  big.feed(Buffer.alloc(300_000, 0x61));
  assert.equal(big.feed(Buffer.from('aaFXB_r1_DONE')), true);
  assert.equal(big.bytes, 300_002);
  assert.equal(countPayloadBytes(Buffer.from('xaxa')), 2);
});

test('FrameReader cuts newline-delimited JSON across arbitrary Buffer splits', () => {
  const seen = [];
  const r = new FrameReader((v) => seen.push(v));
  const wire = Buffer.from('{"type":"output","data":"YQ=="}\n{"type":"writeOk"}\n{"a":1');
  for (let i = 0; i < wire.length; i += 7) r.push(wire.subarray(i, i + 7));
  r.push(Buffer.from('}\n'));
  assert.deepEqual(seen, [{ type: 'output', data: 'YQ==' }, { type: 'writeOk' }, { a: 1 }]);
});

test('summaries use the shared median/percentile helpers and keep their samples', () => {
  assert.equal(calculateMiBps(MIB, 500), 2);
  assert.throws(() => calculateMiBps(1, 0), (e) => e.code === 'THROUGHPUT_INVALID');
  const s = pty();
  assert.deepEqual([s.runs, s.medianMiBps, s.p95MiBps, s.p5MiBps, s.minMiBps], [5, 30, 50, 10, 10]);
  assert.deepEqual(s.samples[0], { payloadBytes: MIB, receivedBytes: MIB, droppedChunks: 0, ms: 100, mibps: 10 });
  assert.equal(s.build, DAEMON.label);
  const ms = Array.from({ length: 20 }, (_, i) => i + 1);
  const l = summarizeLatency(CLI_COMMANDS[0], ms, 'b');
  assert.deepEqual([l.argv, l.runs, l.p50Ms, l.p95Ms, l.build, l.samplesMs], [['api', 'list'], 20, 11, 20, 'b', ms]);
  assert.match(l.measures, /process start only.*never contacts the daemon/);
  assert.match(summarizeLatency(CLI_COMMANDS[1], ms).measures, /round trip to the isolated daemon/);
  assert.deepEqual(CLI_COMMANDS.map((a) => a.join(' ')), ['api list', 'agents list --json']);
  assert.deepEqual(summarizeColdStart([3, 1, 2.00049], 'g'), { runs: 3, medianMs: 2, build: 'g', samplesMs: [3, 1, 2] });
});

test('validateThroughput accepts both modes and refuses nulls and bad shapes', () => {
  assert.equal(validateThroughput(doc()).coldStart, null);
  assert.equal(validateThroughput(guiDoc()).coldStart.medianMs, 1908.8);
  const invalid = (e) => e.code === 'THROUGHPUT_INVALID';
  const nullField = (e) => e.code === 'THROUGHPUT_NULL_FIELD';
  assert.throws(() => validateThroughput(doc({ coldStart: guiDoc().coldStart })), (e) => invalid(e) && /executables.gui/.test(e.message));
  assert.throws(() => validateThroughput(doc({ commit: null })), nullField);
  assert.throws(() => validateThroughput(doc({ pty: { ...pty(), medianMiBps: null } })), (e) => nullField(e) && /medianMiBps/.test(e.message));
  assert.throws(() => validateThroughput(doc({ cli: [{ ...cli()[0], p50Ms: Number.NaN }, cli()[1]] })), nullField);
  assert.throws(() => validateThroughput(guiDoc({ coldStart: { ...guiDoc().coldStart, medianMs: null } })), nullField);
  const { coldStart, ...noCold } = doc();
  assert.equal(coldStart, null);
  assert.throws(() => validateThroughput(noCold), invalid);
  assert.throws(() => validateThroughput(doc({ schema: 'ferryx-footprint/v1' })), invalid);
  assert.throws(() => validateThroughput(doc({ platform: 'bsd' })), invalid);
  assert.throws(() => validateThroughput(doc({ date: 'yesterday' })), invalid);
  assert.throws(() => validateThroughput(doc({ buildProfile: 'release' })), invalid, 'top level must be the daemon');
  assert.throws(() => validateThroughput(doc({ commit: 'abcdef1' })), invalid, 'top level must be the daemon');
  assert.throws(() => validateThroughput(doc({ executables: { daemon: { ...DAEMON, sha256: 'nope' }, cli: DAEMON } })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: { ...DAEMON, tree: 'maybe' }, cli: DAEMON } })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: { ...DAEMON, commit: 'HEAD' }, cli: DAEMON } })), invalid);
  assert.throws(() => validateThroughput(doc({ executables: { daemon: { ...DAEMON, label: 'clean release' }, cli: DAEMON } })), invalid);
  assert.throws(() => validateThroughput(doc({ sessionCount: 0 })), invalid);
  assert.throws(() => validateThroughput(doc({ requested: { payloadBytes: MIB, runs: 4, cliRuns: 20 } })), invalid);
});

test('validateThroughput enforces the contract: coldStart, both CLI commands, recomputed summaries', () => {
  const invalid = (e) => e.code === 'THROUGHPUT_INVALID';
  // coldStart null with a GUI present.
  assert.throws(() => validateThroughput(guiDoc({ coldStart: null })), (e) => invalid(e) && /executables.gui is present/.test(e.message));
  // cli without agents list --json, out of order, extra, or with the wrong run count.
  const [api, agents] = cli();
  assert.throws(() => validateThroughput(doc({ cli: [api] })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: [agents, api] })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: [api, agents, api] })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: cli(19) })), (e) => invalid(e) && /ran 19 times, requested 20/.test(e.message));
  assert.throws(() => validateThroughput(doc({ cli: [{ ...api, measures: 'latency' }, agents] })), invalid);
  assert.throws(() => validateThroughput(doc({ cli: [{ ...api, p50Ms: 5 }, agents] })), (e) => invalid(e) && /do not match the samples/.test(e.message));
  assert.throws(() => validateThroughput(doc({ cli: [{ ...api, p95Ms: 99 }, agents] })), invalid);
  // pty summaries that do not match the samples, and non-positive samples.
  for (const key of ['medianMiBps', 'p95MiBps', 'p5MiBps', 'minMiBps']) {
    assert.throws(() => validateThroughput(doc({ pty: { ...pty(), [key]: 9999 } })), (e) => invalid(e) && new RegExp(key).test(e.message), key);
  }
  const bad = pty();
  bad.samples[2] = { ...bad.samples[2], mibps: -1 };
  assert.throws(() => validateThroughput(doc({ pty: bad })), (e) => invalid(e) && /mibps -1 must be positive/.test(e.message));
  const off = pty();
  off.samples[2] = { ...off.samples[2], mibps: 31 };
  assert.throws(() => validateThroughput(doc({ pty: off })), (e) => invalid(e) && /does not match/.test(e.message));
  assert.throws(() => validateThroughput(doc({ pty: pty([sample(10)]) })), invalid, 'fewer runs than requested');
  // coldStart median recomputed; runs as requested.
  assert.throws(() => validateThroughput(guiDoc({ coldStart: { ...guiDoc().coldStart, medianMs: 1500 } })), (e) => invalid(e) && /does not match the samples/.test(e.message));
  assert.throws(() => validateThroughput(guiDoc({ coldStart: summarizeColdStart([1, 2, 3], GUI.label) })), invalid);
  assert.throws(() => validateThroughput(guiDoc({ coldStart: { ...guiDoc().coldStart, build: DAEMON.label } })), invalid);
});

test('validateThroughput rejects a lossy or over-counted PTY run', () => {
  const lossy = (e) => e.code === 'THROUGHPUT_LOSSY';
  const rows = (over) => [100, 20, 33.333, 50, 25].map((ms, i) => sample(ms, i === 1 ? over : {}));
  assert.throws(() => validateThroughput(doc({ pty: pty(rows({ receivedBytes: MIB - 1 })) })), (e) => lossy(e) && new RegExp(`run 1: received ${MIB - 1} of ${MIB}`).test(e.message));
  assert.throws(() => validateThroughput(doc({ pty: pty(rows({ droppedChunks: 3 })) })), (e) => lossy(e) && /3 output chunks were dropped/.test(e.message));
  assert.throws(() => validateThroughput(doc({ pty: pty(rows({ receivedBytes: MIB + 1 })) })), (e) => e.code === 'THROUGHPUT_INVALID' && /more than/.test(e.message));
});

test('exeProvenance never reads the checkout HEAD: commit and tree are stated or unknown', () => {
  const plist = '<plist><dict><key>CFBundleShortVersionString</key>\n\t<string>2026.1208.1</string></dict></plist>';
  assert.equal(plistVersion(plist), '2026.1208.1');
  assert.equal(plistVersion('<plist/>'), null);
  assert.equal(bundleInfoPlist('/Applications/Ferryx.app/Contents/MacOS/ferryx'), '/Applications/Ferryx.app/Contents/Info.plist');
  assert.equal(bundleInfoPlist('/t/debug/ferryx'), null);
  const deps = { readPlist: () => plist, branchVersion: () => '2026.1208.2' };
  assert.deepEqual(
    exeProvenance('/Applications/Ferryx.app/Contents/MacOS/ferryx', { buildProfile: 'release' }, deps),
    { source: 'installed-app', version: '2026.1208.1', buildProfile: 'release', commit: 'unknown', tree: 'unknown', label: 'installed-app 2026.1208.1 release, tree state unknown, commit unknown' },
  );
  assert.deepEqual(exeProvenance('/t/debug/ferryx', {}, deps), { source: 'cargo-target', version: '2026.1208.2', buildProfile: 'debug', commit: 'unknown', tree: 'unknown', label: 'cargo-target 2026.1208.2 debug, tree state unknown, commit unknown' });
  const qa = exeProvenance('/t/debug/bundle/macos/Q.app/Contents/MacOS/ferryx', { tree: 'dirty' }, deps);
  assert.equal(qa.label, 'cargo-target 2026.1208.1 debug, dirty tree, commit unknown');
  assert.equal(exeProvenance('/t/release/ferryx', { commit: 'abcdef1', tree: 'clean' }, deps).label, 'cargo-target 2026.1208.2 release, clean tree, commit abcdef1');
});

test('benchEnv drops inherited Ferryx variables and names no path under the real home', () => {
  const root = '/r/ferryx-throughput-x';
  const layout = { root, runtime: '/tmp/ffp-x', data: `${root}/data`, sessions: `${root}/sessions` };
  const home = '/Users/someone';
  const env = benchEnv(layout, 'macos', {
    PATH: `${home}/.bun/bin:/usr/bin:${home}/.local/bin:/bin`, HOME: home, ZDOTDIR: `${home}/.zsh`, FPATH: `${home}/.oh-my-zsh/f`,
    NVM_DIR: `${home}/.nvm`, TMPDIR: '/var/folders/x/T/', SHELL: '/bin/zsh', LANG: 'en_US.UTF-8',
    FERRYX_SESSION_ID: 'user-pane', FERRYX_AGENT_STATE_PORT: '1', FERRYX_AGENT_STATE_TOKEN: 't', FERRYX_KEEPER_DIR: `${home}/.ferryx/keeper`,
    FERRYX_LEGACY_RUNTIME_DIR: '/tmp/rorca-501', FERRYX_FORWARDER_SOCKET: '/s', RORCA_X: '1', ORCA_Y: '1', FERRYX_DATA_DIR: '/user',
  }, home);
  for (const [key, value] of Object.entries(env)) assert.ok(!String(value).includes(home), `${key}=${value} names the real home`);
  assert.equal(env.PATH, '/usr/bin:/bin');
  assert.deepEqual([env.TMPDIR, env.SHELL, env.LANG], ['/var/folders/x/T/', '/bin/zsh', 'en_US.UTF-8']);
  for (const key of ['FERRYX_SESSION_ID', 'FERRYX_AGENT_STATE_PORT', 'FERRYX_AGENT_STATE_TOKEN', 'FERRYX_LEGACY_RUNTIME_DIR', 'FERRYX_FORWARDER_SOCKET', 'RORCA_X', 'ORCA_Y', 'ZDOTDIR', 'FPATH', 'NVM_DIR']) {
    assert.equal(key in env, false, key);
  }
  assert.deepEqual(
    [env.HOME, env.FERRYX_KEEPER_DIR, env.FERRYX_PTY_KEEPER_PLIST_PATH, env.FERRYX_DATA_DIR, env.FERRYX_RUNTIME_DIR, env.FERRYX_SESSION_DIR, env.FERRYX_DAEMON_PLIST_PATH, env.XDG_CONFIG_HOME],
    [`${root}/home`, `${root}/keeper`, `${root}/LaunchAgents/keeper.plist`, `${root}/data`, '/tmp/ffp-x', `${root}/sessions`, `${root}/LaunchAgents`, `${root}/home/.config`],
  );
  // Every location the run names lives under the run root or its runtime dir.
  for (const key of Object.keys(env).filter((k) => /^(FERRYX_|XDG_|HOME$)/.test(k) && !['FERRYX_DAEMON_SUPERVISOR_NAME'].includes(k))) {
    assert.ok(env[key].startsWith(root) || env[key].startsWith(layout.runtime), `${key}=${env[key]}`);
  }
  const win = benchEnv({ ...layout, root: 'C:/r' }, 'windows', { USERPROFILE: 'C:\\Users\\x', APPDATA: 'C:\\Users\\x\\AppData\\Roaming', Path: 'C:\\Users\\x\\bin;C:\\Windows' }, 'C:\\Users\\x');
  assert.equal(win.USERPROFILE, path.join('C:/r', 'home'));
  assert.ok(!String(win.APPDATA).includes('Users'));
});

test('benchEnv against this host names nothing under the real home, and the bench home has shell rc files', () => {
  const root = mkdtempSync(path.join(tmpdir(), 'ferryx-throughput-test-'));
  try {
    const env = benchEnv({ root, runtime: path.join(root, 'run'), data: path.join(root, 'data'), sessions: path.join(root, 'sessions') }, host);
    const realHome = homedir();
    for (const [key, value] of Object.entries(env)) assert.ok(!String(value).includes(realHome), `${key} names ${realHome}`);
    prepareBenchHome(env);
    assert.equal(readFileSync(path.join(env.HOME, '.zshrc'), 'utf8'), '');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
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
