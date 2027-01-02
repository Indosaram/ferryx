#!/usr/bin/env bun
// Two real Ferryx desktops and two phone pages on isolated daemons, compared with the owner's
// documents after every step of the all-device continuity plan. Linux only.
//   bun scripts/qa/all-device-sync/run.mjs --evidence DIR [--old-machine a|b] [--new-app]
//     [--until gate|paired] [--rounds N] [--pace MS] [--successors new|old,...] [--cut b] [--lose tab|session] [--build DIR]
// --old-machine  that machine runs the build of the commit before the change (OLD_COMMIT)
// --old-commit   the commit of the old build in place of OLD_COMMIT, for example that of a release
// --new-app      only the daemon of the old machine is old, as after an update its app restarted for
// --until        stop after an earlier stage; takeovers hands every terminal of two worktrees round
//                all four clients --rounds times instead of the steps; contention lets three clients
//                take one terminal from each other during and after each of --rounds handovers
// --pace         how long a refused client reads before it takes the terminal back in contention
// --successors   the builds machine a's daemon hands over to, one a round and from the first again; by
//                default the build that machine runs
// --cut b        take desktop B's link down before the first step: the comparison has to fail
// --lose         take a tab or a session of both desktops away after the paired stage: that has to fail
// --build DIR    keep the built programs there and use what an earlier run left; by default every
//                run builds this checkout
//
// The account server, relay, daemons, apps and pages all run on 127.0.0.1 in directories of the
// run; processes.mjs finds everything that was started by the run directory in its environment.
import { cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';

import { IsolatedCluster, makeQaRunId, resolveBinaries } from '../browser-vault-everywhere/cluster.mjs';
import { assertOwnDirectory } from './compare.mjs';
import { endProcesses, processesOf } from './processes.mjs';
import { scenario } from './scenario.mjs';

const here = import.meta.dir;
const repoRoot = path.resolve(here, '../../..');
const { values: options } = parseArgs({ options: {
  evidence: { type: 'string' },
  'old-machine': { type: 'string' },
  'new-app': { type: 'boolean', default: false },
    'old-commit': { type: 'string' },
  until: { type: 'string', default: 'steps' },
  rounds: { type: 'string', default: '10' },
  pace: { type: 'string', default: '1500' },
  successors: { type: 'string' },
  cut: { type: 'string' },
  lose: { type: 'string' },
  build: { type: 'string' },
} });
const fail = (message) => { console.error(`all-device-sync: ${message}`); process.exit(2); };
if (process.platform !== 'linux') fail('Linux only');
if (!options.evidence) fail('--evidence DIR is required');
if (!['phones', 'gate', 'paired', 'takeovers', 'outages', 'handover', 'contention', 'steps'].includes(options.until)) fail('--until takes phones, gate, paired, takeovers, outages, handover, contention or steps');
if (!(Number(options.pace) >= 0)) fail('--pace takes milliseconds');
if (!(Number(options.rounds) > 0)) fail('--rounds takes a number');
if (![undefined, 'a', 'b'].includes(options['old-machine'])) fail('--old-machine takes a or b');
if (options['new-app'] && !options['old-machine']) fail('--new-app needs --old-machine');
if (options['old-commit'] && !/^[0-9a-f]{40}$/.test(options['old-commit'])) fail('--old-commit takes a full commit id');
const OLD_COMMIT = options['old-commit'] ?? '16bd078158ef772178d6bd7d3c86848b57886a27';
const successors = options.successors?.split(',') ?? [options['old-machine'] === 'a' ? 'old' : 'new'];
if (!successors.every((name) => ['new', 'old'].includes(name))) fail('--successors takes new and old, separated by commas');
if (![undefined, 'b'].includes(options.cut)) fail('--cut takes b');
if (![undefined, 'tab', 'session'].includes(options.lose)) fail('--lose takes tab or session');

const evidence = assertOwnDirectory('evidence', options.evidence);
const runId = makeQaRunId();
// Short: the browser engine keeps a socket below it, and a Unix socket's path ends at 107 bytes.
const runDir = assertOwnDirectory('run directory', path.join(process.env.HOME, '.cache', `ads-${runId}`));
// Socket paths have to stay short, so the runtime directories are not under the run directory.
const runtimeDir = assertOwnDirectory('runtime directory', `/tmp/ads-${runId}`);
if (process.env.FERRYX_RUNTIME_DIR) assertOwnDirectory('FERRYX_RUNTIME_DIR', process.env.FERRYX_RUNTIME_DIR);
rmSync(evidence, { recursive: true, force: true });
mkdirSync(path.join(evidence, 'logs'), { recursive: true });
mkdirSync(runDir, { recursive: true, mode: 0o700 });

const buildDir = options.build ? assertOwnDirectory('build directory', options.build) : path.join(runDir, 'build');
const report = { passed: false, runId, oldMachine: options['old-machine'] ?? null, newApp: options['new-app'], successors, until: options.until, cut: options.cut ?? null, lose: options.lose ?? null, failures: [], steps: [] };
let cluster = null;
let oldCheckout = null;
let cleaning = null;
const clean = () => (cleaning ??= (async () => {
  // What the daemons and the units of their successors logged, while their directories exist.
  for (const [from, name] of [[path.join(runDir, 'cluster'), 'machines'], [runtimeDir, 'runtime']]) {
    for (const file of existsSync(from) ? new Bun.Glob('**/*.log').scanSync({ cwd: from, dot: true }) : []) {
      const into = path.join(evidence, 'logs', name, file);
      mkdirSync(path.dirname(into), { recursive: true });
      cpSync(path.join(from, file), into);
    }
  }
  // The run directory goes below, once the server logs are out of it.
  await cluster?.cleanup({ keepRunDir: true });
  await endProcesses(runDir);
  const serverLogs = path.join(runDir, 'cluster', 'logs');
  if (existsSync(serverLogs)) cpSync(serverLogs, path.join(evidence, 'logs', 'servers'), { recursive: true });
  if (oldCheckout) {
    for (const args of [['worktree', 'remove', '--force', oldCheckout], ['worktree', 'prune']]) {
      await Bun.spawn(['git', '-C', repoRoot, ...args], { stdout: 'ignore', stderr: 'ignore' }).exited;
    }
  }
  for (const directory of [runDir, runtimeDir]) rmSync(directory, { recursive: true, force: true });
  report.leftBehind = [
    ...[runDir, runtimeDir, oldCheckout].filter((directory) => directory && existsSync(directory)),
    ...processesOf(runDir).map((pid) => `process ${pid}`),
  ];
  if (report.leftBehind.length > 0) report.passed = false;
  writeFileSync(path.join(evidence, 'report.json'), `${JSON.stringify(report, null, 2)}\n`);
})());
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(signal, () => {
    report.error ??= `stopped by ${signal}`;
    report.passed = false;
    void clean().finally(() => process.exit(130));
  });
}

