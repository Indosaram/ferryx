#!/usr/bin/env bun
// Splits the src-tauri library tests over machines without compiling per shard.
//   build --out DIR [--bundle FILE]        compile once, write DIR/bins.json (binaries, revision, test list hash);
//                                          FILE packs what a machine needs to run it
//   run --from DIR --shards N --index A,B --out DIR
//                                          run those shards of the build in DIR, one DIR/shard-<i>.json each
//   merge --shards N DIR...                one verdict; fails on a missing, doubled or failed test
// Every machine derives the same split from the sorted `--list` output, so nothing but the
// shard number has to be agreed on. merge proves it: all shards must report the same list hash.
import { createHash } from "node:crypto";
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";

// The exclusions scripts/ci-native-tests.sh applies: a real GPU and the omo CLI.
const SKIP = ["native_terminal::renderer::", "terminal::tests::test_spawn_startup_command_omo"];
// Windows caps a command line at 32,767 characters.
const MAX_ARGS = 24_000;
// A whole shard takes one to three minutes, so a process still running after this is stuck.
const CHUNK_TIMEOUT_MS = 600_000;

export function parseList(text) {
  return text.split(/\r?\n/).filter(l => l.endsWith(": test")).map(l => l.slice(0, -": test".length))
    .filter(n => !SKIP.some(s => n.includes(s))).sort();
}

export function shardOf(tests, shards, index) {
  return tests.filter((_, i) => i % shards === index);
}

const listHash = tests => createHash("sha256").update(tests.join("\n")).digest("hex");

const head = async () => (await capture(["git", "rev-parse", "HEAD"])).text.trim();

async function listTests(bin) {
  const listed = await capture([bin, "--list", "--format", "terse"], { cwd: "src-tauri" });
  if (listed.code) throw new Error(`${bin} --list exited ${listed.code}`);
  const all = parseList(listed.text);
  if (!all.length) throw new Error("the test binary lists no tests");
  return all;
}

export function chunk(names, max = MAX_ARGS) {
  const out = [];
  let size = Infinity;
  for (const n of names) {
    if (size + n.length + 1 > max) { out.push([]); size = 0; }
    out.at(-1).push(n);
    size += n.length + 1;
  }
  return out;
}

// Reads libtest's closing summary. Tests print to the same stream, so per-test lines are not
// trusted; a process that died has no summary and leaves its chunk incomplete.
export function parseRun(text, expected) {
  const m = [...text.matchAll(/^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored;/gm)].at(-1);
  if (!m) return { complete: false, passed: 0, ignored: 0, failed: [] };
  const [passed, failedCount, ignored] = m.slice(1, 4).map(Number);
  const tail = text.slice(text.lastIndexOf("\nfailures:", m.index) + 1, m.index);
  const failed = failedCount ? [...tail.matchAll(/^ {4}(\S+)\r?$/gm)].map(x => x[1]) : [];
  return { complete: passed + failedCount + ignored === expected && failed.length === failedCount, passed, ignored, failed };
}

// With one test thread libtest prints the name before it runs the test: the last one announced is
// the one a killed or crashed process died in.
export function lastStarted(text, names) {
  const known = new Set(names);
  return [...text.matchAll(/^test (\S+)(?: - should panic)? \.\.\. /gm)].map(m => m[1]).filter(n => known.has(n)).at(-1);
}

export function merge(results, shards) {
  const problems = [];
  const seen = new Map();
  for (const r of results) {
    if (r.shards !== shards) problems.push(`shard ${r.index} was split into ${r.shards}, not ${shards}`);
    if (seen.has(r.index)) problems.push(`shard ${r.index} was reported twice`);
    seen.set(r.index, r);
    if (!r.complete) problems.push(`shard ${r.index} on ${r.machine} did not finish every test`);
    for (const f of r.failed) problems.push(`FAILED ${f} (shard ${r.index} on ${r.machine})`);
  }
  for (let i = 0; i < shards; i++) if (!seen.has(i)) problems.push(`shard ${i} has no result`);
  for (const key of ["commit", "listSha", "total"]) {
    const values = new Set(results.map(r => r[key]));
    if (values.size > 1) problems.push(`machines disagree on ${key}: ${[...values].join(", ")}`);
  }
  const names = results.flatMap(r => r.tests);
  if (new Set(names).size !== names.length) problems.push("a test ran in more than one shard");
  if (names.length !== (results[0]?.total ?? 0)) problems.push(`${names.length} tests assigned, ${results[0]?.total ?? 0} listed`);
  const sum = k => results.reduce((a, r) => a + r[k], 0);
  return { problems, total: names.length, passed: sum("passed"), ignored: sum("ignored"), failed: results.flatMap(r => r.failed) };
}

