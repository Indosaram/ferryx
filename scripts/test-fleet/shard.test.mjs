import { expect, test } from "bun:test";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { plan } from "./fleet.mjs";
import { chunk, lastStarted, merge, parseList, parseRun, shardOf } from "./shard.mjs";

const tests = Array.from({ length: 23 }, (_, i) => `m::t${i}`).sort();
const result = (index, over = {}) => {
  const mine = shardOf(tests, 4, index);
  return { index, shards: 4, commit: "c", listSha: "l", total: tests.length, machine: "x", tests: mine, passed: mine.length, ignored: 0, failed: [], complete: true, ...over };
};
const all = () => [0, 1, 2, 3].map(i => result(i));

test("shards cover every test once and chunks keep the order", () => {
  expect([0, 1, 2, 3].flatMap(i => shardOf(tests, 4, i)).sort()).toEqual(tests);
  const parts = chunk(tests, 20);
  expect(parts.length).toBeGreaterThan(1);
  expect(parts.flat()).toEqual(tests);
});

test("the list drops benchmarks and the GPU suite", () => {
  expect(parseList("b::two: test\r\na::one: test\nx: bench\nnative_terminal::renderer::g: test\n")).toEqual(["a::one", "b::two"]);
});

test("a run is complete only when the summary accounts for every test", () => {
  const text = "noise\nfailures:\n\n---- a::b stdout ----\nboom\n\nfailures:\n    a::b\n\ntest result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 9 filtered out; finished in 1s\n";
  expect(parseRun(text, 4)).toEqual({ complete: true, passed: 2, ignored: 1, failed: ["a::b"] });
  expect(parseRun(text, 5).complete).toBe(false);
  expect(parseRun("test a::b ... ", 1).complete).toBe(false);
});

test("merge passes only a full, agreeing, green set", () => {
  expect(merge(all(), 4).problems).toEqual([]);
  expect(merge(all().slice(1), 4).problems).toContain("shard 0 has no result");
  expect(merge([...all(), result(2)], 4).problems).toContain("shard 2 was reported twice");
  expect(merge([...all().slice(1), result(0, { listSha: "other" })], 4).problems).toContain("machines disagree on listSha: l, other");
  expect(merge([...all().slice(1), result(0, { complete: false })], 4).problems.length).toBe(1);
  expect(merge([...all().slice(1), result(0, { failed: ["m::t0"] })], 4).problems.length).toBe(1);
});

test("the plan hands every shard to exactly one machine", () => {
  for (const [gha, hosts] of [[6, 1], [3, 2], [0, 3], [40, 0]]) {
    const { host, runners } = plan({ shards: 24, gha, hosts, hostShards: 8 });
    expect([...host, ...runners].flat().sort((a, b) => a - b)).toEqual(Array.from({ length: 24 }, (_, i) => i));
  }
});

test("a process that died is blamed on the test it was running", () => {
  expect(lastStarted("test a::one ... ok\ntest fake::x ... ok\ntest a::two ... half a line", ["a::one", "a::two", "a::three"])).toBe("a::two");
  expect(lastStarted("no output", ["a::one"])).toBeUndefined();
});

test("run refuses binaries of another revision or with another test list", async () => {
  const root = resolve(import.meta.dir, "../..");
  const head = Bun.spawn(["git", "rev-parse", "HEAD"], { cwd: root, stdout: "pipe" });
  const commit = (await new Response(head.stdout).text()).trim();
  const dir = mkdtempSync(join(tmpdir(), "shard-test-"));
  try {
    const exe = join(dir, "exe");
    writeFileSync(exe, '#!/bin/sh\necho "a::one: test"\n');
    chmodSync(exe, 0o755);
    // Bun prints the source around a throw, so the reported error line is matched, not any mention.
    for (const [built, message] of [[{ commit: "0".repeat(40) }, "error: the binaries were built from"], [{ commit, listSha: "other" }, "error: the binary lists other tests"]]) {
      writeFileSync(join(dir, "bins.json"), JSON.stringify({ exe, ...built }));
      const run = Bun.spawn(["bun", "scripts/test-fleet/shard.mjs", "run", "--from", dir, "--shards", "1", "--index", "0", "--out", join(dir, "out")], { cwd: root, stdout: "ignore", stderr: "pipe" });
      expect(await new Response(run.stderr).text()).toContain(message);
      expect(await run.exited).not.toBe(0);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
