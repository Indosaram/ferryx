// Fork counting for perf-gate.mjs: every direct child a measured process starts, including ones
// that live a few milliseconds (the daemon's foreground observer runs `ps` every 2 s; a `ps` lives
// 5-50 ms). Sampling the process table at 4 Hz sees such a child only by luck, so a worker thread
// (child-watch-worker.mjs) lists the children of each pid in a tight loop with the cheapest call each
// platform has and no subprocess:
//   linux   /proc/<pid>/task/<tid>/children of every thread, every 2 ms (falls back to scanning
//           /proc/<n>/stat ppid every 20 ms where the kernel lacks CONFIG_PROC_CHILDREN)
//   darwin  libproc proc_listchildpids through bun:ffi, every 2 ms
//   win32   kernel32 Toolhelp32 process snapshot (th32ParentProcessID) through bun:ffi, every 2 ms;
//           the worker raises this process's timer resolution to 1 ms (winmm timeBeginPeriod),
//           because at the default 15.6 ms tick a 2 ms wait sleeps ~16 ms and a 5 ms child is
//           seen about 40% of the time (maho-win: 5 of 12). Since Windows 10 2004 the raised
//           resolution is this process's own, so the measured roles' wakeups are unchanged.
// The watcher runs in perf-gate's own process, so its CPU is never attributed to a measured role.
// The tracker below is the pure half: it turns successive child lists into births and exits.

/** A fresh tracker. The first observation is the baseline (children that already existed). */
export function createForkTracker() {
  return { baseline: null, present: new Map(), births: [], comms: new Map() };
}

/**
 * Feeds one child list (`[{ pid, comm }]`) observed at `at`. A pid that was not present at the
 * previous observation is a birth (unless this is the baseline); a present pid that is missing now
 * has exited. With `acceptBirths` false (the grace period after the window) new pids are ignored
 * and only exits are recorded, so a child born in the window and exiting just after it is still a
 * short-lived fork, not a long-lived one.
 */
export function observeChildren(tracker, kids, at, { acceptBirths = true } = {}) {
  const now = new Map(kids.map((kid) => [kid.pid, kid.comm ?? '']));
  for (const [pid, comm] of now) if (comm && !tracker.comms.get(pid)) tracker.comms.set(pid, comm);
  if (tracker.baseline === null) {
    tracker.baseline = new Set(now.keys());
    for (const pid of now.keys()) tracker.present.set(pid, null);
    return;
  }
  for (const [pid, birth] of tracker.present) {
    if (now.has(pid)) continue;
    if (birth) birth.goneAt = at;
    tracker.present.delete(pid);
  }
  for (const pid of now.keys()) {
    if (tracker.present.has(pid) || !acceptBirths) continue;
    const birth = { pid, bornAt: at, goneAt: null };
    tracker.births.push(birth);
    tracker.present.set(pid, birth);
  }
}

/**
 * `forks`: children born after the baseline that also exited (a `ps`, a `git`, a probe).
 * `longLived`: children born after the baseline still running at the end (a helper started once,
 * e.g. the Linux daemon's Xvfb/openbox); a metric of its own so timing cannot make `forks` flap and
 * it is still compared. `byName` counts births per executable name.
 */
export function forkSummary(tracker) {
  const name = (pid) => tracker.comms.get(pid) || 'pid';
  const byName = {};
  let forks = 0;
  const longLived = [];
  for (const birth of tracker.births) {
    byName[name(birth.pid)] = (byName[name(birth.pid)] ?? 0) + 1;
    if (birth.goneAt === null) longLived.push(`${name(birth.pid)}(${birth.pid})`);
    else forks += 1;
  }
  return { forks, longLived, byName, baselineChildren: tracker.baseline?.size ?? 0 };
}

/**
 * Starts the watcher thread for `pids`. `ready` resolves once the baseline scan is done (children
 * that exist before it are never counted). `stop()` ends the window, keeps polling `graceMs` for
 * exits only, and resolves with `Map<pid, { tracker, scans, maxGapMs, method, error }>`.
 */
export function startChildWatch(pids, { platform = process.platform, intervalMs = 2, graceMs = 1000 } = {}) {
  const control = new Int32Array(new SharedArrayBuffer(4));
  const worker = new Worker(new URL('./child-watch-worker.mjs', import.meta.url).href, { type: 'module' });
  const settle = {};
  const ready = new Promise((resolve, reject) => { settle.ready = resolve; settle.readyFail = reject; });
  const done = new Promise((resolve, reject) => { settle.done = resolve; settle.doneFail = reject; });
  ready.catch(() => {});
  done.catch(() => {});
  const fail = (error) => { settle.readyFail(error); settle.doneFail(error); };
  worker.onmessage = ({ data }) => {
    if (data.type === 'ready') settle.ready();
    else if (data.type === 'done') settle.done(data.roles);
    else if (data.type === 'error') fail(new Error(`child watch: ${data.message}`));
  };
  worker.onerror = (event) => fail(new Error(`child watch worker: ${event?.message ?? event}`));
  worker.postMessage({ pids: pids.map(Number), platform, intervalMs, graceMs, control });
  return {
    ready,
    async stop() {
      Atomics.store(control, 0, 1);
      Atomics.notify(control, 0);
      try {
        const roles = await done;
        return new Map(roles.map((role) => [role.pid, {
          tracker: {
            baseline: role.baseline === null ? null : new Set(role.baseline),
            present: new Map(),
            births: role.births,
            comms: new Map(role.comms),
          },
          scans: role.scans,
          maxGapMs: role.maxGapMs,
          method: role.method,
          error: role.error,
        }]));
      } finally {
        worker.terminate();
      }
    },
  };
}
