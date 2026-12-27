import { expect, spyOn, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { featureFlag } from "../lib/crate-features.mjs";
import { cancelRuns, claim, dispatch, failedTests, hostScript, jobList, jobMode, jobResults, KNOWN_FAILURES, onHost, packScript, SECONDS, select, shardResult, verdict } from "./fleet.mjs";
import { cargoStack, inside, integrationTargets, osOnly, testTargets } from "./shard.mjs";

const SHA = "a".repeat(40);
const crates = ["browser", "new", "hub", "rd", "core"].map(n => `crates/ferryx-${n}/Cargo.toml`);
const list = (over = {}) => jobList({ os: "linux", shards: 6, crates, gha: true, integration: 0, uiShards: 2, hubShards: 1, ...over });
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


test("macOS integration jobs wait for the cross-built bundle and bring its build along", () => {
  const jobs = select(jobList({ os: "darwin", shards: 1, crates: [], gha: true, integration: 1 }), "integration");
  expect(ids(jobs)).toEqual(["itest-0", "lib-build"]);
  const gha = { cls: "gha", name: "g" }, host = { cls: "host", name: "h" }, live = [gha, host];
  expect(ids(claim(gha, jobs, live))).toEqual(["lib-build"]);
  const build = jobs.find(j => j.kind === "build");
  build.state = "running";
  expect(claim(gha, jobs, live)).toEqual([]);
  Object.assign(build, { state: "done", ok: true });
  expect(claim(host, jobs, live)).toEqual([]);
  expect(ids(claim(gha, jobs, live))).toEqual(["itest-0"]);
});

test("--only keeps the named jobs, and the whole library suite or none of it", () => {
  expect(ids(select(list(), "fmt,ui"))).toEqual(["fmt", "ui-build", "ui-test-0", "ui-test-1"]);
  expect(ids(select(list(), "ui-build"))).toEqual(["ui-build"]);
  expect(ids(select(list(), "crates"))).toEqual(["ferryx-browser", "ferryx-new", "ferryx-hub", "ferryx-rd", "ferryx-core"]);
  expect(ids(select(list(), "lib"))).toEqual(ids(list({ os: "darwin" })));
  expect(() => select(list(), "fmt,nothing")).toThrow("nothing");
});

test("UI shards fan out onto separate runners and never pack with Rust jobs", () => {
  const jobs = list({ uiShards: 4 });
  const uiJobs = jobs.filter(j => j.group === "ui");
  expect(uiJobs.map(j => j.id)).toEqual(["ui-build", "ui-test-0", "ui-test-1", "ui-test-2", "ui-test-3"]);
  expect(uiJobs.slice(1).map(j => j.cmd)).toEqual([1, 2, 3, 4].map(n => `bun run --cwd ui test -- --shard=${n}/4`));
  const gha = { cls: "gha", name: "g1" };
  const picked = claim(gha, uiJobs, [gha], { seconds: SECONDS });
  expect(picked.map(j => j.id)).toEqual(["ui-build"]);
  const nextPicked = claim(gha, uiJobs.slice(1), [gha], { seconds: SECONDS });
  expect(nextPicked.map(j => j.id)).toEqual(["ui-test-0"]);
});

test("ferryx-hub-engine shards fan out across runners with nextest --partition hash:k/N", () => {
  const jobs = list({ crates: [...crates, "crates/ferryx-hub-engine/Cargo.toml"], hubShards: 4 });
  const hubJobs = jobs.filter(j => j.id.startsWith("ferryx-hub-engine-"));
  expect(hubJobs.map(j => j.id)).toEqual(["ferryx-hub-engine-0", "ferryx-hub-engine-1", "ferryx-hub-engine-2", "ferryx-hub-engine-3"]);
  expect(hubJobs.map(j => j.cmd)).toEqual(
    [1, 2, 3, 4].map(n => expect.stringContaining(`--partition hash:${n}/4`)),
  );
  const gha = { cls: "gha", name: "g1" };
  const picked = claim(gha, hubJobs, [gha], { seconds: SECONDS });
  expect(picked.map(j => j.id)).toEqual(["ferryx-hub-engine-0"]);
});

test("crates named like a sharded crate share a runner with any crate of their setup mode", () => {
  const gha = { cls: "gha", name: "g1" };
  for (const pair of [["ferryx-hub-proto", "ferryx-daemon-protocol"], ["ferryx-daemon-client", "ferryx-vault"], ["ferryx-hub-runtime", "ferryx-rd"]]) {
    const jobs = list({ crates: pair.map(n => `crates/${n}/Cargo.toml`) }).filter(j => j.group === "crates");
    expect(ids(claim(gha, jobs, [gha], { seconds: SECONDS }))).toEqual(pair);
  }
});

test("ferryx-daemon shards fan out across runners and pack isolates pure-rust from full crates", () => {
  const mix = [
    "crates/ferryx-hub-core/Cargo.toml",
    "crates/ferryx-rd/Cargo.toml",
    "crates/ferryx-account/Cargo.toml",
    "crates/ferryx-vault/Cargo.toml",
    "crates/ferryx-daemon/Cargo.toml",
  ];
  const jobs = list({ crates: mix, daemonShards: 2 });
  const daemonJobs = jobs.filter(j => j.id.startsWith("ferryx-daemon-"));
  expect(daemonJobs.map(j => j.id)).toEqual(["ferryx-daemon-0", "ferryx-daemon-1"]);
  expect(daemonJobs.map(j => j.cmd)).toEqual(
    [1, 2].map(n => expect.stringContaining(`--partition hash:${n}/2`)),
  );
  expect(jobMode({ id: "ferryx-hub-core", group: "crates" })).toBe("pure-rust");
  expect(jobMode({ id: "ferryx-vault", group: "crates" })).toBe("vt-rust");
  expect(jobMode({ id: "ferryx-rd", group: "crates" })).toBe("full");
  const gha = { cls: "gha", name: "g1" };
  const crateOnly = jobs.filter(j => j.group === "crates");
  const picked = claim(gha, crateOnly, [gha], { seconds: SECONDS });
  expect(picked.map(j => j.id)).toEqual(["ferryx-hub-core", "ferryx-account"]);
});

test("check and bins gate commands do not pass the removed server feature", () => {
  const jobs = list();
  expect(jobs.find(j => j.id === "check").cmd).toBe("cargo check --locked --manifest-path src-tauri/Cargo.toml");
  expect(jobs.find(j => j.id === "bins").cmd).toBe("cargo test --locked --manifest-path src-tauri/Cargo.toml --bins --no-fail-fast");
  for (const id of ["check", "bins"]) {
    expect(jobs.find(j => j.id === id).cmd).not.toContain("--features");
  }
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
    if (j.id === "ui-build") return again;
    if (j.id === "lib-1") return again ? true : undefined;
    if (j.id === "lib-2") return undefined;
    return true;
  };
  await dispatch(jobs, fleet(all.map(([cls, name]) => [cls, name, answer])).lanes);
  expect([tries.fmt, tries["ui-build"], tries["lib-1"], tries["lib-2"], tries.clippy]).toEqual([2, 2, 2, 2, 1]);
  const job = id => jobs.find(j => j.id === id);
  expect([job("fmt").state, job("fmt").ok]).toEqual(["done", false]);
  expect([job("ui-build").ok, job("lib-1").ok, job("lib-2").state]).toEqual([true, true, "lost"]);
  expect(jobs.filter(j => j.moved).map(j => j.id).sort()).toEqual(["fmt", "lib-1", "lib-2", "ui-build"]);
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

test("a machine that was asked for runs the commands when it finds no share of the suite", async () => {
  const jobs = select(list({ os: "windows", gha: false, integration: 2 }), "integration"), { lanes, ranOn } = fleet([["host", "h"]]);
  lanes[0].share = 2;
  await dispatch(jobs, lanes);
  expect(jobs.map(j => [j.state, j.ok, ranOn(j.id)])).toEqual([["done", true, ["h"]], ["done", true, ["h"]]]);

  // The first host takes every shard and cannot run a slice, so the second one, left without a share, has to.
  const both = list({ os: "windows", gha: false, integration: 2 });
  const two = fleet([["host", "h1", j => j.kind === "shard"], ["host", "h2"]]);
  for (const l of two.lanes) l.share = 6;
  await dispatch(both, two.lanes);
  expect(both.every(j => j.state === "done" && j.ok)).toBe(true);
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
  const changed = over => run.map(j => (j.id === "ui-build" ? { ...j, ...over } : j));
  for (const over of [{ ok: false }, { state: "running" }, { state: "lost" }, { state: "pending" }, { reports: 2 }]) expect(judge({}, changed(over))).toContain("job ui-build");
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
  expect(cmd).toStartWith("f=$(bun scripts/lib/crate-features.mjs crates/ferryx-new/Cargo.toml) && bash scripts/lib/cargo-test-run.sh");
  expect(cmd).toContain("--manifest-path crates/ferryx-new/Cargo.toml ");
  const meta = { packages: [{ id: "p", manifest_path: resolve("crates/a/Cargo.toml") }], resolve: { nodes: [{ id: "p", features: ["test-support", "default", "desktop"] }] } };
  expect(featureFlag(meta, "crates/a/Cargo.toml")).toBe("--features desktop,test-support");
  expect(featureFlag(meta, "crates/other/Cargo.toml")).toBe("");
});

test("integration targets come from cargo, with required features and own harnesses", () => {
  const meta = { packages: [{ id: "s", manifest_path: resolve("src-tauri/Cargo.toml"), targets: [{ name: "b", kind: ["test"], "required-features": ["desktop", "qa"] }, { name: "lib", kind: ["lib"] }, { name: "a", kind: ["test"] }] }], resolve: { nodes: [{ id: "s", features: ["desktop"] }] } };
  expect(integrationTargets(meta, { test: [{ name: "a", harness: false }] })).toMatchObject([{ name: "a", features: [], harness: false }, { name: "b", features: ["qa"], harness: true }]);
});

test("off Linux an integration target runs only if it gates something on that OS", () => {
  const mac = '#[cfg(target_os = "macos")]\n#[test]\nfn t() {}', win = "#![cfg(windows)]", not = '#[cfg(not(target_os = "macos"))]\n#[cfg(any(unix, windows))]';
  expect([mac, win, not].map(s => osOnly(s, "darwin"))).toEqual([true, false, false]);
  expect([mac, win, not].map(s => osOnly(s, "win32"))).toEqual([false, true, false]);
  expect(osOnly(not, "linux")).toBe(true);
  expect(ids(list({ os: "windows", integration: 2 })).slice(0, 3)).toEqual(["itest-0", "itest-1", "lib-build"]);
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
  const time = clock(), jobs = select(list(), "fmt,ui-build");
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
  expect(failedTests("test a::b ... ok\ntest a::c ... FAILED\n(fail) suite > name [1.23ms]\n    FAIL [   0.451s] ferryx-hub::bot_switch switches_tokens\n FAIL  src/App.test.tsx > renders\n")).toEqual([
    "a::c",
    "suite > name",
    "ferryx-hub::bot_switch switches_tokens",
    "src/App.test.tsx > renders",
  ]);
});

test("a stuck job of a pack is stopped by itself, and the jobs after it still run", () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-pack-"));
  try {
    // timeout -k 30 SEC bash -c CMD, without the wait.
    writeFileSync(join(dir, "timeout"), `#!/bin/sh\n[ "$1" != --version ] || exit 0\necho "$1 $2 $3" >>'${dir}/limits'\ncase "$6" in *stuck*) exit 124;; esac\nshift 3\nexec "$@"\n`);
    chmodSync(join(dir, "timeout"), 0o755);
    const jobs = [{ id: "a", cmd: "echo stuck" }, { id: "b", cmd: "x='1 2'; [ \"$x\" = '1 2' ]" }, { id: "c", cmd: "set -e; false; true" }, { id: "itest-0", group: "integration", cmd: "true" }];
    const r = Bun.spawnSync(["bash", "-c", `rc=0\n${packScript(jobs, 7)}`], { env: { ...process.env, PATH: `${dir}:${process.env.PATH}` } });
    expect(r.exitCode).toBe(1);
    expect(jobResults(r.stdout.toString()).map(j => [j.id, j.ok, j.failed])).toEqual([["a", false, ["stopped at its deadline"]], ["b", true, undefined], ["c", false, []], ["itest-0", true, undefined]]);
    // An integration slice gets the double time its lane allows it.
    expect(readFileSync(join(dir, "limits"), "utf8")).toBe("-k 30 7\n-k 30 7\n-k 30 7\n-k 30 14\n");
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
  const accept = async (...a) => (asked.push(a.join(" ")), new Response(null, { status: 202 }));
  expect(await stop(list, accept)).toEqual([]);
  expect(asked).toEqual(["POST /actions/runs/7/cancel"]);
  // Refused every time, and accepted but slow to end.
  const refused = (await stop(async () => [run], async () => new Response(null, { status: 403 }))).join();
  expect(refused).toContain("403");
  expect(refused).toContain("/actions/runs/7");
  const said = spyOn(console, "log").mockImplementation(() => {});
  try {
    expect(await stop(async () => [run], accept)).toEqual([]);
    expect(said.mock.calls.flat().join()).toContain("/actions/runs/7");
  } finally {
    said.mockRestore();
  }
});

test("giving up on a host ends the ssh its script waits for, so that the script's trap runs", async () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-host-")), path = process.env.PATH;
  const abort = new AbortController();
  const procs = new Set();
  try {
    // Stands for the bash that runs build-remote.sh: a trap, and a child in the foreground that never
    // ends by itself and loses the first signal, as one that bash is just starting does.
    const ready = join(dir, "ready");
    expect(Bun.spawnSync(["mkfifo", ready]).exitCode).toBe(0);
    writeFileSync(join(dir, "bash"), `#!/bin/bash
[ "$1" != -c ] || exec /bin/bash "$@"
trap 'echo released; exit 143' TERM
/bin/bash -c 'trap "trap - TERM" TERM; : >"$0"; while :; do tail -f /dev/null; done' '${ready}'
`);
    chmodSync(join(dir, "bash"), 0o755);
    process.env.PATH = `${dir}:${path}`;
    const done = onHost([{ id: "fmt", kind: "cmd", group: "fmt", cmd: "true" }], { sha: SHA, os: "darwin", dir, procs }, "slug", false, abort.signal);
    // Ends once the child has opened the pipe, after its trap is set.
    await Bun.spawn(["cat", ready], { stdout: "ignore" }).exited;
    abort.abort();
    expect(await done).toEqual([]);
    expect(readFileSync(join(dir, "host-slug.log"), "utf8")).toContain("released");
  } finally {
    abort.abort();
    for (const p of procs) {
      try {
        process.kill(-p.pid, "SIGKILL");
      } catch {}
    }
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

const cli = (...args) => {
  const p = Bun.spawnSync(["bun", "scripts/test-fleet/fleet.mjs", ...args], { cwd: resolve(import.meta.dir, "../.."), stdout: "pipe", stderr: "pipe" });
  return { code: p.exitCode, out: p.stdout.toString(), err: p.stderr.toString() };
};

test("a numeric option that is not an integer of its minimum is refused with the usage", () => {
  // The revision does not exist, so an accepted value fails later and never starts a fleet.
  const run = (name, value) => cli("--ref", "no-such-revision", name, value);
  for (const [name, value] of [["--shards", "2O"], ["--shards", "0"], ["--integration-jobs", "0"], ["--integration-jobs", "1.5"], ["--ui-shards", "0"], ["--gha", "-1"], ["--hosts", "x"], ["--batch", "0"], ["--host-jobs", ""], ["--host-shards", "0"], ["--ttl", "5"], ["--deadline", "0"]]) {
    const { code, err } = run(name, value);
    expect([name, value, code]).toEqual([name, value, 2]);
    expect(err).toContain(`${name} needs an integer`);
    expect(err).toContain("usage: fleet.mjs");
  }
  expect(run("--gha", "0").code).not.toBe(2);
});

test("a selected group without a job and a suite that listed no test never pass", () => {
  const judge = (jobs, more) => verdict(jobs, { sha: SHA, shards: 0, results: [], integration: [], ...more }).problems.join("\n");
  const done = jobs => jobs.map(j => ({ ...j, state: "done", ok: true }));
  expect(judge(done(select(list({ shards: 0 }), "fmt")), { groups: ["fmt", "lib", "integration"] })).toBe("lib was selected and has no job\nintegration was selected and has no job");
  const shards = done(list({ os: "darwin", shards: 1, gha: false }));
  expect(judge(shards, { shards: 1, results: [shard(0, { shards: 1, total: 0, tests: [], passed: 0 })] })).toContain("no library test was listed");
  const slices = done(select(list({ integration: 1 }), "integration"));
  expect(judge(slices, { integration: [slice(0, { shards: 1, total: 1, tests: ["a"], listed: 0, passed: 0, ignored: 0 })] })).toContain("integration: no test was listed");
});

test("every integration target of the revision runs a test or has a written exception", () => {
  const targets = testTargets(["src-tauri/tests/a.rs", "src-tauri/tests/b/main.rs", "src-tauri/tests/b/part.rs", "src-tauri/tests/support/x.rs", "src-tauri/tests/keeper_adopt_real_launchd.rs"], '[[test]]\nname = "declared"\n');
  expect(targets).toEqual(["a", "b", "declared", "keeper_adopt_real_launchd"]);
  const consolidated = testTargets(
    [],
    '[package]\nautotests = false\n[[test]]\nname = "integration"\n[[test]]\nname = "scoped_control"\n',
    'pub(crate) mod support {}\nmod worktree_safety;\n#[cfg(unix)]\nmod backend_hardening;\n',
  );
  expect(consolidated).toEqual(["backend_hardening", "scoped_control", "worktree_safety"]);
  const slices = select(list({ integration: 1 }), "integration").map(j => ({ ...j, state: "done", ok: true }));
  const report = slice(0, { shards: 1, total: 2, tests: ["a", "b"], ran: ["a", "b"] });
  expect(verdict(slices, { sha: SHA, shards: 6, results: [], integration: [report], targets }).problems).toEqual(["integration: no test of declared ran and it has no written exception"]);
});

test("a verdict read again fails when the leftover checks never ran", () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-test-"));
  try {
    const table = { sha: SHA, shards: 6, jobs: [{ id: "fmt", group: "fmt", kind: "cmd", state: "done", ok: true, reports: 1 }] };
    const replay = more => {
      writeFileSync(join(dir, "jobs.json"), JSON.stringify({ ...table, ...more }));
      return cli("verdict", dir);
    };
    const killed = replay({});
    expect(killed.code).toBe(1);
    expect(killed.out).toContain("leftover boxes and R2 objects were never checked");
    expect(replay({ leftovers: [] }).code).toBe(0);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// A clock that jumps to its next timer, and drives a dispatch with it until that ends.
function virtual() {
  let now = 0;
  const timers = new Set();
  const timer = (ms, fn) => {
    const t = { at: now + ms, fn };
    timers.add(t);
    return () => timers.delete(t);
  };
  const drive = async promise => {
    let ended = false;
    const result = promise.finally(() => { ended = true; });
    for (let step = 0; ; step++) {
      await new Promise(setImmediate);
      if (ended) return result;
      const next = [...timers].sort((a, b) => a.at - b.at)[0];
      if (!next || step > 20_000) throw new Error(next ? "the fleet did not end" : "the fleet waits and nothing can wake it");
      timers.delete(next);
      now = next.at;
      next.fn();
    }
  };
  return { timer, drive };
}

// What a lane's run does with a batch: answers, beats for ever, says nothing, waits in a queue.
function behaving(time, lane, plan) {
  return {
    ...lane,
    run: (batch, alive, signal) => {
      const how = plan(batch, signal);
      const answer = (ok = true) => batch.map(j => ({ id: j.id, ok, machine: lane.name, seconds: 1, shard: j.kind === "shard" ? shard(j.index, { machine: lane.name, ...(ok ? {} : { passed: 0, failed: ["t"] }) }) : undefined }));
      if (how === "throw") return Promise.reject(new Error("unavailable"));
      alive(`${lane.name}-box`, how !== "queued");
      return new Promise(resolve => {
        const beat = () => { if (!signal?.aborted) { alive(undefined, how !== "queued"); time.timer(5, beat); } };
        // Only a lane with a deadline keeps beating while stuck: a sandbox lane beats once.
        if (how === "silent" || (how === "stuck" && !lane.deadline)) return;
        if (how === "stuck" || how === "queued") return how === "stuck" || lane.queue ? void time.timer(5, beat) : resolve([]);
        time.timer(how === "late" ? 1000 : 10, () => resolve(how === "lost" ? [] : answer(how !== "fail")));
      });
    },
  };
}

const limited = { gha: { silence: 40, deadline: 100, hedge: 30, queue: 200, renew: true }, "gha-shard": { silence: 40, deadline: 100, queue: 200, renew: true }, sandbox: { silence: 40 }, host: { silence: 40, deadline: 100 } };

test("the order that left a fleet waiting ends with every job run, and says what it waits for", async () => {
  const time = virtual(), jobs = list({ shards: 2, integration: 1 }).filter(j => ["itest-0", "ui-build", "lib-build", "lib-0", "lib-1"].includes(j.id));
  const tries = {};
  const once = (id, how) => batch => (batch.some(j => j.id === id) && !(tries[id] ??= 0, tries[id]++) ? how : undefined);
  const plan = batch => once("itest-0", "lost")(batch) ?? once("lib-build", "stuck")(batch) ?? once("ui-build", "stuck")(batch) ?? once("lib-0", "stuck")(batch) ?? "ok";
  // No spare lane: every slot given up on has to open again.
  const lanes = [["gha", "g1"], ["gha", "g2"], ["gha-shard", "s1"]].map(([cls, name]) => behaving(time, { cls, name, ...limited[cls] }, plan));
  const said = [], log = console.log;
  console.log = line => said.push(line);
  try {
    expect(await time.drive(dispatch(jobs, lanes, { timer: time.timer, every: 50 }))).toEqual([]);
  } finally {
    console.log = log;
  }
  expect(jobs.map(j => [j.id, j.state, j.ok, j.reports])).toEqual(jobs.map(j => [j.id, "done", true, 1]));
  expect(said.join("\n")).toContain("fleet: waiting for lib-0,lib-1 on s1-box");
});

test("in any order of lost, late, hedged, failed, queued and unavailable lanes every job ends with one verdict", async () => {
  let seed = 7;
  const pick = n => (seed = (seed * 48271) % 2147483647) % n;
  const hows = ["ok", "ok", "ok", "fail", "lost", "late", "silent", "stuck", "queued", "throw"];
  const log = console.log;
  for (let round = 0; round < 400; round++) {
    const time = virtual(), jobs = list({ shards: 4, integration: 0 }), counted = [];
    const classes = ["gha", "gha-shard", "sandbox", "host"];
    const lanes = Array.from({ length: 1 + pick(6) }, (_, n) => {
      const cls = classes[pick(classes.length)];
      // How often this round's machines misbehave.
      const rough = pick(4);
      return behaving(time, { cls, name: `${cls}-${n}`, ...limited[cls] }, () => (pick(4) < rough ? hows[pick(hows.length)] : "ok"));
    });
    const said = [];
    console.log = line => said.push(line);
    try {
      await time.drive(dispatch(jobs, lanes, { timer: time.timer, every: 500, record: results => counted.push(...results.map(r => r.id)) }))
        .catch(e => { throw new Error(`round ${round}: ${e.message}: ${said.slice(-4).join(" | ")}`); });
    } finally {
      console.log = log;
    }
    const unrun = jobs.filter(j => j.state === "pending").map(j => j.id);
    expect([round, jobs.filter(j => !["done", "lost", "pending"].includes(j.state)).map(j => j.id)]).toEqual([round, []]);
    expect([round, counted.sort()]).toEqual([round, jobs.filter(j => j.state === "done").map(j => j.id).sort()]);
    for (const j of jobs) expect([round, j.id, j.reports]).toEqual([round, j.id, j.state === "done" ? 1 : 0]);
    if (unrun.length) expect([round, said.at(-1)]).toEqual([round, `fleet: ERROR no machine can run ${unrun.join(", ")}`]);
  }
});

test("a known failure is named and passes, and its entry has to go once it no longer fails", () => {
  const known = [{ test: "a::broken", os: "linux", reason: "why", date: "2026-12-25" }];
  const done = select(list({ shards: 1, integration: 1 }), "lib,integration").map(j => ({ ...j, state: "done", ok: true }));
  const lib = shard(0, { shards: 1, total: 1, tests: ["m::t"] });
  const itest = over => slice(0, { shards: 1, total: 1, tests: ["a"], ran: ["a"], names: ["a::broken", "a::fine"], listed: 2, passed: 1, ignored: 0, ...over });
  const judge = (over, more) => verdict(done, { sha: SHA, shards: 1, results: [lib], integration: [itest(over)], known, ...more });
  const failing = judge({ failed: ["a::broken"] });
  expect([failing.problems, failing.knownFailures]).toEqual([[], ["KNOWN FAILURE a::broken: why"]]);
  expect(judge({ failed: ["a::broken", "a::fine"] }).problems).toEqual(["integration: FAILED a::fine (shard 0 on m)"]);
  expect(judge({ failed: [] }).problems).toEqual(["known failure a::broken did not fail on m: remove its entry"]);
  expect(judge({ names: ["a::fine"] }).problems).toEqual(["known failure a::broken did not run or no longer exists: remove its entry"]);
  // On another OS the entry says nothing: the failure fails the run.
  expect(judge({ failed: ["a::broken"] }, { os: "darwin" }).problems).toEqual(["integration: FAILED a::broken (shard 0 on m)"]);
  // A run that left a suite out cannot say the test is gone.
  expect(verdict(select(list({ integration: 0, shards: 1 }), "fmt").map(j => ({ ...j, state: "done", ok: true })), { sha: SHA, shards: 0, results: [], known }).problems).toEqual([]);
});

test("an entry for hosted runners holds only there, and a slice with only known failures is not run again", () => {
  const known = [{ test: "a::broken", os: "darwin", machine: "gha-", reason: "why", date: "2026-12-25" }];
  const slices = select(list({ os: "darwin", integration: 1, shards: 1 }), "integration").map(j => ({ ...j, state: "done", ok: true }));
  const judge = (machine, failed) => verdict(slices, { sha: SHA, shards: 1, results: [], os: "darwin", known, integration: [slice(0, { shards: 1, total: 1, tests: ["a"], names: ["a::broken"], machine, failed })] }).problems;
  expect(judge("gha-macos-15#1", ["a::broken"])).toEqual([]);
  expect(judge("maho-mac", ["a::broken"])).toEqual(["integration: FAILED a::broken (shard 0 on maho-mac)"]);
  expect(judge("maho-mac", [])).toEqual([]);
  const entry = KNOWN_FAILURES.find(k => k.machine === "gha-macos-15");
  const report = { kind: "integration", index: 0, complete: true, failed: [entry.test], machine: "gha-macos-15#1", seconds: 1 };
  expect(shardResult(report, "darwin").ok).toBe(true);
  expect(shardResult({ ...report, machine: "maho-mac" }, "darwin").ok).toBe(false);
  expect(shardResult({ ...report, failed: [entry.test, "a::other"] }, "darwin").ok).toBe(false);
  expect(shardResult({ ...report, complete: false }, "darwin").ok).toBe(false);
});

test("the final line of a run with a known failure is never a plain PASS", () => {
  const dir = mkdtempSync(join(tmpdir(), "fleet-test-"));
  try {
    const entry = KNOWN_FAILURES.find(k => k.machine === "gha-macos-15");
    const [target] = entry.test.split("::");
    mkdirSync(join(dir, "results"));
    writeFileSync(join(dir, "results", "0-itest-0.json"), JSON.stringify(slice(0, { machine: "gha-macos-15#1", shards: 1, total: 1, tests: [target], ran: [target], names: [entry.test], listed: 1, passed: 0, ignored: 0, failed: [entry.test] })));
    writeFileSync(join(dir, "jobs.json"), JSON.stringify({ sha: SHA, os: "darwin", shards: 0, leftovers: [], targets: [target], jobs: [{ id: "itest-0", group: "integration", kind: "cmd", state: "done", ok: true, reports: 1 }] }));
    const { code, out } = cli("verdict", dir);
    expect(code).toBe(0);
    expect(out).toContain(`fleet: KNOWN FAILURE ${entry.test}: ${entry.reason}`);
    expect(out).toContain("PASS with 1 known failures");
    expect(out).not.toMatch(/: PASS$/m);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("hostScript skips the ui build for pure crate, fmt, policy, and ui batches and keeps it for src-tauri and shards", () => {
  // Check the script body after the inlined batch-setup.sh helper definitions.
  const body = script => script.split('git -C "$c" worktree add').at(-1);
  const crateOnly = hostScript({ sha: SHA, slug: "s", deadline: 60, jobs: [{ id: "ferryx-daemon", group: "crates", cmd: "true" }, { id: "fmt", group: "fmt", cmd: "true" }] });
  expect(body(crateOnly)).not.toContain("bun run --cwd ui build");
  expect(body(crateOnly)).toContain("cargo-nextest");
  const uiOnly = hostScript({ sha: SHA, slug: "s", deadline: 60, jobs: [{ id: "ui-test-0", group: "ui", cmd: "true" }] });
  expect(body(uiOnly)).toContain("bun install --cwd ui --frozen-lockfile");
  expect(body(uiOnly)).not.toContain("bun run --cwd ui build");
  expect(body(uiOnly)).not.toContain("fx_submodule_checkout");
  const withCheck = hostScript({ sha: SHA, slug: "s", deadline: 60, jobs: [{ id: "check", group: "check", cmd: "true" }] });
  expect(body(withCheck)).toContain("bun run --cwd ui build");
  const shards = hostScript({ sha: SHA, slug: "s", deadline: 60, shards: 4, index: [0] });
  expect(body(shards)).toContain("bun run --cwd ui build");
});

test("SECONDS covers every split crate in crates/split-crates.txt for tight GHA runner packing", () => {
  const split = readFileSync(resolve(import.meta.dir, "../../crates/split-crates.txt"), "utf8")
    .split(/\r?\n/)
    .map(l => l.split("#")[0].trim())
    .filter(Boolean)
    .map(m => m.split("/").at(-2));
  const missing = split.filter(name => !(name in SECONDS));
  expect(missing).toEqual([]);
});