async function capture(cmd, opts = {}) {
  const p = Bun.spawn(cmd, { stdout: "pipe", stderr: "inherit", ...opts });
  const text = await new Response(p.stdout).text();
  return { text, code: await p.exited };
}

// Children a killed test leaves behind keep the pipe open, so reading stops with the process.
async function readUntilExit(stream, exited) {
  const reader = stream.getReader(), decoder = new TextDecoder();
  const gone = exited.then(() => Bun.sleep(1000)).then(() => ({ done: true }));
  let text = "";
  for (;;) {
    const { done, value } = await Promise.race([reader.read(), gone]);
    if (done) { reader.cancel().catch(() => {}); return text + decoder.decode(); }
    text += decoder.decode(value, { stream: true });
  }
}

async function cargo(...args) {
  const { text, code } = await capture(["cargo", ...args, "--locked", "--message-format=json-render-diagnostics"]);
  if (code) process.exit(code);
  const built = text.split("\n").filter(l => l.startsWith("{")).map(l => JSON.parse(l)).filter(m => m.reason === "compiler-artifact" && m.executable);
  return (name, test) => {
    const m = built.find(m => m.target.name === name && m.profile.test === test);
    if (!m) throw new Error(`cargo reported no executable for ${name}`);
    return m.executable;
  };
}

async function build(out, bundle) {
  // Library tests spawn both helper programs.
  const src = ["--manifest-path", "src-tauri/Cargo.toml"];
  const bins = {
    exe: (await cargo("test", ...src, "--lib", "--no-run"))("ferryx_lib", true),
    cli: (await cargo("build", ...src, "--bin", "ferryx-cli"))("ferryx-cli", false),
  };
  // The keeper is a Unix program.
  if (process.platform !== "win32") bins.keeper = (await cargo("build", "--manifest-path", "crates/ferryx-ptykeeper/Cargo.toml"))("ferryx-ptykeeper", false);
  mkdirSync(out, { recursive: true });
  // What a run elsewhere is checked against.
  const origin = { commit: await head(), listSha: listHash(await listTests(bins.exe)) };
  writeFileSync(join(out, "bins.json"), JSON.stringify({ ...bins, ...origin }));
  console.log(`fleet: test binary ${bins.exe}`);
  if (!bundle) return;
  // Paths stay relative to the checkout: the binary embeds absolute source paths, so it only
  // runs in a checkout at the same place, which hosted runners of one OS share.
  const libs = [...new Bun.Glob("src-tauri/target/debug/**/*.{so,so.*,dylib,dll}").scanSync(".")].filter(f => !f.includes("/deps/") && !f.includes("/incremental/"));
  const sdk = [...new Bun.Glob("src-tauri/resources/ffmpeg/sdk/{bin,lib}/*.{dylib,dll}").scanSync(".")];
  writeFileSync(join(out, "bundle.txt"), [...Object.values(bins), join(out, "bins.json")].map(f => relative(process.cwd(), resolve(f))).concat("ui/dist", libs, sdk).map(f => f.replaceAll("\\", "/")).join("\n"));
  const packed = await capture(["tar", "-czf", bundle, "-T", join(out, "bundle.txt")]);
  if (packed.code) throw new Error(`tar exited ${packed.code}`);
}

