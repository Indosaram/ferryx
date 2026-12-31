// Finds what belongs to a run or to one of its machines by the directory in its environment, which
// every child inherits, and lets the run cut one machine off from the shared relay.
import { readdirSync, readFileSync, readlinkSync } from 'node:fs';
import net from 'node:net';

import { waitUntil } from '../browser-vault-everywhere/cluster.mjs';

/** Living processes, but this one, whose environment names `directory`. */
export function processesOf(directory) {
  return readdirSync('/proc').filter((name) => /^\d+$/.test(name) && Number(name) !== process.pid).map(Number).filter((pid) => {
    try {
      return readFileSync(`/proc/${pid}/environ`, 'latin1').includes(directory) && !/^State:\s+Z/m.test(readFileSync(`/proc/${pid}/status`, 'utf8'));
    } catch {
      return false; // It ended meanwhile, or belongs to another user.
    }
  });
}

/** Ends them: asked first, then forced. */
export async function endProcesses(directory) {
  for (const [signal, timeoutMs] of [['SIGTERM', 5_000], ['SIGKILL', 5_000]]) {
    for (const pid of processesOf(directory)) {
      try { process.kill(pid, signal); } catch { /* It ended meanwhile. */ }
    }
    const gone = await waitUntil(() => processesOf(directory).length === 0, { timeoutMs, label: 'processes gone' }).then(() => true, () => false);
    if (gone) return;
  }
}

/** Sockets of these processes: inode numbers as text. */
function socketsOf(pids) {
  const inodes = new Set();
  for (const pid of pids) {
    try {
      for (const fd of readdirSync(`/proc/${pid}/fd`)) {
        try {
          const inode = readlinkSync(`/proc/${pid}/fd/${fd}`).match(/^socket:\[(\d+)\]$/);
          if (inode) inodes.add(inode[1]);
        } catch { /* The descriptor was closed meanwhile. */ }
      }
    } catch { /* The process ended meanwhile. */ }
  }
  return inodes;
}

const tcpRows = (file) => readFileSync(file, 'utf8').trim().split('\n').slice(1).map((line) => {
  const [, local, remote, state, , , , , , inode] = line.trim().split(/\s+/);
  return { localPort: parseInt(local.split(':')[1], 16), remote, state, inode };
});

/** TCP connections of these processes that leave this machine; the run must have none. */
export function outsideConnections(directory) {
  const inodes = socketsOf(processesOf(directory));
  const loopback = /^(0100007F|[0-9A-F]{6}7F|0{24}01000000|0{16}FFFF0000[0-9A-F]{6}7F|0+):/;
  const [established, connecting] = ['01', '02'];
  return ['/proc/net/tcp', '/proc/net/tcp6'].flatMap(tcpRows)
    .filter(({ inode, state, remote }) => inodes.has(inode) && [established, connecting].includes(state) && !loopback.test(remote))
    .map(({ remote }) => remote);
}

/**
 * The run's public port in front of the relay. `cut(directory)` breaks every connection of the
 * machine whose processes name that directory and refuses new ones, as a lost network does.
 */
export async function serveGate({ port, targetPort }) {
  const pairs = new Set();
  let away = null;
  const isAway = (localPort, inodes = socketsOf(processesOf(away))) =>
    tcpRows('/proc/net/tcp').some((row) => row.localPort === localPort && inodes.has(row.inode));
  const server = net.createServer((client) => {
    if (away && isAway(client.remotePort)) { client.resetAndDestroy(); return; }
    const upstream = net.connect(targetPort, '127.0.0.1');
    const pair = { client, upstream, port: client.remotePort };
    pairs.add(pair);
    client.pipe(upstream).pipe(client);
    const end = () => { pairs.delete(pair); client.destroy(); upstream.destroy(); };
    for (const socket of [client, upstream]) socket.on('error', end).on('close', end);
  });
  await new Promise((resolve, reject) => { server.once('error', reject); server.listen(port, '127.0.0.1', resolve); });
  return {
    cut(directory) {
      away = directory;
      const inodes = socketsOf(processesOf(directory));
      for (const pair of [...pairs]) {
        if (isAway(pair.port, inodes)) { pair.client.resetAndDestroy(); pair.upstream.destroy(); }
      }
    },
    restore() { away = null; },
    close() { for (const pair of pairs) pair.client.destroy(); server.close(); },
  };
}
