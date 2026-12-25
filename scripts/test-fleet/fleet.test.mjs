import { expect, test } from "bun:test";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, watch, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { featureFlag } from "../lib/crate-features.mjs";
import { cancelRuns, dispatch, failedTests, jobList, jobResults, onHost, packScript, select, verdict } from "./fleet.mjs";
import { cargoStack, inside, integrationTargets } from "./shard.mjs";

const SHA = "a".repeat(40);
const crates = ["browser", "new", "hub", "rd", "core"].map(n => `crates/ferryx-${n}/Cargo.toml`);
const list = (over = {}) => jobList({ os: "linux", shards: 6, crates, gha: true, integration: 0, ...over });
const ids = jobs => jobs.map(j => j.id);

// A shard report as shard.mjs writes it, over a list of 6 tests split into 6 shards.
const shard = (index, over = {}) => ({ index, shards: 6, commit: SHA, listSha: "list", total: 6, machine: "m", tests: [`t${index}`], passed: 1, ignored: 0, failed: [], complete: true, seconds: 1, ...over });

// Lanes that finish what they claim, and remember it.
function fleet(spec) {
  const seen = [];
  const lanes = spec.map(([cls, name, answer = () => true]) => ({
    cls,
    name,
    run: async batch => {
      seen.push([name, ids(batch)]);
      return batch.flatMap(j => {
        const ok = answer(j, name);
        return ok === undefined ? [] : [{ id: j.id, ok, machine: name, seconds: 1 }];
      });
    },
  }));
  return { lanes, seen, ranOn: id => seen.filter(([, batch]) => batch.includes(id)).map(([name]) => name) };
}

const all = [["gha", "g1"], ["gha", "g2"], ["sandbox", "box"], ["gha-shard", "s1"], ["host", "h"]];


test("--only keeps the named jobs, and the whole library suite or none of it", () => {
  expect(ids(select(list(), "fmt,ui"))).toEqual(["fmt", "ui"]);
  expect(ids(select(list(), "crates"))).toEqual(["ferryx-browser", "ferryx-new", "ferryx-hub", "ferryx-rd", "ferryx-core"]);
  expect(ids(select(list(), "lib"))).toEqual(ids(list({ os: "darwin" })));
  expect(() => select(list(), "fmt,nothing")).toThrow("nothing");
});

test("every job is handed to exactly one machine, and shards wait for the bundle", async () => {
  const jobs = list(), { lanes, seen, ranOn } = fleet(all);
  await dispatch(jobs, lanes);
  for (const j of jobs) expect(ranOn(j.id)).toHaveLength(1);
  expect(jobs.every(j => j.state === "done" && j.ok)).toBe(true);
  const order = seen.flatMap(([, batch]) => batch);
  expect(order.indexOf("lib-build")).toBeLessThan(order.indexOf("lib-0"));
  // The host runs gate commands; it never compiles the suite while a prebuilt route is open.
  expect(seen.filter(([name]) => name === "h").flatMap(([, b]) => b).filter(id => id.startsWith("lib-"))).toEqual([]);
});

test("an unavailable machine class is reported and its jobs go elsewhere", async () => {
  const jobs = list(), gone = { cls: "sandbox", name: "box", run: async () => { throw new Error("quota"); } };
  const host = { cls: "host", name: "h", run: async () => { throw new Error("no idle host"); } };
  const { lanes, ranOn } = fleet([["gha", "g1"], ["gha-shard", "s1"]]);
  const dropped = await dispatch(jobs, [host, gone, ...lanes]);
  expect(dropped.sort()).toEqual(["box: quota", "h: no idle host"]);
  expect(jobs.every(j => j.state === "done" && j.attempts === 0)).toBe(true);
  expect(ranOn("clippy")).toEqual(["g1"]);
  expect(ranOn("lib-0")).toEqual(["s1"]);
});