async function run({ from, shards, index, out }) {
  const { exe: bin, cli, keeper, ...built } = JSON.parse(readFileSync(join(from, "bins.json"), "utf8"));
  const commit = await head();
  if (built.commit !== commit) throw new Error(`the binaries were built from ${built.commit ?? "an unrecorded revision"}, not the checked out ${commit}`);
  const env = { ...process.env, "CARGO_BIN_EXE_ferryx-cli": cli, ...(keeper && { FERRYX_PTY_KEEPER_BIN: keeper }) };
  const all = await listTests(bin);
  const listSha = listHash(all);
  if (built.listSha !== listSha) throw new Error(`the binary lists other tests than at build time: ${listSha}, not ${built.listSha}`);
  mkdirSync(out, { recursive: true });
  let bad = false;
  for (const i of index) {
    const tests = shardOf(all, shards, i);
    const r = { index: i, shards, commit, listSha, total: all.length, machine: process.env.FLEET_MACHINE ?? process.platform, tests, passed: 0, ignored: 0, failed: [], complete: true };
    const started = Date.now();
    let log = "";
    for (let names of chunk(tests)) {
      for (;;) {
        const p = Bun.spawn([bin, "--exact", "--test-threads=1", ...names], { cwd: "src-tauri", env, stdout: "pipe", stderr: "pipe", timeout: CHUNK_TIMEOUT_MS, killSignal: "SIGKILL" });
        const [so, se] = await Promise.all([readUntilExit(p.stdout, p.exited), readUntilExit(p.stderr, p.exited)]);
        log += so + se;
        const c = parseRun(so, names.length);
        const culprit = c.complete ? undefined : lastStarted(so, names);
        if (!culprit) {
          r.passed += c.passed; r.ignored += c.ignored; r.failed.push(...c.failed); r.complete &&= c.complete;
          break;
        }
        // The process never reported, so nothing it ran counts: fail the culprit, run the rest again.
        console.log(`fleet: ${p.signalCode === "SIGKILL" ? "STUCK" : "CRASHED"} ${culprit}`);
        r.failed.push(culprit);
        names = names.filter(n => n !== culprit);
        if (!names.length) break;
      }
    }
    r.seconds = (Date.now() - started) / 1000;
    writeFileSync(join(out, `shard-${i}.log`), log);
    writeFileSync(join(out, `shard-${i}.json`), JSON.stringify(r));
    console.log(`fleet: shard ${i}/${shards} ${tests.length} tests, ${r.passed} passed, ${r.failed.length} failed, complete=${r.complete}, ${r.seconds}s`);
    for (const f of r.failed) console.log(`fleet: FAILED ${f}`);
    if (!r.complete) console.log(log.slice(-3000));
    bad ||= !r.complete || r.failed.length > 0;
  }
  return bad ? 1 : 0;
}

if (import.meta.main) {
  const [mode, ...rest] = process.argv.slice(2);
  const opt = {}, dirs = [];
  for (let i = 0; i < rest.length; i++) rest[i].startsWith("--") ? (opt[rest[i].slice(2)] = rest[++i]) : dirs.push(rest[i]);
  const shards = Number(opt.shards);
  if (mode === "build" && opt.out) await build(opt.out, opt.bundle);
  else if (mode === "run" && opt.from && opt.out && shards > 0 && opt.index) {
    const index = opt.index.split(",").map(Number);
    if (index.some(i => !Number.isInteger(i) || i < 0 || i >= shards)) throw new Error(`--index outside 0..${shards - 1}`);
    process.exit(await run({ from: opt.from, shards, index, out: opt.out }));
  } else if (mode === "merge" && shards > 0 && dirs.length) {
    const files = dirs.flatMap(d => readdirSync(d, { recursive: true }).filter(f => /shard-\d+\.json$/.test(f)).map(f => join(d, f)));
    const v = merge(files.map(f => JSON.parse(readFileSync(f, "utf8"))), shards);
    for (const p of v.problems) console.log(`fleet: ${p}`);
    console.log(`fleet: ${v.total} tests, ${v.passed} passed, ${v.failed.length} failed, ${v.ignored} ignored over ${shards} shards: ${v.problems.length ? "FAIL" : "PASS"}`);
    process.exit(v.problems.length ? 1 : 0);
  } else {
    console.error("usage: shard.mjs build --out DIR [--bundle FILE] | run --from DIR --shards N --index A,B --out DIR | merge --shards N DIR...");
    process.exit(2);
  }
}
