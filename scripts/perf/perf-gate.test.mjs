import { afterAll, describe, expect, test } from 'bun:test';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import net from 'node:net';

import {
  CURSOR_POSITION_QUERY,
  CURSOR_POSITION_REPORT,
  GuardError,
  connectJsonLines,
  cursorQueryScanner,
  daemonEndpoint,
  makeLayout,
  settlePanes,
  stageSoakDaemon,
  takeBinaryFrames,
} from '../lib/perf-fixture.mjs';
import {
  defaultBin,
  seedPerfGateStorage,
  shownOutputLine,
  guiPanesHeld,
  guiRestoreProven,
  helperPtysHeld,
  liveSessionCount,
  main,
  guiSessionState,
  parseGateArgs,
  runCommand,
  windowsSurvivors,
  windowsCounterScript,
  windowsSamplerScript,
  workloadShortfall,
} from './perf-gate.mjs';

const EXE = process.platform === 'win32' ? '.exe' : '';

function fakeBins() {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-test-'));
  for (const name of ['ferryx', 'ferryx-ptykeeper', 'ferryx-remote-helper']) {
    writeFileSync(path.join(dir, name + EXE), '#!/bin/sh\n');
    chmodSync(path.join(dir, name + EXE), 0o755);
  }
  return dir;
}

