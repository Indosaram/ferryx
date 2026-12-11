// Worker thread of child-watch.mjs: lists the direct children of each pid in a tight loop and
// feeds the fork tracker. Synchronous on purpose: the loop never yields to an event loop that a
// busy main thread could delay, and Atomics.wait is both the sleep and the stop signal.

import { readFileSync, readdirSync } from 'node:fs';

import { createForkTracker, observeChildren } from './child-watch.mjs';

/** Linux: the children files of every thread (a child belongs to the thread that cloned it). */
function linuxLister(pid) {
  let tasks = [];
  let tasksAt = 0;
  let procScan = false;
  const lister = {
    method: 'proc-task-children',
    list(now) {
      if (now - tasksAt >= 100) {
        try { tasks = readdirSync(`/proc/${pid}/task`); } catch { return null; }
        tasksAt = now;
      }
      if (procScan) return scan();
      const kids = [];
      let readable = 0;
      for (const tid of tasks) {
        let text;
        try { text = readFileSync(`/proc/${pid}/task/${tid}/children`, 'latin1'); } catch { continue; }
        readable += 1;
        for (const token of text.split(' ')) if (token) kids.push(Number(token));
      }
      if (readable === 0 && tasks.length > 0) {
        // No CONFIG_PROC_CHILDREN: every process's stat names its parent.
        procScan = true;
        lister.method = 'proc-stat-scan';
        lister.minIntervalMs = 20;
        return scan();
      }
      return kids;
    },
    comm(kid) {
      try { return readFileSync(`/proc/${kid}/comm`, 'utf8').trim(); } catch { return ''; }
    },
  };
  const scan = () => {
    const kids = [];
    for (const entry of readdirSync('/proc')) {
      if (!/^\d+$/.test(entry)) continue;
      let stat;
      try { stat = readFileSync(`/proc/${entry}/stat`, 'latin1'); } catch { continue; }
      const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
      if (Number(fields[1]) === pid) kids.push(Number(entry));
    }
    return kids;
  };
  return lister;
}

/** macOS: libproc proc_listchildpids / proc_name (no subprocess, no root). */
async function darwinLister(pid) {
  const { dlopen } = await import('bun:ffi');
  const { symbols } = dlopen('/usr/lib/libSystem.B.dylib', {
    proc_listchildpids: { args: ['i32', 'ptr', 'i32'], returns: 'i32' },
    proc_name: { args: ['i32', 'ptr', 'u32'], returns: 'i32' },
  });
  const buffer = new Int32Array(4096);
  const name = new Uint8Array(256);
  return {
    method: 'libproc-proc_listchildpids',
    list() {
      buffer.fill(0);
      if (symbols.proc_listchildpids(pid, buffer, buffer.byteLength) < 0) return null;
      // The return value is a count in some releases and a byte count in others; the buffer was
      // zeroed, so the pids are exactly its non-zero entries.
      const kids = [];
      for (const value of buffer) if (value > 0) kids.push(value);
      return kids;
    },
    comm(kid) {
      name.fill(0);
      const length = symbols.proc_name(kid, name, name.byteLength);
      return length > 0 ? new TextDecoder().decode(name.subarray(0, length)) : '';
    },
  };
}

/**
 * Windows: one Toolhelp32 snapshot per scan, shared by every watched pid. `timerResolution`
 * raises this process's timer resolution to 1 ms for the watch and gives it back afterwards.
 */
