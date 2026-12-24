import { expect, test } from "bun:test";
import { dispatch, jobList, select, splitCrates, verdict } from "./fleet.mjs";

const SHA = "a".repeat(40);
const crates = ["crates/ferryx-browser/Cargo.toml", "crates/ferryx-new/Cargo.toml"];
const list = (over = {}) => jobList({ os: "linux", shards: 6, crates, gha: true, ...over });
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

test("crate jobs come from the split list, so a new crate needs no fleet change", () => {
  expect(splitCrates("# split\ncrates/a/Cargo.toml  # first\r\n\n crates/b/Cargo.toml\n")).toEqual(["crates/a/Cargo.toml", "crates/b/Cargo.toml"]);
  const jobs = list({ crates: [...crates, "crates/ferryx-hub/Cargo.toml"] });
  for (const crate of ["ferryx-browser", "ferryx-new", "ferryx-hub", "ferryx-rd", "ferryx-core"]) {
    const found = jobs.filter(j => j.id === crate);
    expect(found).toHaveLength(1);
    expect(found[0].cmd).toContain(`--manifest-path crates/${crate}/Cargo.toml`);
  }
  expect(ids(list({ os: "darwin" }))).toEqual(["lib-build", "lib-0", "lib-1", "lib-2", "lib-3", "lib-4", "lib-5"]);
  expect(ids(list({ gha: false }))).not.toContain("lib-build");
});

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

test("a lost job runs once more, a failed one does not", async () => {
  const jobs = list(), tries = {};
  const answer = j => {
    tries[j.id] = (tries[j.id] ?? 0) + 1;
    if (j.id === "fmt") return false;
    if (j.id === "lib-1") return tries[j.id] > 1 ? true : undefined;
    if (j.id === "lib-2") return undefined;
    return true;
  };
  await dispatch(jobs, fleet(all.map(([cls, name]) => [cls, name, answer])).lanes);
  expect([tries.fmt, tries["lib-1"], tries["lib-2"]]).toEqual([1, 2, 2]);
  expect(jobs.find(j => j.id === "lib-2").state).toBe("lost");
  expect(jobs.find(j => j.id === "lib-1").state).toBe("done");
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
  expect(seen).toEqual([["g", ["lib-build"]]]);
  expect(verdict(jobs, { sha: SHA, shards: 6, results: [] }).problems.join("\n")).toContain("lib-build");
});

test("a machine that was asked for takes its share of the suite at once", async () => {
  const jobs = list({ os: "windows" }), { lanes, ranOn } = fleet([["host", "h"], ["gha", "g"], ["gha-shard", "s"]]);
  lanes[0].share = 2;
  await dispatch(jobs, lanes);
  expect([ranOn("lib-4"), ranOn("lib-5"), ranOn("lib-0")]).toEqual([["h"], ["h"], ["s"]]);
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