test("a lost or failed job runs once more, and two such machines end it", async () => {
  const jobs = list(), tries = {};
  const answer = j => {
    const again = (tries[j.id] = (tries[j.id] ?? 0) + 1) > 1;
    if (j.id === "fmt") return false;
    if (j.id === "ui") return again;
    if (j.id === "lib-1") return again ? true : undefined;
    if (j.id === "lib-2") return undefined;
    return true;
  };
  await dispatch(jobs, fleet(all.map(([cls, name]) => [cls, name, answer])).lanes);
  expect([tries.fmt, tries.ui, tries["lib-1"], tries["lib-2"], tries.clippy]).toEqual([2, 2, 2, 2, 1]);
  const job = id => jobs.find(j => j.id === id);
  expect([job("fmt").state, job("fmt").ok]).toEqual(["done", false]);
  expect([job("ui").ok, job("lib-1").ok, job("lib-2").state]).toEqual([true, true, "lost"]);
  expect(jobs.filter(j => j.moved).map(j => j.id).sort()).toEqual(["fmt", "lib-1", "lib-2", "ui"]);
});

test("without GitHub a host compiles the suite itself", async () => {
  const jobs = list({ gha: false }), { lanes, ranOn } = fleet([["host", "h"]]);
  await dispatch(jobs, lanes);
  expect(ranOn("lib-5")).toEqual(["h"]);
  expect(jobs.every(j => j.state === "done")).toBe(true);
});

test("a bundle that does not build leaves the shards unrun", async () => {
  const jobs = select(list(), "lib"), { lanes, seen } = fleet([["gha", "g", j => j.id !== "lib-build"], ["sandbox", "box"], ["host", "h"]]);
  await dispatch(jobs, lanes);
  expect(seen).toEqual([["g", ["lib-build"]], ["g", ["lib-build"]]]);
  expect(verdict(jobs, { sha: SHA, shards: 6, results: [] }).problems.join("\n")).toContain("lib-build");
});

test("a machine that was asked for takes its share of the suite at once", async () => {
  const jobs = list({ os: "windows" }), { lanes, ranOn } = fleet([["host", "h"], ["gha", "g"], ["gha-shard", "s"]]);
  lanes[0].share = 2;
  await dispatch(jobs, lanes);
  expect([ranOn("lib-4"), ranOn("lib-5"), ranOn("lib-0")]).toEqual([["h"], ["h"], ["s"]]);
});

test("a machine that was asked for also runs the shards nothing else is left for", async () => {
  // Without GitHub, and with a GitHub that loses the bundle build twice.
  for (const gha of [false, true]) {
    const jobs = list({ os: "windows", gha }), { lanes, ranOn } = fleet([["host", "h"], ...(gha ? [["gha", "g", () => undefined], ["gha-shard", "s"]] : [])]);
    lanes[0].share = 2;
    await dispatch(jobs, lanes);
    for (let i = 0; i < 6; i++) expect(ranOn(`lib-${i}`)).toEqual(["h"]);
    expect(jobs.filter(j => j.kind === "shard").every(j => j.state === "done" && j.ok)).toBe(true);
  }
});

test("a machine that quickly loses its jobs leaves them to a busy one", async () => {
  const jobs = select(list(), "lib"), results = [];
  let free, tries = 0;
  const busy = new Promise(resolve => { free = resolve; });
  const broken = { cls: "sandbox", name: "broken", run: async () => { tries++; return []; } };
  const record = rs => {
    collect(results)(rs);
    // The broken machine has given its jobs back; only now does the other one get anywhere.
    if (tries) free();
  };
  await dispatch(jobs, [shardLane("gha", "g"), broken, shardLane("gha-shard", "s", undefined, () => busy)], { options: { batch: 3 }, record });
  expect(tries).toBe(1);
  expect(jobs.map(j => j.state)).toEqual(jobs.map(() => "done"));
  expect(verdict(jobs, { sha: SHA, shards: 6, results }).problems).toEqual([]);
});

test("the verdict passes only a complete, single, agreeing, green and clean run", async () => {
  const run = list();
  await dispatch(run, fleet(all).lanes);
  const results = Array.from({ length: 6 }, (_, i) => shard(i));
  const judge = (over = {}, jobs = run) => verdict(jobs, { sha: SHA, shards: 6, results, ...over }).problems.join("\n");
  expect(judge()).toBe("");
  expect(judge({ results: results.filter(r => r.index !== 3) })).toContain("shard 3 has no result");
  expect(judge({ results: [...results, shard(3)] })).toContain("shard 3 was reported twice");
  expect(judge({ results: [...results.slice(1), shard(0, { listSha: "other" })] })).toContain("listSha");
  expect(judge({ results: [...results.slice(1), shard(0, { commit: "b".repeat(40) })] })).toContain("shard 0");
  expect(judge({ results: [...results.slice(1), shard(0, { passed: 0, failed: ["t0"] })] })).toContain("FAILED t0");
  expect(judge({ leftovers: ["e2b left box x behind"] })).toContain("box x");
  const changed = over => run.map(j => (j.id === "ui" ? { ...j, ...over } : j));
  for (const over of [{ ok: false }, { state: "running" }, { state: "lost" }, { state: "pending" }, { reports: 2 }]) expect(judge({}, changed(over))).toContain("job ui");
  // A lost bundle build is moot once every shard ran some other way, but not before.
  const lost = run.map(j => (j.id === "lib-build" ? { ...j, state: "lost" } : j));
  expect(judge({}, lost)).toBe("");
  expect(judge({ results: results.slice(1) }, lost)).toContain("job lib-build");
});