describe('parseGateArgs', () => {
  const dir = fakeBins();
  const daemon = path.join(dir, `ferryx${EXE}`);

  test('defaults per scenario and sibling binaries of --daemon-bin', () => {
    const idle = parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o'], {}, 'linux');
    expect(idle).toMatchObject({ scenario: 'idle', sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off', maxRegress: 5, gates: 'none', settleS: 10 });
    expect(idle.keeperBin).toBe(path.join(dir, `ferryx-ptykeeper${EXE}`));
    expect(idle.helperBin).toBe(path.join(dir, `ferryx-remote-helper${EXE}`));
    expect(idle.guiBin).toBe(daemon);
    const busy = parseGateArgs(['busy', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '50'], {}, 'linux');
    expect(busy.bytesPerTick).toBe(12288);
    const helper = parseGateArgs(['helper', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '4', '--dag-subs', '2'], {}, 'linux');
    expect(helper).toMatchObject({ ptys: 4, dagSubs: 2 });
    const gated = parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o', '--gates', 'is', '--compare', 'b.json', '--max-regress', '10'], {}, 'linux');
    expect(gated).toMatchObject({ gates: 'is', compare: 'b.json', maxRegress: 10 });
  });

  test('--compare evaluates the Success-criteria gates unless --gates none opts out', () => {
    const base = ['idle', '--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(parseGateArgs([...base, '--compare', 'b.json'], {}, 'linux').gates).toBe('is');
    expect(parseGateArgs([...base, '--compare', 'b.json', '--gates', 'none'], {}, 'linux').gates).toBe('none');
    expect(parseGateArgs([...base, '--gates', 'is'], {}, 'linux').gates).toBe('is');
    expect(parseGateArgs(base, {}, 'linux').gates).toBe('none');
    expect(parseGateArgs([...base, '--settle-s', '0'], {}, 'linux').settleS).toBe(0);
    expect(() => parseGateArgs([...base, '--settle-s', '-1'], {}, 'linux')).toThrow(GuardError);
  });

  test('the measured binaries\' commit comes from --bin-git-sha or FERRYX_PERF_BIN_GIT_SHA', () => {
    const base = ['idle', '--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(parseGateArgs(base, {}, 'linux').binGitSha).toBeNull();
    expect(parseGateArgs([...base, '--bin-git-sha', 'abc1234'], {}, 'linux').binGitSha).toBe('abc1234');
    expect(parseGateArgs(base, { FERRYX_PERF_BIN_GIT_SHA: '2399406fd27bf809cabb3b45b08fb96d4bd6500e' }, 'linux').binGitSha).toHaveLength(40);
    expect(() => parseGateArgs([...base, '--bin-git-sha', 'HEAD'], {}, 'linux')).toThrow(GuardError);
  });

  test('the binaries\' source tree comes from --bin-source-dir or FERRYX_PERF_BIN_SOURCE_DIR', () => {
    const base = ['idle', '--daemon-bin', daemon, '--out', '/tmp/o'];
    const repoRoot = path.resolve(import.meta.dir, '..', '..');
    expect(parseGateArgs(base, {}, 'linux').binSourceDir).toBe(repoRoot);
    expect(parseGateArgs([...base, '--bin-source-dir', repoRoot + '/'], {}, 'linux').binSourceDir).toBe(repoRoot);
    expect(parseGateArgs(base, { FERRYX_PERF_BIN_SOURCE_DIR: repoRoot }, 'linux').binSourceDir).toBe(repoRoot);
    expect(() => parseGateArgs([...base, '--bin-source-dir', dir], {}, 'linux')).toThrow(/src-tauri\/Cargo.toml/);
  });

  test('refuses what cannot be measured honestly', () => {
    const base = ['--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(() => parseGateArgs(['nope', ...base], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', ...base, '--keeper', 'on'], {}, 'linux')).toThrow(/macOS-only/);
    expect(() => parseGateArgs(['idle', ...base, '--keeper', 'on'], {}, 'darwin')).not.toThrow();
    expect(() => parseGateArgs(['idle', ...base, '--bytes-per-tick', '10'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['busy', ...base, '--bytes-per-tick', '0'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', '--daemon-bin', daemon], {}, 'linux')).toThrow(/--out/);
    expect(() => parseGateArgs(['idle', ...base, '--gates', 'all'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', ...base, '--sessions', '1.5'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', '--daemon-bin', path.join(dir, 'missing'), '--out', '/tmp/o'], {}, 'linux')).toThrow(/not found/);
  });

  test('without --daemon-bin the cargo debug dir is used, never PATH', () => {
    expect(defaultBin('ferryx', { env: { CARGO_TARGET_DIR: '/x/target' } })).toBe(path.join(path.resolve('/x/target'), 'debug', `ferryx${EXE}`));
  });

  test('an incomparable --compare baseline is refused before anything is spawned, exit 2 from the CLI', async () => {
    const baselineFile = path.join(dir, 'baseline.json');
    writeFileSync(baselineFile, JSON.stringify({ scenario: 'idle', platform: 'plan9-mips', params: { sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off' } }));
    const argv = ['idle', '--daemon-bin', daemon, '--out', path.join(dir, 'out'), '--compare', baselineFile];
    await expect(main(argv)).rejects.toThrow(/not comparable.*platform plan9-mips/);
    const cli = Bun.spawn([process.execPath, path.join(import.meta.dir, 'perf-gate.mjs'), ...argv], { stdout: 'pipe', stderr: 'pipe' });
    const [stderr, code] = await Promise.all([new Response(cli.stderr).text(), cli.exited]);
    expect(code).toBe(2);
    expect(stderr).toContain('GUARD --compare baseline is not comparable');
  });

  afterAll(() => rmSync(dir, { recursive: true, force: true }));
});

describe('runCommand', () => {
  test('a hung sampler command is killed at its deadline and reported, not awaited', async () => {
    const started = Date.now();
    const result = await runCommand(['sleep', '30'], { timeoutMs: 200 });
    expect(result.timedOut).toBe(true);
    expect(Date.now() - started).toBeLessThan(5000);
  });

  test('a finished command returns its stdout and status', async () => {
    const result = await runCommand(['sh', '-c', 'printf ok; exit 3'], { timeoutMs: 5000 });
    expect(result).toMatchObject({ stdout: 'ok', status: 3, timedOut: false });
  });

  test('a missing executable is a failed result, not a throw', async () => {
    const result = await runCommand(['/nonexistent/perf-gate-binary'], { timeoutMs: 1000 });
    expect(result.status === null || result.status !== 0).toBe(true);
  });
});

describe('windows sampler scripts', () => {
  test('pids are embedded as integers and the loop samples once a second', () => {
    const script = windowsSamplerScript([10, '20; Remove-Item x']);
    expect(script).toContain('$targets=@(10,NaN)');
    expect(script).toContain('Start-Sleep -Milliseconds 1000');
    expect(script).not.toContain('$pid=');
  });

  test('the counter process name is sanitised', () => {
    const script = windowsCounterScript("ferryx'; rm");
    expect(script).toContain('\\Thread(ferryxrm*)\\Context Switches/sec');
  });
});

describe('windows teardown sweep', () => {
  test('a snapshot row survives only while the same process (pid and creation time) is still there', () => {
    const snapshot = [{ pid: 11, comm: 'conhost.exe', created: '1' }, { pid: 12, comm: 'pwsh.exe', created: '2' }, { pid: 13, comm: 'git.exe', created: '3' }];
    const table = [{ pid: 11, comm: 'conhost.exe', created: '1' }, { pid: 12, comm: 'notepad.exe', created: '9' }];
    expect(windowsSurvivors(snapshot, table).map((row) => row.pid)).toEqual([11]);
    expect(windowsSurvivors(snapshot, [])).toEqual([]);
  });
});

describe('gui seeding', () => {
  const seeded = guiSessionState({ workspaceId: 'ws', repoRoot: '/r', backendIds: ['b1', 'b2'], daemonEpoch: 7, seed: 'SEED1', now: 1, incarnations: new Map([['b1', 'i1']]) });

  test('one shell tab per backend session, bound to the daemon epoch', () => {
    const workspace = seeded.workspaces.ws;
    expect(seeded.activeWorkspaceId).toBe('ws');
    expect(workspace.layout.tabs).toHaveLength(2);
    expect(Object.values(workspace.terminalSessions).map((session) => [session.backendSessionId, session.daemonEpoch, session.incarnation])).toEqual([['b1', '7', 'i1'], ['b2', '7', null]]);
    expect(workspace.perfGateSeed).toBe('SEED1');
  });

  test('restore is proven only by a re-save without the marker and with every backend id', () => {
    expect(guiRestoreProven(JSON.stringify(seeded), ['b1', 'b2'], 'SEED1')).toBe(false);
    const resaved = JSON.parse(JSON.stringify(seeded));
    delete resaved.workspaces.ws.perfGateSeed;
    expect(guiRestoreProven(JSON.stringify(resaved), ['b1', 'b2'], 'SEED1')).toBe(true);
    expect(guiRestoreProven(JSON.stringify(resaved), ['b1', 'b3'], 'SEED1')).toBe(false);
    expect(guiRestoreProven(null, ['b1'], 'SEED1')).toBe(false);
  });
});

describe('gui frontend seeding', () => {
  test('the served index drops stored project lists and tips before the app script runs', () => {
    const html = seedPerfGateStorage('<html><head><script type="module" src="/app.js"></script></head></html>');
    const removal = html.indexOf('localStorage.removeItem');
    expect(removal).toBeGreaterThan(html.indexOf('<head>'));
    expect(removal).toBeLessThan(html.indexOf('/app.js'));
    for (const key of ['ferryx.projects', 'ferryx.active-project', 'rorca.projects', 'orca.active-project']) {
      expect(html).toContain(JSON.stringify(key));
    }
    expect(html).toContain('featureTipsEnabled:false');
    expect(html.indexOf('featureTipsEnabled')).toBeLessThan(html.indexOf('/app.js'));
  });

  test('shown output lines are fixed-width, so the first and last line each match once', () => {
    expect(shownOutputLine(1)).toBe(`perf-gate shown line 0000001 ${'y'.repeat(40)}`);
    expect(shownOutputLine(40000).startsWith('perf-gate shown line 0040000 ')).toBe(true);
  });
});

describe('end-of-window workload check', () => {
  const described = {
    sessions: [
      { backendId: 'a', localChildPid: 11, readerOpen: true },
      { backendId: 'b', localChildPid: 12, readerOpen: false },
      { backendId: 'c', localChildPid: 13, readerOpen: true },
      { backendId: 'd', localChildPid: null, readerOpen: true },
      { backendId: 'zz', localChildPid: 14, readerOpen: true },
    ],
  };

  test('a session counts only while listed, its reader is open and its shell is alive', () => {
    expect(liveSessionCount(described, ['a', 'b', 'c', 'd'])).toBe(3);
    expect(liveSessionCount(described, ['a', 'b', 'c', 'd'], (pid) => pid !== 13)).toBe(2);
    expect(liveSessionCount(null, ['a'])).toBe(0);
  });

  test('helper PTYs are matched by target value, not object identity', () => {
    const spawned = [{ hostId: 'h', ownerId: 'o', sessionId: 's1' }, { hostId: 'h', ownerId: 'o', sessionId: 's2' }];
    const listed = [
      { target: { sessionId: 's1', ownerId: 'o', hostId: 'h' }, exited: false },
      { target: { hostId: 'h', ownerId: 'o', sessionId: 's2' }, exited: true },
      { target: { hostId: 'h', ownerId: 'o', sessionId: 'other' }, exited: false },
    ];
    expect(helperPtysHeld(listed, spawned)).toBe(1);
    expect(helperPtysHeld(null, spawned)).toBe(0);
  });

  test('GUI panes still held in session_state.json', () => {
    expect(guiPanesHeld('{"x":"a","y":"c"}', ['a', 'b', 'c'])).toBe(2);
    expect(guiPanesHeld(null, ['a'])).toBe(0);
  });

  test('anything short of what was set up is named; a full workload is empty', () => {
    const expected = { liveSessions: 4, keeperOwned: 4, guiPanes: 4 };
    expect(workloadShortfall(expected, { liveSessions: 4, keeperOwned: 4, guiPanes: 4 })).toEqual([]);
    expect(workloadShortfall(expected, { liveSessions: 3, keeperOwned: 4 })).toEqual(['liveSessions 3/4', 'guiPanes unknown/4']);
    expect(workloadShortfall({ helperPtys: 4 }, { helperPtys: 0 })).toEqual(['helperPtys 0/4']);
  });
});

function binaryFrame(kind, payload, { sequence = 0n, readMicros = null } = {}) {
  const header = Buffer.alloc(20);
  header[0] = kind;
  header[1] = readMicros === null ? 0 : 1;
  header.writeBigUInt64LE(sequence, 4);
  header.writeUInt32LE(payload.length, 12);
  const extension = readMicros === null ? Buffer.alloc(0) : Buffer.alloc(8);
  if (readMicros !== null) extension.writeBigUInt64LE(readMicros);
  return Buffer.concat([header, extension, payload]);
}

describe('binary attach stream (binaryStreamV1)', () => {
  test('takeBinaryFrames splits output and JSON frames and keeps a partial tail', () => {
    const output = binaryFrame(1, Buffer.from('hello\n\x00'), { sequence: 7n, readMicros: 5n });
    const exit = binaryFrame(2, Buffer.from(JSON.stringify({ type: 'exit', sessionId: 's', exitCode: 3 })));
    const wire = Buffer.concat([output, exit]);
    const { frames, rest } = takeBinaryFrames(wire.subarray(0, wire.length - 1));
    expect(frames).toEqual([{ type: 'output', sequence: 7, byteLength: 7, payload: Buffer.from('hello\n\x00') }]);
    expect(rest.length).toBe(exit.length - 1);
    expect(takeBinaryFrames(wire).frames[1]).toEqual({ type: 'exit', sessionId: 's', exitCode: 3 });
  });

  test('an acknowledged attach switches the connection to binary; an unacknowledged one stays JSON', async () => {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'perf-binary-'));
    const socketPath = path.join(dir, 's.sock');
    let acknowledge = false;
    const server = net.createServer((socket) => {
      let text = '';
      socket.on('data', (chunk) => {
        text += chunk.toString();
        for (let index = text.indexOf('\n'); index !== -1; index = text.indexOf('\n')) {
          const request = JSON.parse(text.slice(0, index));
          text = text.slice(index + 1);
          if (request.type === 'handshake') socket.write(`${JSON.stringify({ type: 'handshakeOk', version: 6, pid: 1, epoch: 1 })}\n`);
          if (request.type !== 'attach') continue;
          expect(request.binaryOutput).toBe(true);
          const answer = Buffer.from(`${JSON.stringify({ type: 'attachOk', sessionId: 's', binaryOutput: acknowledge || undefined })}\n`);
          const exit = { type: 'exit', sessionId: 's', exitCode: 0 };
          const stream = acknowledge
            ? Buffer.concat([binaryFrame(1, Buffer.alloc(1000, 0x0a)), binaryFrame(2, Buffer.from(JSON.stringify(exit)))])
            : Buffer.from(`${JSON.stringify({ type: 'output', sessionId: 's', sequence: 1, data: Buffer.alloc(1000, 0x0a).toString('base64') })}\n${JSON.stringify(exit)}\n`);
          socket.write(Buffer.concat([answer, stream]));
        }
      });
    });
    await new Promise((resolve) => server.listen(socketPath, resolve));
    try {
      for (const ack of [false, true]) {
        acknowledge = ack;
        let bytes = 0;
        let exited;
        const exitSeen = new Promise((resolve) => { exited = resolve; });
        const connection = await connectJsonLines(socketPath, 5_000, 5_000, (frame) => {
          if (frame.type === 'output') bytes += frame.byteLength ?? Buffer.from(frame.data, 'base64').length;
          if (frame.type === 'exit') exited(frame);
        });
        expect((await connection.call({ type: 'handshake', version: 6 })).type).toBe('handshakeOk');
        const attached = await connection.call({ type: 'attach', sessionId: 's', afterSequence: 0, binaryOutput: true });
        expect(attached.binaryOutput === true).toBe(ack);
        expect((await exitSeen).exitCode).toBe(0);
        expect(bytes).toBe(1000);
        connection.close();
      }
    } finally {
      server.close();
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('stageSoakDaemon', () => {
  // maho-mac, base 229fbc47a binaries driven by a newer harness checkout: the keeper generation must
  // be the version the measured daemon was built with, not this checkout's, or --keeper on is refused.
  test('names the keeper generation after the source tree the binaries were built from', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-stage-'));
    try {
      const src = path.join(root, 'src');
      mkdirSync(path.join(src, 'src-tauri'), { recursive: true });
      mkdirSync(path.join(src, 'crates', 'ferryx-ptykeeper', 'src'), { recursive: true });
      writeFileSync(path.join(src, 'src-tauri', 'Cargo.toml'), '[package]\nname = "ferryx"\nversion = "2026.1208.1"\n');
      writeFileSync(path.join(src, 'crates', 'ferryx-ptykeeper', 'Cargo.toml'), '[package]\nname = "ferryx-ptykeeper"\nversion = "0.1.0"\n');
      writeFileSync(path.join(src, 'crates', 'ferryx-ptykeeper', 'src', 'lib.rs'), 'pub const PROTOCOL_MAJOR: u16 = 3;\npub const PROTOCOL_MINOR: u16 = 1;\n');
      const bins = fakeBins();
      const layout = makeLayout(path.join(root, 'run'));
      const staged = stageSoakDaemon(layout, path.join(bins, `ferryx${EXE}`), path.join(bins, `ferryx-ptykeeper${EXE}`), 'darwin', src);
      expect(staged).toBe(path.join(layout.root, 'Ferryx.app', 'Contents', 'MacOS', 'ferryx'));
      const manifest = JSON.parse(readFileSync(path.join(layout.root, 'Ferryx.app', 'Contents', 'Resources', 'keeper', 'keeper.json'), 'utf8'));
      expect(manifest).toMatchObject({ version: '2026.1208.1', crateVersion: '0.1.0', protocolMajor: 3, protocolMinor: 1 });
      expect(stageSoakDaemon(layout, path.join(bins, `ferryx${EXE}`), path.join(bins, `ferryx-ptykeeper${EXE}`), 'linux', src)).toBe(path.join(bins, `ferryx${EXE}`));
      rmSync(bins, { recursive: true, force: true });
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});

describe('daemon endpoints', () => {
  test('unix uses the sockets; Windows reads the published loopback ports and per-boot tokens', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-endpoint-'));
    try {
      const layout = makeLayout(root);
      expect(daemonEndpoint(layout, 'data', 'linux')).toEqual({ path: layout.daemonSocket });
      expect(daemonEndpoint(layout, 'control', 'darwin')).toEqual({ path: layout.controlSocket });
      mkdirSync(layout.runtime, { recursive: true });
      expect(daemonEndpoint(layout, 'data', 'win32')).toBeNull();
      writeFileSync(path.join(layout.runtime, 'daemon.port'), '51234');
      writeFileSync(path.join(layout.runtime, 'daemon.token'), 'data-token\n');
      writeFileSync(path.join(layout.runtime, 'control.port'), '51235\n');
      expect(daemonEndpoint(layout, 'control', 'win32')).toBeNull();
      writeFileSync(path.join(layout.runtime, 'control.token'), 'control-token');
      expect(daemonEndpoint(layout, 'data', 'win32')).toEqual({ host: '127.0.0.1', port: 51234, token: 'data-token' });
      expect(daemonEndpoint(layout, 'control', 'win32')).toEqual({ host: '127.0.0.1', port: 51235, token: 'control-token' });
      writeFileSync(path.join(layout.runtime, 'daemon.port'), 'not a port');
      expect(daemonEndpoint(layout, 'data', 'win32')).toBeNull();
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test('a token endpoint sends its token on the first frame only', async () => {
    const lines = [];
    const server = net.createServer((socket) => {
      let buffer = '';
      socket.on('data', (chunk) => {
        buffer += chunk.toString('utf8');
        let index;
        while ((index = buffer.indexOf('\n')) !== -1) {
          lines.push(JSON.parse(buffer.slice(0, index)));
          buffer = buffer.slice(index + 1);
          socket.write('{"type":"ok"}\n');
        }
      });
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    try {
      const connection = await connectJsonLines({ host: '127.0.0.1', port: server.address().port, token: 'boot-token' });
      await connection.call({ type: 'handshake', version: 6 });
      await connection.call({ type: 'listSessions' });
      connection.close();
      expect(lines).toEqual([{ type: 'handshake', version: 6, token: 'boot-token' }, { type: 'listSessions' }]);
    } finally {
      server.close();
    }
  });
});

describe('cursor position queries', () => {
  test('a query is counted once, also when it is split across chunks', () => {
    const scan = cursorQueryScanner();
    // The only bytes a maho-win ConPTY pane produced before it was answered.
    expect(scan(Buffer.from('G1s2bg==', 'base64'))).toBe(1);
    expect(scan(Buffer.from('prompt> \x1b['))).toBe(0);
    expect(scan(Buffer.from('6nxx'))).toBe(1);
    expect(scan(Buffer.from(`${CURSOR_POSITION_QUERY}a${CURSOR_POSITION_QUERY}`))).toBe(2);
    expect(scan(Buffer.from('x'.repeat(4096)))).toBe(0);
  });

  // A fake daemon whose one pane has sent only a query (the maho-win ConPTY case) and prints its
  // prompt once `printsAfterAnswer` and the answer arrives.
  async function settleAgainstFakePane({ printsAfterAnswer, timeoutMs }) {
    let subscriber = null;
    const server = net.createServer((socket) => {
      subscriber = socket;
      let buffer = '';
      socket.on('data', (chunk) => {
        buffer += chunk.toString('utf8');
        let index;
        while ((index = buffer.indexOf('\n')) !== -1) {
          const frame = JSON.parse(buffer.slice(0, index));
          buffer = buffer.slice(index + 1);
          if (frame.type === 'handshake') socket.write('{"type":"handshakeOk","pid":4242}\n');
          if (frame.type === 'attach') {
            socket.write(`${JSON.stringify({ type: 'attachOk', history: Buffer.from(CURSOR_POSITION_QUERY).toString('base64') })}\n`);
          }
        }
      });
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const writes = [];
    const data = {
      call: async (request) => {
        writes.push(request);
        if (printsAfterAnswer) {
          subscriber.write(`${JSON.stringify({ type: 'output', sessionId: 's1', data: Buffer.from('PS C:\\> ').toString('base64') })}\n`);
        }
        return { type: 'writeOk' };
      },
    };
    try {
      const answered = await settlePanes({
        endpoint: { host: '127.0.0.1', port: server.address().port }, pid: 4242, data, sessionIds: ['s1'], timeoutMs,
      }).catch((error) => error);
      return { answered, writes };
    } finally {
      server.close();
    }
  }

  test('settlePanes answers a pane\'s query and returns once it prints its prompt', async () => {
    const { answered, writes } = await settleAgainstFakePane({ printsAfterAnswer: true, timeoutMs: 10_000 });
    expect(answered).toBe(1);
    expect(writes).toEqual([{ type: 'write', sessionId: 's1', data: Buffer.from(CURSOR_POSITION_REPORT).toString('base64') }]);
  });

  test('settlePanes fails a pane that prints nothing besides its query', async () => {
    const { answered, writes } = await settleAgainstFakePane({ printsAfterAnswer: false, timeoutMs: 300 });
    expect(answered.code).toBe('PANE_SILENT');
    expect(writes.length).toBe(1);
  });
});
