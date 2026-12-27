import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { testedCrates, treeFiles } from "../crate-policy.mjs";
import { dispatch, jobList, jobMode, onGha, onGhaShards, SECONDS } from "./fleet.mjs";
import { github, pausableClock, runWatcher } from "./github.mjs";

const yieldNow = () => new Promise(r => setImmediate(r));
const root = join(import.meta.dir, "../..");

// A GitHub that keeps time by the client's own sleeps. fail(method, url) may return a Response or throw.
function fake({ minutes = 10, conclusion = "success", fail = () => undefined } = {}) {
  let t = 1_000_000;
  const runs = [], calls = [], logs = [];
  const sleep = async ms => { t += ms; await yieldNow(); };
  const json = (body, init = {}) => new Response(JSON.stringify(body), init);
  const zip = run => {
    const dir = mkdtempSync(join(tmpdir(), "fleet-zip-"));
    for (const i of run.inputs.index.split(",").map(Number)) writeFileSync(join(dir, `shard-${i}.json`), JSON.stringify({ index: i, complete: true, failed: [], machine: "m", seconds: 1 }));
    Bun.spawnSync(["sh", "-c", "zip -q r.zip shard-*.json"], { cwd: dir });
    return readFileSync(join(dir, "r.zip"));
  };
  const log = ({ inputs }) => {
    const packed = [...inputs.cmd.matchAll(/echo "FLEET_JOB (\S+) /g)].map(m => `Z FLEET_JOB ${m[1]} exit=0 seconds=1 machine=m`);
    const slice = inputs.cmd.match(/integration --index (\d+)/);
    return [
      ...packed,
      slice && `Z FLEET_RESULT ${gzipSync(JSON.stringify({ kind: "integration", index: Number(slice[1]), complete: true, failed: [] })).toString("base64")}`,
      inputs.cmd.includes("shard.mjs build") && `Z fleet: bundle commit=${"a".repeat(40)} listSha=${"b".repeat(64)}`,
      "Z == farm-test cmd_seconds=1 exit=0",
    ].filter(Boolean).join("\n");
  };
  async function fetch(url, init = {}) {
    const u = new URL(url), method = init.method ?? "GET";
    if (u.host === "blob") return new Response(logs[Number(u.pathname.slice(1))]);
    calls.push(`${method} ${u.pathname}`);
    const failed = fail(method, u, t);
    if (failed) return failed;
    if (u.pathname.endsWith("/dispatches")) {
      const { inputs } = JSON.parse(init.body);
      runs.push({ id: runs.length + 1, inputs, display_title: `farm-test on x ${inputs.tag}`, at: t });
      return new Response(null, { status: 204 });
    }
    if (u.pathname.endsWith("/runs")) {
      const list = runs.map(r => ({ id: r.id, display_title: r.display_title, ...(t - r.at >= minutes * 60_000 ? { status: "completed", conclusion } : { status: "in_progress" }) }));
      const etag = String(Bun.hash(JSON.stringify(list)));
      return init.headers["if-none-match"] === etag ? new Response(null, { status: 304 }) : json({ workflow_runs: list }, { headers: { etag } });
    }
    let m;
    if ((m = u.pathname.match(/runs\/(\d+)\/jobs$/))) return json({ jobs: [{ id: Number(m[1]), conclusion }] });
    if ((m = u.pathname.match(/jobs\/(\d+)\/logs$/))) {
      logs.push(conclusion === "success" ? log(runs[m[1] - 1]) : "Z the runner lost communication");
      return new Response(null, { status: 302, headers: { location: `https://blob/${logs.length - 1}` } });
    }
    if ((m = u.pathname.match(/runs\/(\d+)\/artifacts$/))) return json({ artifacts: [{ id: Number(m[1]), name: "fleet-results" }] });
    if ((m = u.pathname.match(/artifacts\/(\d+)\/zip$/))) return new Response(zip(runs[m[1] - 1]));
    return json({});
  }
  const said = [], events = [];
  const gh = github({ repo: "o/r", token: "t", fetch, sleep, now: () => t, log: l => said.push(l) });
  gh.events.on("pause", () => events.push("pause")).on("resume", () => events.push("resume"));
  return { gh, watcher: runWatcher(gh, { ref: "main", since: t }), calls, said, events, runs, clock: () => t };
}

const limited = reset => new Response("API rate limit exceeded", { status: 403, headers: { "x-ratelimit-remaining": "0", "x-ratelimit-reset": String(reset) } });
// Fails the first n requests whose path matches.
const first = (n, path, answer) => (method, url) => (path.test(url.pathname) && n-- > 0 ? answer() : undefined);

const context = gh => ({ gh: gh.gh, watcher: gh.watcher, tag: "fleet-t", seq: 0, sha: "a".repeat(40), os: "linux", workflowRef: "main", shards: 24, dir: mkdtempSync(join(tmpdir(), "fleet-dir-")) });

async function farm(f) {
  return onGha([{ id: "fmt", kind: "cmd", group: "fmt", cmd: "true" }], context(f), () => {});
}

for (const [what, path] of [["dispatch", /dispatches$/], ["polling", /\/runs$/], ["log download", /logs$/]]) {
  test(`a rate limit during ${what} waits for the reset and says so once`, async () => {
    const f = fake({ fail: first(3, path, () => limited(5000)) });
    expect((await farm(f))[0].ok).toBe(true);
    expect(f.clock()).toBeGreaterThanOrEqual(5_000_000);
    expect(f.said.filter(l => l.includes("unavailable"))).toHaveLength(1);
    expect(f.events).toEqual(["pause", "resume"]);
  });
}

test("a long network outage ends no lane, and the run is dispatched once after it", async () => {
  const f = fake({ fail: first(200, /./, () => { throw new Error("ECONNRESET"); }) });
  expect((await farm(f))[0].ok).toBe(true);
  expect(f.runs).toHaveLength(1);
  expect(f.events).toEqual(["pause", "resume"]);
});

const cut = () => new Response(new ReadableStream({ pull: c => c.error(new Error("socket closed")) }), { status: 200 });
for (const [what, path] of [["run list", /\/runs$/], ["job list", /\/jobs$/]]) {
  test(`a ${what} whose body breaks off is asked for again and ends no lane`, async () => {
    const f = fake({ fail: first(2, path, cut) });
    expect((await farm(f))[0].ok).toBe(true);
    expect(f.runs).toHaveLength(1);
    expect(f.events).toEqual(["pause", "resume"]);
  });
}

test("a dispatch whose answer breaks off is not repeated", async () => {
  let broken = false;
  const f = fake({
    fail: (method, url) => {
      if (broken || !url.pathname.endsWith("/dispatches")) return;
      broken = true;
      // GitHub took the dispatch: the run exists although its answer never arrives.
      f.runs.push({ id: 1, inputs: { cmd: "" }, display_title: "farm-test on x tag-1", at: f.clock() });
      return cut();
    },
  });
  await f.watcher.dispatch({}, "tag-1");
  expect(f.runs).toHaveLength(1);
});

test("a run GitHub ends without a result is still a lost machine", async () => {
  expect(await farm(fake({ conclusion: "cancelled" }))).toEqual([]);
});

test("lane clocks stand still while paused", () => {
  let t = 0;
  const set = [];
  const clock = pausableClock({ set: (fn, ms) => set.push({ fn, ms }) - 1, clear: i => (set[i].cleared = true), now: () => t });
  clock.timer(100, () => {});
  t = 40;
  clock.pause();
  expect(set[0].cleared).toBe(true);
  t = 10_000;
  clock.resume();
  expect(set[1].ms).toBe(60);
});

test("a full Linux run stays within 400 API requests, and commands that can share a runner do", async () => {
  const crates = testedCrates(treeFiles(root), p => readFileSync(join(root, p), "utf8"));
  const jobs = jobList({ os: "linux", shards: 24, crates, gha: true });
  expect(jobs.length).toBeGreaterThanOrEqual(64);
  const f = fake({ minutes: 30 }), ctx = context(f);
  const lane = (cls, n, run) => Array.from({ length: n }, (_, i) => ({ cls, name: `${cls}-${i}`, run: (batch, alive) => run(batch, ctx, alive) }));
  await dispatch(jobs, [...lane("gha", 45, onGha), ...lane("gha-shard", 8, onGhaShards)], { options: { seconds: SECONDS }, record: rs => { for (const r of rs) if (r.built) ctx.built = r.built; } });
  expect(jobs.filter(j => j.state !== "done" || !j.ok).map(j => j.id)).toEqual([]);
  // The bundle build, slices, light jobs and crate shards each take a run, and library shards go in pairs.
  // The other commands are packed 900 s to a run with those of their setup mode, so each mode needs at
  // most one run more than its total asks for.
  const own = j => j.kind === "build" || ["integration", "ui", "fmt", "policy"].includes(j.group) || (j.group === "crates" && /-\d+$/.test(j.id));
  const shared = {};
  for (const j of jobs.filter(j => j.kind === "cmd" && !own(j))) shared[jobMode(j)] = (shared[jobMode(j)] ?? 0) + (SECONDS[j.id] ?? 300);
  const packed = Object.values(shared).reduce((n, seconds) => n + Math.ceil(seconds / 900) + 1, 0);
  expect(f.runs.length).toBeLessThanOrEqual(jobs.filter(own).length + 24 / 2 + packed);
  expect(f.calls.length).toBeLessThanOrEqual(400);
  console.log(`fleet budget: ${jobs.length} jobs, ${f.runs.length} runs, ${f.calls.length} API requests`);
});