// Time passes only when a test says so.
function clock() {
  let now = 0;
  const timers = new Set();
  return {
    timer(ms, fn) {
      const t = { at: now + ms, fn };
      timers.add(t);
      return () => timers.delete(t);
    },
    advance(ms) {
      now += ms;
      for (const t of [...timers]) if (t.at <= now && timers.delete(t)) t.fn();
    },
  };
}

// A lane whose machine takes its jobs and then stops giving signs of life. It answers only if
// told to, long after it was given up on.
function dying(cls, name, time) {
  const took = [];
  let answer;
  const late = new Promise(resolve => { answer = resolve; });
  const run = (batch, alive) => {
    took.push(...ids(batch));
    alive(`${name}-box`);
    queueMicrotask(() => time.advance(10));
    return late;
  };
  return { lane: { cls, name, silence: 10, run }, took, answer: ok => answer(took.map(id => ({ id, ok, machine: `${name}-box`, seconds: 1, shard: id.startsWith("lib-") && id !== "lib-build" ? shard(Number(id.slice(4)), { machine: `${name}-box` }) : undefined }))) };
}

// Shard jobs answer with a shard report, as the real lanes do.
const shardLane = (cls, name, over = () => ({}), before = () => {}) => ({
  cls,
  name,
  run: async batch => {
    await before(batch);
    return batch.map(j => {
      const report = j.kind === "shard" ? shard(j.index, { machine: name, ...over(j) }) : undefined;
      return { id: j.id, ok: !report?.failed.length, machine: name, seconds: 1, shard: report };
    });
  },
});

const collect = into => results => into.push(...results.flatMap(r => (r.shard ? [r.shard] : [])));

test("a silent machine loses its jobs to another one, and its late results do not count", async () => {
  const time = clock(), jobs = list(), results = [];
  const dead = dying("sandbox", "dead", time);
  // The dead machine answers, with failures, just before the other one finishes its jobs.
  const spare = shardLane("sandbox", "spare", undefined, batch => {
    if (batch.some(j => dead.took.includes(j.id))) dead.answer(false);
    return Promise.resolve();
  });
  const dropped = await dispatch(jobs, [dead.lane, shardLane("gha", "g"), spare], { record: collect(results), timer: time.timer });
  expect(dead.took.length).toBeGreaterThan(0);
  expect(dropped).toEqual(["dead: no heartbeat"]);
  for (const id of dead.took) {
    const j = jobs.find(j => j.id === id);
    expect([j.state, j.ok, j.machine, j.reports, j.moved.from]).toEqual(["done", true, "spare", 1, "dead-box"]);
  }
  const v = verdict(jobs, { sha: SHA, shards: 6, results });
  expect(v.problems).toEqual([]);
  expect(v.moves).toHaveLength(dead.took.length);
  for (const id of dead.took) expect(v.moves.join("\n")).toContain(`${id}:`);
});

test("a machine that keeps beating is not lost, however long it takes", async () => {
  const time = clock(), jobs = select(list(), "fmt");
  const run = async (batch, alive) => {
    for (let i = 0; i < 5; i++) {
      time.advance(8);
      alive();
    }
    return batch.map(j => ({ id: j.id, ok: true, machine: "slow", seconds: 40 }));
  };
  expect(await dispatch(jobs, [{ cls: "gha", name: "slow", silence: 10, run }], { timer: time.timer })).toEqual([]);
  expect([jobs[0].state, jobs[0].attempts]).toEqual(["done", 0]);
});

