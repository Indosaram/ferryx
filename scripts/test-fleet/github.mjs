// Every GitHub request a fleet process makes: the fleet once spent the whole hourly quota polling
// each run by itself and then took the 403s for dead runners. One shared list request watches all
// runs, and a rate limit or network error pauses the fleet instead of saying anything about a
// runner. The quota is read from the headers of real responses (/rate_limit reports another one).
import { EventEmitter } from "node:events";

const API = "https://api.github.com";

export function github({ repo, token, fetch = globalThis.fetch, sleep = Bun.sleep, now = Date.now, log = console.log }) {
  const events = new EventEmitter();
  const quota = {};
  let blockedUntil = 0, outage = false;
  const pause = (why, until) => {
    blockedUntil = Math.max(blockedUntil, until);
    if (outage) return;
    outage = true;
    log(`fleet: GitHub unavailable (${why}), waiting until ${new Date(blockedUntil).toISOString()}; lane clocks are paused`);
    events.emit("pause");
  };
  const client = {
    events, quota, requests: 0, sleep, now,
    // once: a request that may have taken effect is not repeated here.
    // read: the answer is { status, ok, headers, text }, and a body that breaks off counts as an
    // outage like a failed connection does.
    async request(method, path, { body, etag, once = false, read = false } = {}) {
      for (let failures = 0; ;) {
        if (blockedUntil > now()) {
          await sleep(blockedUntil - now());
          continue;
        }
        let res, text, problem;
        try {
          client.requests++;
          res = await fetch(`${API}/repos/${repo}${path}`, {
            method,
            redirect: "manual",
            headers: { authorization: `Bearer ${token}`, accept: "application/vnd.github+json", ...(etag && { "if-none-match": etag }) },
            body: body && JSON.stringify(body),
            signal: AbortSignal.timeout(60_000),
          });
          if (read || res.status === 403) text = await res.text();
        } catch (e) {
          problem = e.message;
        }
        if (res) {
          const remaining = res.headers.get("x-ratelimit-remaining"), reset = res.headers.get("x-ratelimit-reset");
          if (remaining !== null) Object.assign(quota, { remaining: Number(remaining), reset: Number(reset) });
          const after = res.headers.get("retry-after");
          if (res.status === 429 || (res.status === 403 && (after || remaining === "0" || /rate limit/i.test(text)))) {
            pause(`HTTP ${res.status} rate limit`, after ? now() + Number(after) * 1000 : remaining === "0" ? Number(reset) * 1000 + 1000 : now() + 60_000);
            continue;
          }
          if (res.status >= 500) problem = `HTTP ${res.status}`;
        }
        if (problem) {
          pause(problem, now() + Math.min(60_000, 5000 * 2 ** failures++));
          if (once) throw Object.assign(new Error(problem), { unsure: true });
          continue;
        }
        if (outage && now() >= blockedUntil) {
          outage = false;
          log("fleet: GitHub answers again");
          events.emit("resume");
        }
        return text === undefined ? res : { status: res.status, ok: res.ok, headers: res.headers, text };
      }
    },
    async json(method, path, options) {
      const res = await client.request(method, path, { ...options, read: true });
      if (!res.ok) throw new Error(`GitHub ${method} ${path} -> ${res.status} ${res.text.slice(0, 300)}`);
      return res.status === 204 ? {} : JSON.parse(res.text);
    },
    // A log or artifact: GitHub redirects to storage, which must not get the token.
    async download(path, tries = 5) {
      for (let i = 1; ; i++) {
        const res = await client.request("GET", path);
        const to = res.headers.get("location");
        let file;
        try {
          file = to ? await fetch(to, { signal: AbortSignal.timeout(300_000) }) : res;
          if (file.ok) return new Uint8Array(await file.arrayBuffer());
        } catch (e) {
          file = { status: e.message };
        }
        if (i >= tries) {
          log(`fleet: cannot download ${path}: ${file.status}`);
          return undefined;
        }
        await sleep(10_000);
      }
    },
  };
  return client;
}

// Watches every run of one fleet with one list request per round.
export function runWatcher(client, { workflow = "farm-test.yml", ref, since }) {
  const waiting = new Map(), pages = new Map();
  let looping = false;
  // Spends at most a tenth of what is left before the reset.
  const interval = () => {
    const { remaining, reset } = client.quota;
    if (remaining === undefined) return 30_000;
    return Math.min(300_000, Math.max(30_000, (reset * 1000 - client.now()) / Math.max(remaining / 10, 1)));
  };
  async function list() {
    const query = new URLSearchParams({ event: "workflow_dispatch", branch: ref, created: `>=${new Date(since).toISOString().slice(0, 19)}Z`, per_page: "100" });
    const runs = [];
    for (let page = 1; ; page++) {
      const path = `/actions/workflows/${workflow}/runs?${query}&page=${page}`;
      const cached = pages.get(path);
      // An unchanged page answers 304, which costs no quota.
      const res = await client.request("GET", path, { etag: cached?.etag, read: true });
      if (res.status !== 304) {
        if (!res.ok) throw new Error(`GitHub run list -> ${res.status}`);
        pages.set(path, { etag: res.headers.get("etag"), runs: JSON.parse(res.text).workflow_runs });
      }
      runs.push(...pages.get(path).runs);
      if (pages.get(path).runs.length < 100) return runs;
    }
  }
  async function loop() {
    looping = true;
    while (waiting.size) {
      await client.sleep(interval());
      let runs, error;
      try {
        runs = await list();
      } catch (e) {
        error = e;
      }
      for (const [tag, w] of [...waiting]) {
        try {
          if (error) throw error;
          const done = w.seen(runs.find(r => r.display_title.endsWith(` ${tag}`)));
          if (done) { waiting.delete(tag); w.resolve(done); }
        } catch (e) {
          waiting.delete(tag);
          w.reject(e);
        }
      }
    }
    looping = false;
  }
  return {
    list,
    // seen(run or undefined) is called every round until it returns something truthy.
    watch(tag, seen) {
      return new Promise((resolve, reject) => {
        waiting.set(tag, { seen, resolve, reject });
        if (!looping) loop();
      });
    },
    async dispatch(inputs, tag, workflowRef = ref) {
      for (;;) {
        try {
          return await client.json("POST", `/actions/workflows/${workflow}/dispatches`, { body: { ref: workflowRef, inputs: { ...inputs, tag } }, once: true });
        } catch (e) {
          if (!e.unsure) throw e;
          if ((await list()).some(r => r.display_title.endsWith(` ${tag}`))) return;
        }
      }
    },
  };
}

// setTimeout for the lane clocks that stands still between pause() and resume().
export function pausableClock({ set = setTimeout, clear = clearTimeout, now = Date.now } = {}) {
  const timers = new Set();
  let paused = false;
  const arm = t => {
    t.since = now();
    t.handle = set(() => { timers.delete(t); t.fn(); }, t.left);
  };
  return {
    timer(ms, fn) {
      const t = { left: ms, fn };
      timers.add(t);
      if (!paused) arm(t);
      return () => { timers.delete(t); clear(t.handle); };
    },
    pause() {
      if (paused) return;
      paused = true;
      for (const t of timers) { clear(t.handle); t.left = Math.max(0, t.left - (now() - t.since)); }
    },
    resume() {
      if (!paused) return;
      paused = false;
      for (const t of timers) arm(t);
    },
  };
}