/** Runs one command to its end; its environment names the run directory, so a signal ends it too. */
async function spawn(argv, { log, cwd = repoRoot, env = process.env, stdout } = {}) {
  const file = log ? Bun.file(path.join(evidence, 'logs', log)) : 'inherit';
  const child = Bun.spawn(argv, { cwd, env: { ...env, ADS_RUN: runDir }, stdin: 'ignore', stdout: stdout ?? file, stderr: file });
  const text = stdout === 'pipe' ? await new Response(child.stdout).text() : '';
  const code = await child.exited;
  if (code !== 0) throw new Error(`${argv.join(' ')} exited ${code}`);
  return text;
}

try {
  const tools = Object.fromEntries((await spawn(['bash', path.join(here, 'setup.sh'), path.join(buildDir, 'tools')], { stdout: 'pipe' }))
    .trim().split('\n').map((line) => line.split('=')));
  const binaries = await build(repoRoot, path.join(buildDir, 'new'), 'new', true);
  const machines = { a: binaries, b: binaries };
  const builds = { new: binaries };
  if (options['old-machine'] || successors.includes('old')) builds.old = await build(null, path.join(buildDir, 'old'), 'old', false);
  if (options['old-machine']) machines[options['old-machine']] = builds.old;
  // One launcher serves both machines: each finds its own build by its environment.
  const launchers = path.join(runDir, 'launch');
  mkdirSync(launchers);
  for (const name of ['ferryx', 'ferryx-cli']) {
    writeFileSync(path.join(launchers, name), `#!/bin/sh\nexec "$ADS_BIN/${name}" "$@"\n`, { mode: 0o755 });
  }
  cluster = new IsolatedCluster({
    runId, runDir: path.join(runDir, 'cluster'), runtimeBaseDir: runtimeDir, skipEngine: true,
    binaries: { ...binaries, ferryx: path.join(launchers, 'ferryx'), cli: path.join(launchers, 'ferryx-cli') },
  });
  await scenario({ cluster, plan: { runId, runDir, evidence, tools, binaries, machines, successors: successors.map((name) => ({ name, cli: builds[name].cli })) }, options, report });
  report.passed = report.failures.length === 0;
} catch (error) {
  report.error ??= error.stack;
  console.error(error);
}
await clean();
// A job on a runner leaves nothing but its log, so a failure takes what its pages say along. Without
// the sign-in of the run: dumps hold names and sizes only.
if (!report.passed && process.env.GITHUB_ACTIONS) {
  const kept = readdirSync(evidence).filter((name) => /^(page-|error-|refused-again-)/.test(name) && !name.includes('-saved.json'));
  const packed = await new Response(Bun.spawn(['tar', 'czf', '-', '-C', evidence, 'report.json', 'logs/scenario.log', ...kept], { stdout: 'pipe', stderr: 'inherit' }).stdout).arrayBuffer();
  for (const line of Buffer.from(packed).toString('base64').match(/.{1,1400}/g) ?? []) console.log(`EVIDENCE:${line}`);
}
console.log(`all-device-sync: ${report.passed ? 'PASS' : 'FAIL'}; report in ${path.join(evidence, 'report.json')}`);
process.exit(report.passed ? 0 : 1);