test("when every machine is lost the verdict fails with the unfinished jobs", async () => {
  const time = clock(), jobs = list();
  const machines = [dying("gha", "g1", time), dying("gha", "g2", time), dying("host", "h", time)];
  // Resolves although no machine ever answers.
  await dispatch(jobs, machines.map(m => m.lane), { timer: time.timer });
  const v = verdict(jobs, { sha: SHA, shards: 6, results: [] });
  for (const j of jobs) expect(j.state).not.toBe("done");
  for (const j of jobs.filter(j => j.kind === "cmd")) expect(v.problems.join("\n")).toContain(`job ${j.id} did not finish`);
  for (let i = 0; i < 6; i++) expect(v.problems.join("\n")).toContain(`shard ${i} has no result`);
});

test("a shard that fails on one machine counts only where it ran again", async () => {
  for (const flaky of [true, false]) {
    const jobs = list(), results = [];
    let tries = 0;
    const over = j => (j.id === "lib-3" && (++tries === 1 || !flaky) ? { passed: 0, failed: ["t3"] } : {});
    await dispatch(jobs, [shardLane("gha", "g"), shardLane("gha-shard", "s1", over), shardLane("gha-shard", "s2", over)], { record: collect(results) });
    expect(tries).toBe(2);
    const v = verdict(jobs, { sha: SHA, shards: 6, results });
    expect(v.problems).toHaveLength(flaky ? 0 : 1);
    if (!flaky) expect(v.problems[0]).toContain("FAILED t3");
    expect((flaky ? v.unstable : v.moves).join("\n")).toContain("t3");
  }
});

// An integration slice as shard.mjs reports it, over 4 targets split into 2 slices.
const slice = (index, over = {}) => ({ kind: "integration", index, shards: 2, commit: SHA, listSha: "targets", total: 4, machine: "m", tests: [`bin${index}`, `bin${index + 2}`], listed: 3, passed: 2, ignored: 1, failed: [], skipped: [], complete: true, seconds: 1, ...over });

test("integration slices are gate commands, and the suite passes only with every target of it", async () => {
  const jobs = list({ integration: 2 });
  expect(ids(select(jobs, "itest-1"))).toEqual(["itest-0", "itest-1"]);
  expect(jobs.filter(j => j.group === "integration").map(j => j.cmd)).toEqual([0, 1].map(i => `bun scripts/test-fleet/shard.mjs integration --index ${i} --of 2`));
  const run = select(jobs, "integration"), { lanes } = fleet([["gha", "g1"], ["gha", "g2"]]);
  await dispatch(run, lanes);
  const judge = integration => verdict(run, { sha: SHA, shards: 6, results: [], integration });
  const full = judge([slice(0), slice(1)]);
  expect(full.problems).toEqual([]);
  expect([full.itests.total, full.itests.passed, full.itests.ignored]).toEqual([4, 4, 2]);
  const problems = integration => judge(integration).problems.join("\n");
  expect(problems([slice(0)])).toContain("integration: shard 1 has no result");
  expect(problems([slice(0), slice(1, { tests: ["bin1"] })])).toContain("integration: 3 tests assigned, 4 listed");
  expect(problems([slice(0), slice(1, { tests: ["bin1", "bin2"] })])).toContain("more than one shard");
  expect(problems([slice(0), slice(1, { complete: false })])).toContain("did not finish");
  expect(problems([slice(0), slice(1, { failed: ["bin1::broken"] })])).toContain("FAILED bin1::broken");
  expect(problems([])).toContain("integration: shard 0 has no result");
});

test("a split crate is tested with the features src-tauri enables for it", () => {
  const cmd = list().find(j => j.id === "ferryx-new").cmd;
  expect(cmd).toStartWith("f=$(bun scripts/lib/crate-features.mjs crates/ferryx-new/Cargo.toml) && cargo test");
  const meta = { packages: [{ id: "p", manifest_path: resolve("crates/a/Cargo.toml") }], resolve: { nodes: [{ id: "p", features: ["test-support", "default", "desktop"] }] } };
  expect(featureFlag(meta, "crates/a/Cargo.toml")).toBe("--features desktop,test-support");
  expect(featureFlag(meta, "crates/other/Cargo.toml")).toBe("");
});

test("integration targets come from cargo, with required features and own harnesses", () => {
  const meta = { packages: [{ id: "s", manifest_path: resolve("src-tauri/Cargo.toml"), targets: [{ name: "b", kind: ["test"], "required-features": ["desktop", "qa"] }, { name: "lib", kind: ["lib"] }, { name: "a", kind: ["test"] }] }], resolve: { nodes: [{ id: "s", features: ["desktop"] }] } };
  expect(integrationTargets(meta, { test: [{ name: "a", harness: false }] })).toEqual([{ name: "a", missing: [], harness: false }, { name: "b", missing: ["qa"], harness: true }]);
});