async function windowsSnapshot() {
  const { dlopen } = await import('bun:ffi');
  const winmm = dlopen('winmm.dll', {
    timeBeginPeriod: { args: ['u32'], returns: 'u32' },
    timeEndPeriod: { args: ['u32'], returns: 'u32' },
  }).symbols;
  const { symbols } = dlopen('kernel32.dll', {
    CreateToolhelp32Snapshot: { args: ['u32', 'u32'], returns: 'ptr' },
    Process32FirstW: { args: ['ptr', 'ptr'], returns: 'i32' },
    Process32NextW: { args: ['ptr', 'ptr'], returns: 'i32' },
    CloseHandle: { args: ['ptr'], returns: 'i32' },
  });
  // PROCESSENTRY32W on 64-bit Windows: dwSize@0, th32ProcessID@8, th32ParentProcessID@32,
  // szExeFile (WCHAR[260])@44; 568 bytes with padding.
  const SIZE = 568;
  const entry = new Uint8Array(SIZE);
  const view = new DataView(entry.buffer);
  const TH32CS_SNAPPROCESS = 0x2;
  const timerResolution = {
    // TIMERR_NOERROR is 0; anything else leaves the default tick, which the scan gaps then show.
    raise: () => winmm.timeBeginPeriod(1) === 0,
    restore: () => winmm.timeEndPeriod(1),
  };
  const snapshot = (wanted) => {
    const handle = symbols.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (!handle || handle === -1 || handle >= 2 ** 63) return null;
    const byParent = new Map([...wanted].map((pid) => [pid, []]));
    try {
      view.setUint32(0, SIZE, true);
      for (let ok = symbols.Process32FirstW(handle, entry); ok; ok = symbols.Process32NextW(handle, entry)) {
        const parent = view.getUint32(32, true);
        const kids = byParent.get(parent);
        if (!kids) continue;
        let end = 44;
        while (end < SIZE - 1 && view.getUint16(end, true) !== 0) end += 2;
        kids.push({ pid: view.getUint32(8, true), comm: new TextDecoder('utf-16le').decode(entry.subarray(44, end)) });
      }
    } finally {
      symbols.CloseHandle(handle);
    }
    return byParent;
  };
  return { snapshot, timerResolution };
}

self.onmessage = async ({ data }) => {
  const { pids, platform, intervalMs, graceMs, control } = data;
  try {
    const roles = pids.map((pid) => ({ pid, tracker: createForkTracker(), scans: 0, lastScanAt: null, maxGapMs: 0, method: null, error: null }));
    let scanAll;
    let interval = () => intervalMs;
    let release = () => {};
    if (platform === 'win32') {
      const { snapshot, timerResolution } = await windowsSnapshot();
      const raised = timerResolution.raise();
      if (raised) release = timerResolution.restore;
      for (const role of roles) role.method = raised ? 'toolhelp32-snapshot-1ms' : 'toolhelp32-snapshot';
      const wanted = new Set(pids);
      scanAll = (now, acceptBirths) => {
        const byParent = snapshot(wanted);
        if (!byParent) return;
        for (const role of roles) record(role, byParent.get(role.pid), now, acceptBirths);
      };
    } else {
      const listers = new Map();
      for (const role of roles) {
        const lister = platform === 'darwin' ? await darwinLister(role.pid) : linuxLister(role.pid);
        listers.set(role.pid, lister);
      }
      scanAll = (now, acceptBirths) => {
        for (const role of roles) {
          const lister = listers.get(role.pid);
          role.method = lister.method;
          const pidsNow = lister.list(now);
          if (pidsNow === null) continue; // the role process is gone; the run notices that itself
          const kids = pidsNow.map((pid) => ({ pid, comm: role.tracker.comms.get(pid) || (role.tracker.present.has(pid) ? '' : lister.comm(pid)) }));
          record(role, kids, now, acceptBirths);
        }
      };
      interval = () => Math.max(intervalMs, ...[...listers.values()].map((lister) => lister.minIntervalMs ?? 0));
    }
    let stopAt = null;
    try {
      scanAll(Date.now(), true);
      self.postMessage({ type: 'ready' });
      for (;;) {
        // Sleeps one interval, or returns at once when stop() flips the control word.
        if (stopAt === null) Atomics.wait(control, 0, 0, interval());
        else Bun.sleepSync(interval());
        const now = Date.now();
        if (stopAt === null && Atomics.load(control, 0) !== 0) stopAt = now;
        if (stopAt !== null && now - stopAt >= graceMs) break;
        scanAll(now, stopAt === null);
      }
    } finally {
      release();
    }
    self.postMessage({
      type: 'done',
      roles: roles.map((role) => ({
        pid: role.pid,
        baseline: role.tracker.baseline === null ? null : [...role.tracker.baseline],
        births: role.tracker.births,
        comms: [...role.tracker.comms],
        scans: role.scans,
        maxGapMs: role.maxGapMs,
        method: role.method,
        error: role.error,
      })),
    });
  } catch (error) {
    self.postMessage({ type: 'error', message: String(error?.stack ?? error) });
  }

  function record(role, kids, now, acceptBirths) {
    observeChildren(role.tracker, kids ?? [], now, { acceptBirths });
    if (role.lastScanAt !== null) role.maxGapMs = Math.max(role.maxGapMs, now - role.lastScanAt);
    role.lastScanAt = now;
    role.scans += 1;
  }
};