/** Builds one checkout (the old commit without one) and copies what the run starts, so the shared target may change meanwhile. */
async function build(checkout, into, name, withServers) {
  const kept = path.join(into, 'build.json');
  // A kept build of other sources would judge a program nobody asked about.
  const sources = (await spawn(['git', '-C', repoRoot, 'rev-parse', ...['Cargo.lock', 'src-tauri', 'crates', 'ui'].map((entry) => `${checkout ? 'HEAD' : OLD_COMMIT}:${entry}`)], { stdout: 'pipe' })).trim().split('\n').join(' ');
  if (existsSync(kept)) {
    const built = JSON.parse(readFileSync(kept, 'utf8'));
    if (built.sources === sources) return built;
  }
  if (!checkout) {
    checkout = oldCheckout = path.join(path.dirname(repoRoot), `ads-old-${runId}`);
    await spawn(['git', '-C', repoRoot, 'worktree', 'add', '--detach', checkout, OLD_COMMIT], { log: 'old-checkout.log' });
  }
  const step = (label, argv, env) => {
    console.log(`all-device-sync: ${name} ${label}`);
    return spawn(argv, { cwd: checkout, log: `build-${name}-${label}.log`, env: { ...process.env, ...env } });
  };
  await step('submodules', ['git', 'submodule', 'update', '--init', 'src-tauri/vendor/ghostty']);
  await step('install', ['bun', 'install', '--frozen-lockfile']);
  await step('install-ui', ['bun', 'install', '--cwd', 'ui', '--frozen-lockfile']);
  await step('ffmpeg', ['bun', 'scripts/fetch-ffmpeg.mjs']);
  await step('ui', ['bun', 'run', '--cwd', 'ui', 'build']);
  if (withServers) await step('ui-mobile', ['bun', 'run', '--cwd', 'ui', 'build:mobile']);
  // The debug build trusts a local relay without TLS; custom-protocol embeds the built client;
  // local-split-qa gives each daemon a gateway port of its own.
  await step('desktop', ['cargo', 'build', '--locked', '--manifest-path', 'src-tauri/Cargo.toml', '--bin', 'ferryx', '--bin', 'ferryx-cli', '--features', 'tauri/custom-protocol,local-split-qa']);
  if (withServers) await step('servers', ['cargo', 'build', '--locked', '-p', 'ferryx-account', '--bin', 'ferryx-account', '-p', 'ferryx-relay', '--bin', 'ferryx-relay']);
  const built = resolveBinaries(checkout);
  mkdirSync(into, { recursive: true });
  const result = { sources };
  for (const role of withServers ? ['ferryx', 'cli', 'account', 'relay'] : ['ferryx', 'cli']) {
    if (!built[role]) throw new Error(`the ${name} build left no ${role} binary`);
    result[role] = path.join(into, path.basename(built[role]));
    cpSync(built[role], result[role]);
  }
  // The app finds FFmpeg beside itself (src-tauri/build.rs).
  const sdk = path.join(checkout, 'src-tauri/resources/ffmpeg/sdk/lib');
  if (existsSync(sdk)) cpSync(sdk, path.join(into, 'ffmpeg'), { recursive: true, dereference: true });
  if (withServers) {
    result.phoneDist = path.join(into, 'phone');
    cpSync(path.join(checkout, 'ui/dist-mobile'), result.phoneDist, { recursive: true });
  }
  writeFileSync(kept, JSON.stringify(result));
  return result;
}