// A gha lane whose machine keeps answering GitHub and never ends its job unless told to.
function hung(name, time, step = 10, limits = {}) {
  let answer;
  const late = new Promise(resolve => { answer = resolve; });
  const lane = {
    cls: "gha", name, silence: 1000, ...limits,
    run: (batch, alive, signal) => {
      lane.signal = signal;
      lane.took = ids(batch);
      alive(`${name}-box`);
      queueMicrotask(() => time.advance(step));
      return late;
    },
  };
  return { lane, answer: () => answer(lane.took.map(id => ({ id, ok: true, machine: `${name}-box`, seconds: 1 }))) };
}

test("an overdue bundle build is started again, the first to finish counts and the other is cancelled", async () => {
  for (const winner of ["second", "first"]) {
    const time = clock(), jobs = select(list(), "lib"), results = [];
    const limits = { hedge: 10, deadline: 100 };
    const first = hung("g1", time, 10, limits);
    let second;
    const other = {
      cls: "gha", name: "g2", ...limits,
      run: async (batch, alive, signal) => {
        second = signal;
        alive("g2-box");
        if (winner === "second") return batch.map(j => ({ id: j.id, ok: true, machine: "g2-box", seconds: 1 }));
        first.answer();
        return new Promise(() => {});
      },
    };
    const late = shardLane("gha-shard", "s", undefined, () => first.answer());
    await dispatch(jobs, [first.lane, other, late], { record: collect(results), timer: time.timer });
    const build = jobs[0];
    expect([build.state, build.ok, build.reports, build.machine]).toEqual(["done", true, 1, winner === "second" ? "g2-box" : "g1-box"]);
    expect([first.lane.signal.aborted, second.aborted]).toEqual(winner === "second" ? [true, false] : [false, true]);
    const v = verdict(jobs, { sha: SHA, shards: 6, results });
    expect([v.problems, results.length]).toEqual([[], 6]);
  }
});

test("a build lost past its deadline with no second runner leaves the shards to a host", async () => {
  const time = clock(), jobs = select(list(), "lib"), results = [];
  const stuck = hung("g1", time, 20, { hedge: 10, deadline: 20 });
  const dropped = await dispatch(jobs, [stuck.lane, shardLane("host", "h")], { record: collect(results), timer: time.timer });
  expect(dropped).toEqual(["g1: over its deadline"]);
  expect(stuck.lane.signal.aborted).toBe(true);
  expect(verdict(jobs, { sha: SHA, shards: 6, results }).problems).toEqual([]);
});

test("a command past its deadline moves although its machine still answers, and queueing does not count", async () => {
  const time = clock(), jobs = select(list(), "fmt,ui");
  const beat = (alive, working) => {
    for (let i = 0; i < 4; i++) {
      time.advance(8);
      alive("box", working);
    }
  };
  let signal, gone;
  // Both lanes move the one clock, so the queued one waits for the stuck one to be given up on.
  const givenUp = new Promise(resolve => { gone = resolve; });
  const stuck = { cls: "gha", name: "stuck", silence: 10, deadline: 25, run: (batch, alive, s) => { signal = s; s.addEventListener("abort", gone); alive("stuck-box"); beat(alive, true); return new Promise(() => {}); } };
  const queued = { cls: "gha", name: "queued", silence: 1000, deadline: 25, run: async (batch, alive) => { await givenUp; beat(alive, false); return batch.map(j => ({ id: j.id, ok: true, machine: "queued", seconds: 1 })); } };
  expect(await dispatch(jobs, [stuck, queued], { timer: time.timer })).toEqual(["stuck: over its deadline"]);
  expect(signal.aborted).toBe(true);
  expect(jobs.map(j => [j.state, j.ok, j.machine, j.attempts])).toEqual([["done", true, "queued", 1], ["done", true, "queued", 0]]);
  expect(verdict(jobs, { sha: SHA, shards: 6, results: [] }).moves.join("\n")).toContain("fmt: lost (over its deadline) on box, then ok on queued");
});

test("a job that failed once and then passed is listed as unstable, and still passes", async () => {
  const jobs = select(list(), "fmt");
  const lane = (name, ok) => ({ cls: "gha", name, run: async batch => batch.map(j => ({ id: j.id, ok, machine: name, seconds: 1, failed: ok ? undefined : ["mod::flaky"] })) });
  await dispatch(jobs, [lane("g1", false), lane("g2", true)]);
  const v = verdict(jobs, { sha: SHA, shards: 6, results: [] });
  expect([v.problems, v.moves]).toEqual([[], []]);
  expect(v.unstable).toEqual(["UNSTABLE fmt: failed (mod::flaky) on g1, then passed on g2"]);
  expect(failedTests("test a::b ... ok\ntest a::c ... FAILED\n(fail) suite > name [1.23ms]\n")).toEqual(["a::c", "suite > name"]);
});

test("a stuck job of a pack is stopped by itself, and the jobs after it still run", () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-pack-"));
  try {
    // timeout -k 30 SEC bash -c CMD, without the wait.
    writeFileSync(join(dir, "timeout"), `#!/bin/sh\n[ "$1 $2 $3" = "-k 30 7" ] || exit 1\ncase "$6" in *stuck*) exit 124;; esac\nshift 3\nexec "$@"\n`);
    chmodSync(join(dir, "timeout"), 0o755);
    const jobs = [{ id: "a", cmd: "echo stuck" }, { id: "b", cmd: "x='1 2'; [ \"$x\" = '1 2' ]" }, { id: "c", cmd: "set -e; false; true" }];
    const r = Bun.spawnSync(["bash", "-c", `rc=0\n${packScript(jobs, 7)}`], { env: { ...process.env, PATH: `${dir}:${process.env.PATH}` } });
    expect(r.exitCode).toBe(1);
    expect(jobResults(r.stdout.toString()).map(j => [j.id, j.ok, j.failed])).toEqual([["a", false, ["stopped at its deadline"]], ["b", true, undefined], ["c", false, []]]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("runs that GitHub does not let us cancel are named instead of waited for", async () => {
  const never = () => new Promise(() => {});
  const run = { id: 7, display_title: "farm-test on x fleet-t-g1", status: "in_progress" };
  const stop = (list, request) => cancelRuns({ tag: "fleet-t", gh: { request, sleep: async () => {} }, watcher: { list } }, 1);
  expect((await stop(never, never)).join()).toContain("fleet-t-g*");
  expect((await stop(async () => [run], never)).join()).toContain("/actions/runs/7");
  expect((await stop(async () => { throw new Error("GitHub run list -> 401"); }, never)).join()).toContain("401");
  const asked = [];
  const list = async () => [{ ...run, status: asked.length ? "completed" : "in_progress" }];
  expect(await stop(list, async (...a) => asked.push(a.join(" ")))).toEqual([]);
  expect(asked).toEqual(["POST /actions/runs/7/cancel"]);
});

test("giving up on a host ends the ssh its script waits for, so that the script's trap runs", async () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-host-")), path = process.env.PATH;
  try {
    // Stands for build-remote.sh: a trap, and a child in the foreground that never ends by itself.
    writeFileSync(join(dir, "box"), `#!/usr/bin/env bash\ntrap 'echo released; exit 143' TERM\n: >'${dir}/ready'\ntail -f /dev/null\n`);
    chmodSync(join(dir, "box"), 0o755);
    process.env.PATH = `${dir}:${path}`;
    const ready = new Promise(resolve => {
      const watcher = watch(dir, () => existsSync(join(dir, "ready")) && (watcher.close(), resolve()));
    });
    const abort = new AbortController();
    const done = onHost([{ id: "fmt", kind: "cmd", group: "fmt", cmd: "true" }], { sha: SHA, os: "darwin", dir }, "slug", true, abort.signal);
    await ready;
    abort.abort();
    expect(await done).toEqual([]);
    expect(readFileSync(join(dir, "host-slug.log"), "utf8")).toContain("released");
  } finally {
    process.env.PATH = path;
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a build output outside the checkout is recognised, so that it is copied before packing", () => {
  expect([inside("src-tauri/target"), inside("."), inside(".."), inside("../t/debug"), inside("/t")]).toEqual([true, true, false, false, false]);
});

test("test binaries run directly get the stack size cargo would give them", () => {
  expect(Number(cargoStack().RUST_MIN_STACK)).toBeGreaterThan(2 * 1024 * 1024);
});
