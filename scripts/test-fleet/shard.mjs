#!/usr/bin/env bun
// Splits the src-tauri library tests over machines without compiling per shard.
//   build --out DIR [--bundle FILE] [--target aarch64-apple-darwin]
//                                          compile once, write DIR/bins.json (binaries, revision, test list hash);
//                                          FILE packs what a machine needs to run it
//   run --from DIR --shards N --index A,B --out DIR
//                                          run those shards of the build in DIR, one DIR/shard-<i>.json each
//   merge --shards N DIR...                one verdict; fails on a missing, doubled or failed test
//   integration --index I --of N [--from DIR]
//                                          compile (or take from the build in DIR) and run slice I of src-tauri's integration test
//                                          targets (from cargo metadata), each with the features it
//                                          requires, and print one FLEET_RESULT line
// Every machine derives the same split from the sorted `--list` output, so nothing but the
// shard number has to be agreed on. merge proves it: all shards must report the same list hash.
import { testEnv } from '../lib/test-env.mjs';
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { availableParallelism, cpus, tmpdir, totalmem } from "node:os";
import { basename, isAbsolute, join, relative, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { metadata, packageOf } from "../lib/crate-features.mjs";

function parseConcurrency(raw, fallback) {
  if (raw !== undefined && raw !== null && /^\d+$/.test(String(raw))) {
    const n = Number(raw);
    if (Number.isSafeInteger(n) && n >= 1) return n;
  }
  return Math.max(1, fallback);
}

const hostCpus = () => (typeof availableParallelism === "function" ? availableParallelism() : cpus().length);

export async function runPool(items, concurrency, fn) {
  const limit = Math.max(1, Math.min(items.length || 1, concurrency));
  const out = new Array(items.length);
  let next = 0;
  await Promise.all(Array.from({ length: limit }, async () => {
    for (;;) {
      const idx = next++;
      if (idx >= items.length) return;
      out[idx] = await fn(items[idx], idx);
    }
  }));
  return out;
}

// Each concurrent worker process gets its own TMPDIR, GIT_CEILING_DIRECTORIES, and
// FERRYX_RUNTIME_DIR so parallel shards/targets never collide on sockets or temp repos.
// The folder name stays short and carries no target name: tests bind Unix sockets several levels
// below it, and a socket path holds at most 107 bytes on Linux and 103 on macOS.
export async function withIsolatedTemp(baseEnv, fn) {
  const root = mkdtempSync(join(baseEnv.TMPDIR || tmpdir(), "fx-"));
  const runtimeDir = join(root, "rt");
  mkdirSync(runtimeDir, { recursive: true });
  try {
    return await fn({
      ...baseEnv,
      TMPDIR: root,
      TEMP: root,
      TMP: root,
      GIT_CEILING_DIRECTORIES: root,
      FERRYX_RUNTIME_DIR: runtimeDir,
    });
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

// The exclusions scripts/ci-native-tests.sh applies: a real GPU and the omo CLI.
const SKIP = ["native_terminal::renderer::", "terminal::tests::test_spawn_startup_command_omo"];
// Windows caps a command line at 32,767 characters.
const MAX_ARGS = 24_000;
// A process in which no new test starts for this long is stuck. A whole library shard takes one to
// three minutes; an integration target may take longer in total than this, one test at a time.
const CHUNK_TIMEOUT_MS = 600_000;
// Tests that take at least this long are named in the result, to keep the slices even.
const SLOW_SECONDS = 5;
// Integration targets that spawn `ferryx-relay` from the split `crates/ferryx-relay` crate.
export const RELAY_BIN_TARGETS = new Set(["relay_two_node", "relay_node_processes", "relay_mixed_versions", "relay_resume_matrix"]);
// Integration targets that spawn `ferryx-ptykeeper` from `crates/ferryx-ptykeeper`.
export const KEEPER_BIN_TARGETS = new Set(["daemon_crash_supervisor_real_keeper_acceptance", "keeper_adopt_real_launchd"]);

const listed = text => text.split(/\r?\n/).filter(l => l.endsWith(": test")).map(l => l.slice(0, -": test".length));

export function parseList(text) {
  return listed(text).filter(n => !SKIP.some(s => n.includes(s))).sort();
}

// Every integration test target of src-tauri, with the features it needs on top of the default ones.
export function integrationTargets(meta, manifest) {
  const { pkg, features } = packageOf(meta, "src-tauri/Cargo.toml");
  return pkg.targets.filter(t => t.kind.includes("test")).map(t => ({
    name: t.name,
    features: (t["required-features"] ?? []).filter(f => !features.includes(f)),
    source: t.src_path,
    harness: manifest.test?.find(x => x.name === t.name)?.harness !== false,
  })).sort((a, b) => (a.name < b.name ? -1 : 1));
}

// The same targets by name, from the revision's file list, manifest, and optional
// consolidated `src-tauri/tests/integration.rs`, without cargo.
export function testTargets(files, manifestText, integrationRsText = "") {
  const parsed = Bun.TOML.parse(manifestText);
  const declared = (parsed.test ?? []).map(t => t.name).filter(n => n !== "integration");
  const consolidated = [...integrationRsText.matchAll(/^(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)\s*;/gm)]
    .map(m => m[1])
    .filter(n => n !== "support" && n !== "helpers");
  if (consolidated.length || parsed.package?.autotests === false) {
    return [...new Set([...consolidated, ...declared])].sort();
  }
  const found = files.map(f => f.match(/^src-tauri\/tests\/([^/]+)(?:\.rs|\/main\.rs)$/)?.[1]).filter(Boolean);
  return [...new Set([...found, ...declared])].sort();
}

// Off Linux only the targets that compile something this OS alone has are run: their source gates an
// item on it, outside not() and any(). The rest is the Linux run's, which lists them all.
export function osOnly(source, platform) {
  const gate = { darwin: 'target_os = "macos"', win32: "\\bwindows\\b" }[platform];
  return !gate || new RegExp(`#!?\\[cfg(_attr)?\\((?![^\\]]*\\b(not|any)\\()[^\\]]*${gate}`).test(source);
}

// Extracts the contiguous `#[...]` attribute blocks (including multi-line attributes) immediately
// preceding top-level `mod <name>;` in `src-tauri/tests/integration.rs`, so module-level
// `#[cfg(windows)]` / `#[cfg(target_os = "macos")]` / `#[cfg(unix)]` gates on consolidated suites
// are honoured without matching indented declarations inside `mod support { ... }`.
export function integrationModuleAttrs(integrationRsText, name) {
  if (!integrationRsText) return "";
  const lines = integrationRsText.split(/\r?\n/);
  const escaped = name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const modRe = new RegExp(`^(?:pub(?:\\([^)]*\\))?\\s+)?mod\\s+${escaped}\\s*;`);
  const idx = lines.findIndex(l => modRe.test(l));
  if (idx <= 0) return "";
  const attrs = [];
  let bracketDepth = 0;
  for (let i = idx - 1; i >= 0; i--) {
    const trimmed = lines[i].trim();
    if (bracketDepth === 0) {
      if (trimmed === "" || trimmed.startsWith("//")) continue;
      if (!trimmed.endsWith("]")) break;
    }
    attrs.unshift(trimmed);
    for (const ch of trimmed) {
      if (ch === "]") bracketDepth++;
      else if (ch === "[") bracketDepth--;
    }
    if (bracketDepth === 0 && !trimmed.startsWith("#[")) {
      // Not a valid attribute line; stop and drop it.
      attrs.shift();
      break;
    }
    if (bracketDepth < 0) {
      attrs.length = 0;
      break;
    }
  }
  return attrs.join("\n");
}

function moduleAttrsExcludeOs(attrs, platform) {
  if (!attrs) return false;
  const flat = attrs.replace(/\s+/g, " ");
  const hasPos = (re) => new RegExp(`#\\[cfg\\((?![^\\]]*\\b(not|any)\\()[^\\]]*${re}`).test(flat);
  if (platform === "win32") {
    return hasPos('(?:\\bunix\\b|target_os\\s*=\\s*"(?:macos|linux)")');
  }
  if (platform === "darwin") {
    return hasPos('(?:\\bwindows\\b|target_os\\s*=\\s*"(?:windows|linux)")');
  }
  if (platform === "linux") {
    return hasPos('(?:\\bwindows\\b|target_os\\s*=\\s*"(?:windows|macos)")');
  }
  return false;
}

export function suiteMatchesOs(name, integrationRsText, readSource, platform) {
  const attrs = integrationModuleAttrs(integrationRsText, name);
  if (attrs) {
    if (moduleAttrsExcludeOs(attrs, platform)) return false;
    if (osOnly(attrs, platform)) return true;
  }
  const src = readSource(name);
  return src !== null ? osOnly(src, platform) : true;
}

export function shardOf(tests, shards, index) {
  return tests.filter((_, i) => i % shards === index);
}

// Suites too slow for one machine, and the number of parts their tests are dealt into.
const SUITE_PARTS = { relay_two_node: 13 };
// Measured seconds of the integration units on a hosted Linux runner; one that is not here takes a few.
export const UNIT_SECONDS = {
  "relay_two_node/0": 38, "relay_two_node/1": 30, "relay_two_node/2": 22, "relay_two_node/3": 49,
  "relay_two_node/4": 52, "relay_two_node/5": 16, "relay_two_node/6": 26, "relay_two_node/7": 3,
  "relay_two_node/8": 38, "relay_two_node/9": 42, "relay_two_node/10": 30, "relay_two_node/11": 14,
  "relay_two_node/12": 27,
  daemon_crash_supervisor_real_keeper_acceptance: 51, native_terminal_renderer_contract: 12, daemon_crash_supervisor_acceptance: 45,
  daemon_handover_transfer_contract: 30, ssh_tunnel_daemon: 22, daemon_handover_contract: 12, daemon_persistence_contract: 8, native_terminal_placeholder_images: 7,
};

export const suiteOf = unit => unit.split("/")[0];

export function unitsOf(suites) {
  return suites.flatMap(s => (SUITE_PARTS[s] ? Array.from({ length: SUITE_PARTS[s] }, (_, i) => `${s}/${i}`) : [s]));
}

// The tests of a unit, out of all the tests of its suite.
export function unitTests(unit, names) {
  const [suite, part] = unit.split("/");
  return part === undefined ? names : shardOf(names, SUITE_PARTS[suite], Number(part));
}

// Longest first, each to the slice with the least work so far. Every machine computes the same slices.
export function balance(units, slices, index, seconds = UNIT_SECONDS) {
  const cost = u => seconds[u] ?? seconds[suiteOf(u)] ?? 3;
  const load = Array(slices).fill(0), mine = [];
  for (const u of units.toSorted((a, b) => cost(b) - cost(a) || (a < b ? -1 : 1))) {
    const to = load.indexOf(Math.min(...load));
    load[to] += cost(u);
    if (to === index) mine.push(u);
  }
  return mine;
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

// excused(test, result): a failure that is not a problem of this run.
export function merge(results, shards, excused = () => false) {
  const problems = [];
  const seen = new Map();
  for (const r of results) {
    if (r.shards !== shards) problems.push(`shard ${r.index} was split into ${r.shards}, not ${shards}`);
    if (seen.has(r.index)) problems.push(`shard ${r.index} was reported twice`);
    seen.set(r.index, r);
    if (!r.complete) problems.push(`shard ${r.index} on ${r.machine} did not finish every test`);
    for (const f of r.failed) if (!excused(f, r)) problems.push(`FAILED ${f} (shard ${r.index} on ${r.machine})`);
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
async function readUntilExit(stream, exited, onText = () => {}) {
  const reader = stream.getReader(), decoder = new TextDecoder();
  const gone = exited.then(() => Bun.sleep(1000)).then(() => ({ done: true }));
  let text = "";
  for (;;) {
    const { done, value } = await Promise.race([reader.read(), gone]);
    if (done) { reader.cancel().catch(() => {}); return text + decoder.decode(); }
    text += decoder.decode(value, { stream: true });
    onText(text);
  }
}

async function cargo(...args) {
  const { text, code } = await capture(["cargo", ...args, "--locked", "--message-format=json-render-diagnostics"]);
  if (code) process.exit(code);
  return programs(text.split("\n").filter(l => l.startsWith("{")).map(l => JSON.parse(l)).filter(m => m.reason === "compiler-artifact" && m.executable));
}

// Finds an executable among cargo's compiler-artifact messages.
export function programs(built) {
  const exe = (name, kind) => {
    // A library's kind is its crate types, and ferryx_lib is built as rlib only.
    const m = built.find(m => m.target.name === name && m.target.kind.some(k => k === kind || (kind === "lib" && k === "rlib")));
    if (!m) throw new Error(`cargo reported no executable for ${name}`);
    return m.executable;
  };
  exe.built = built;
  return exe;
}

export function inside(path) {
  const to = relative(process.cwd(), resolve(path));
  return !to.startsWith("..") && !isAbsolute(to);
}

// What `cargo test` would set for a test binary and running it directly does not.
export const cargoStack = () => ({ RUST_MIN_STACK: Bun.TOML.parse(readFileSync(".cargo/config.toml", "utf8")).env.RUST_MIN_STACK });

// triple: a cross build for macOS. Its binaries cannot run here, so no test list is recorded, and it
// also holds the integration targets, which a macOS machine would otherwise compile itself.
async function build(out, bundle, triple) {
  const cross = triple ? ["--target", triple] : [];
  // Library tests spawn both helper programs.
  const src = ["--manifest-path", "src-tauri/Cargo.toml", ...cross];
  const targets = triple ? integrationTargets(metadata(), Bun.TOML.parse(readFileSync("src-tauri/Cargo.toml", "utf8")))
    .filter(t => t.name === "integration" || osOnly(readFileSync(t.source, "utf8"), "darwin")) : [];
  const features = [...new Set(targets.flatMap(t => t.features))];
  if (features.length) throw new Error(`a prebuilt integration target cannot need features: ${features.join(",")}`);
  const tests = await cargo("test", ...src, "--lib", "--no-run", ...targets.flatMap(t => ["--test", t.name]));
  const bins = {
    exe: tests("ferryx_lib", "lib"),
    // Integration targets bring the package's programs along; a build of its own would compile most
    // dependencies again, with the features they have without dev-dependencies.
    cli: (triple ? tests : await cargo("build", ...src, "--bin", "ferryx-cli"))("ferryx-cli", "bin"),
  };
  // The keeper is a Unix program.
  if (process.platform !== "win32") bins.keeper = (await cargo("build", "--manifest-path", "crates/ferryx-ptykeeper/Cargo.toml", ...cross))("ferryx-ptykeeper", "bin");
  let integration;
  if (triple) {
    const relay = await cargo("build", "--manifest-path", "crates/ferryx-relay/Cargo.toml", "--bin", "ferryx-relay", ...cross);
    const keeper = { target: { name: "ferryx-ptykeeper", kind: ["bin"] }, profile: { test: false }, executable: bins.keeper };
    integration = { targets, built: [...tests.built, ...relay.built, keeper].map(({ target: { name, kind }, profile: { test }, executable }) => ({ target: { name, kind }, profile: { test }, executable })) };
  }
  mkdirSync(out, { recursive: true });
  const target = resolve(process.env.CARGO_TARGET_DIR ?? (existsSync("Cargo.toml") ? "target" : "src-tauri/target"));
  let libs = [...new Bun.Glob("debug/**/*.{so,so.*,dylib,dll}").scanSync({ cwd: join(target, triple ?? ""), absolute: true })].filter(f => !/[\\/](deps|incremental)[\\/]/.test(f));
  // The recipe moves the Windows target to a short path outside the checkout, and tar strips the
  // `..` of such a path, so what the shards need is copied into the checkout first.
  if (!inside(target)) {
    mkdirSync(join(out, "bin"), { recursive: true });
    const copy = f => {
      const to = resolve(out, "bin", basename(f));
      copyFileSync(f, to);
      return to;
    };
    for (const name of Object.keys(bins)) bins[name] = copy(bins[name]);
    libs = libs.map(copy);
  }
  // What a run elsewhere is checked against. `checkout` allows box.sh to symlink container paths.
  const origin = { commit: await head(), listSha: triple ? undefined : listHash(await listTests(bins.exe)), env: cargoStack(), checkout: process.cwd() };
  writeFileSync(join(out, "bins.json"), JSON.stringify({ ...bins, ...origin, integration }));
  console.log(`fleet: test binary ${bins.exe}`);
  if (!bundle) return;
  // Paths stay relative to the checkout: the binary embeds absolute source paths, so it only
  // runs in a checkout at the same place, which hosted runners of one OS share.
  // Symlinks too: a binary loads libavcodec.63.dylib, which is a link to the versioned file.
  const sdk = [...new Bun.Glob("src-tauri/resources/ffmpeg/sdk/{bin,lib}/*.{dylib,dll}").scanSync({ onlyFiles: false })];
  writeFileSync(join(out, "bundle.txt"), [...new Set([...Object.values(bins), ...(integration?.built ?? []).map(m => m.executable)]), join(out, "bins.json")].map(f => relative(process.cwd(), resolve(f))).concat("ui/dist", libs.map(f => relative(process.cwd(), f)), sdk).map(f => f.replaceAll("\\", "/")).join("\n"));
  const packed = await capture(["tar", "-czf", bundle, "-T", join(out, "bundle.txt")]);
  if (packed.code) throw new Error(`tar exited ${packed.code}`);
}

// Runs the named tests of one libtest binary; a test that hangs or kills the process is failed by name.
export async function runNames(bin, tests, env, limit = CHUNK_TIMEOUT_MS) {
  const r = { passed: 0, ignored: 0, failed: [], complete: true, log: "", slow: [] };
  for (let names of chunk(tests)) {
    for (;;) {
      const p = Bun.spawn([bin, "--exact", "--test-threads=1", ...names], { cwd: "src-tauri", env, stdout: "pipe", stderr: "pipe" });
      // The limit starts again each time libtest announces the next test.
      let stuck = setTimeout(() => p.kill("SIGKILL"), limit), running, since, scanned = 0;
      const ended = () => {
        const seconds = Math.round((Date.now() - since) / 1000);
        if (running && seconds >= SLOW_SECONDS) r.slow.push({ name: running, seconds });
      };
      const progress = text => {
        const started = lastStarted(text.slice(text.lastIndexOf("\n", scanned) + 1), names);
        scanned = text.length;
        if (!started || started === running) return;
        ended();
        running = started;
        since = Date.now();
        clearTimeout(stuck);
        stuck = setTimeout(() => p.kill("SIGKILL"), limit);
      };
      const [so, se] = await Promise.all([readUntilExit(p.stdout, p.exited, progress), readUntilExit(p.stderr, p.exited)]);
      // The pipes can close before the process is reaped, and only then is its status known.
      await p.exited;
      ended();
      clearTimeout(stuck);
      r.log += so + se;
      const c = parseRun(so, names.length);
      const culprit = c.complete ? undefined : lastStarted(so, names);
      if (!culprit) {
        r.passed += c.passed; r.ignored += c.ignored; r.failed.push(...c.failed);
        // A process can print its summary and still die, in a destructor or an exit handler.
        const clean = c.complete && (c.failed.length > 0 || p.exitCode === 0);
        if (!clean && !c.failed.length) {
          const line = `fleet: ${basename(bin)} exited with ${p.signalCode ?? p.exitCode} without reporting a failed test`;
          console.log(line);
          r.log += `${line}\n`;
        }
        r.complete &&= clean;
        break;
      }
      // The process never reported, so nothing it ran counts: fail the culprit, run the rest again.
      console.log(`fleet: ${p.signalCode === "SIGKILL" ? "STUCK" : "CRASHED"} ${culprit}`);
      r.failed.push(culprit);
      names = names.filter(n => n !== culprit);
      if (!names.length) break;
    }
  }
  return r;
}

// One compile per machine and feature set, of this slice's targets only. When src-tauri
// consolidates its 95 integration suites into `tests/integration.rs`, this compiles ONE
// `integration` binary (instead of 95) and shards the suites across `--index I --of N`,
// preserving exact per-suite accounting in FLEET_RESULT.
async function integration({ index, of, from, concurrency }) {
  const manifest = Bun.TOML.parse(readFileSync("src-tauri/Cargo.toml", "utf8"));
  const prebuilt = from && JSON.parse(readFileSync(join(from, "bins.json"), "utf8"));
  if (prebuilt && prebuilt.commit !== (await head())) throw new Error(`the binaries were built from ${prebuilt.commit}, not the checked out revision`);
  if (prebuilt && !prebuilt.integration) throw new Error(`${from} holds no integration targets`);
  const compile = prebuilt ? async () => programs(prebuilt.integration.built) : cargo;
  const cargoTargets = prebuilt ? prebuilt.integration.targets : integrationTargets(metadata(), manifest);
  const consolidated = cargoTargets.find(t => t.name === "integration");
  const standalone = cargoTargets.filter(t => t.name !== "integration");

  if (consolidated) {
    const intSrc = readFileSync(consolidated.source, "utf8");
    const suiteNames = testTargets([], readFileSync("src-tauri/Cargo.toml", "utf8"), intSrc);
    const standaloneByName = new Map(standalone.map(t => [t.name, t]));
    const readSuiteSource = name => {
      const st = standaloneByName.get(name);
      const candidates = st
        ? [st.source]
        : [join("src-tauri/tests", `${name}.rs`), join("src-tauri/tests", name, "mod.rs")];
      const found = candidates.find(p => existsSync(p));
      return found ? readFileSync(found, "utf8") : null;
    };
    const allSuites = suiteNames
      .filter(name => suiteMatchesOs(name, intSrc, readSuiteSource, process.platform))
      .sort();
    const units = unitsOf(allSuites);
    const mine = balance(units, of, index);
    const jobs = totalmem() < 12 * 2 ** 30 ? ["--jobs", "2"] : [];
    const r = { kind: "integration", index, shards: of, commit: await head(), listSha: listHash(units), total: units.length, machine: process.env.FLEET_MACHINE ?? process.platform, tests: mine, ran: [], names: [], listed: 0, passed: 0, ignored: 0, failed: [], skipped: [], slow: [], unitSeconds: {}, complete: true };
    const started = Date.now();
    const mineStandalone = mine.map(n => standaloneByName.get(n)).filter(Boolean);
    const mineConsolidated = mine.filter(n => !standaloneByName.has(n));
    const consolidatedFeatures = consolidated.features.join(",");
    const featureGroups = new Set([
      ...(mineConsolidated.length ? [consolidatedFeatures] : []),
      ...mineStandalone.map(t => t.features.join(",")),
    ]);
    let keeperBin, relayBin;
    const helpers = {
      keeper: async () => (keeperBin ??= (await compile("build", "--manifest-path", "crates/ferryx-ptykeeper/Cargo.toml"))("ferryx-ptykeeper", "bin")),
      relay: async () => (relayBin ??= (await compile("build", "--manifest-path", "crates/ferryx-relay/Cargo.toml", "--bin", "ferryx-relay"))("ferryx-relay", "bin")),
    };

    // Compile consolidated `integration` + matching-feature standalone targets (+ standalone POC
    // example when native_terminal_renderer_contract is in this slice) in ONE cargo pass per feature set.
    for (const features of featureGroups) {
      const includeConsolidated = mineConsolidated.length > 0 && features === consolidatedFeatures;
      const group = mineStandalone.filter(t => t.features.join(",") === features);
      const includePocExample = !prebuilt && includeConsolidated && mineConsolidated.some(u => suiteOf(u) === "native_terminal_renderer_contract");
      const testFlags = [
        ...(includeConsolidated ? ["--test", "integration"] : []),
        ...group.flatMap(t => ["--test", t.name]),
      ];
      const exe = await compile("test", "--manifest-path", "src-tauri/Cargo.toml", "--no-run", ...jobs, ...(features ? ["--features", features] : []), ...testFlags);
      const pocBin = includePocExample
        ? (await compile("build", "--manifest-path", "src-tauri/Cargo.toml", ...jobs, ...(features ? ["--features", features] : []), "--example", "native_terminal_renderer_poc"))("native_terminal_renderer_poc", "example")
        : undefined;
      if (includeConsolidated) await runConsolidatedSuites(r, mineConsolidated, exe, concurrency, helpers, pocBin);
      if (group.length) await runTargets(r, group, exe, concurrency, helpers);
    }
    r.seconds = (Date.now() - started) / 1000;
    for (const f of r.failed) console.log(`fleet: FAILED ${f}`);
    for (const s of r.skipped) console.log(`fleet: SKIPPED ${s.name}: ${s.reason}`);
    for (const s of r.slow.toSorted((a, b) => b.seconds - a.seconds)) console.log(`fleet: SLOW ${s.seconds}s ${s.name}`);
    console.log(`FLEET_RESULT ${gzipSync(JSON.stringify(r)).toString("base64")}`);
    return !r.complete || r.failed.length ? 1 : 0;
  }

  const all = cargoTargets.filter(t => osOnly(readFileSync(t.source, "utf8"), process.platform));
  const mine = shardOf(all, of, index);
  const jobs = totalmem() < 12 * 2 ** 30 ? ["--jobs", "2"] : [];
  const r = { kind: "integration", index, shards: of, commit: await head(), listSha: listHash(all.map(t => t.name)), total: all.length, machine: process.env.FLEET_MACHINE ?? process.platform, tests: mine.map(t => t.name), ran: [], names: [], listed: 0, passed: 0, ignored: 0, failed: [], skipped: [], complete: true };
  const started = Date.now();
  let keeperBin, relayBin;
  const helpers = {
    keeper: async () => (keeperBin ??= (await compile("build", "--manifest-path", "crates/ferryx-ptykeeper/Cargo.toml"))("ferryx-ptykeeper", "bin")),
    relay: async () => (relayBin ??= (await compile("build", "--manifest-path", "crates/ferryx-relay/Cargo.toml", "--bin", "ferryx-relay"))("ferryx-relay", "bin")),
  };
  // A build overwrites the programs of the one before it, so each feature set runs before the next.
  for (const features of new Set(mine.map(t => t.features.join(",")))) {
    const group = mine.filter(t => t.features.join(",") === features);
    const exe = await compile("test", "--manifest-path", "src-tauri/Cargo.toml", "--no-run", ...jobs, ...(features ? ["--features", features] : []), ...group.flatMap(t => ["--test", t.name]));
    await runTargets(r, group, exe, concurrency, helpers);
  }
  r.seconds = (Date.now() - started) / 1000;
  for (const f of r.failed) console.log(`fleet: FAILED ${f}`);
  for (const s of r.skipped) console.log(`fleet: SKIPPED ${s.name}: ${s.reason}`);
  console.log(`FLEET_RESULT ${gzipSync(JSON.stringify(r)).toString("base64")}`);
  return !r.complete || r.failed.length ? 1 : 0;
}

async function runConsolidatedSuites(r, units, exe, concurrency, helpers, pocBin) {
  const env = { ...cargoStack(), ...testEnv(), CARGO_MANIFEST_DIR: resolve("src-tauri") };
  for (const m of exe.built.filter(m => m.target.kind.includes("bin") && !m.profile.test)) env[`CARGO_BIN_EXE_${m.target.name}`] = m.executable;
  if (pocBin) env.FERRYX_NATIVE_TERMINAL_POC_BIN = pocBin;
  if (process.platform === "darwin" && !env.A12_PROVIDER_FIXTURE_SHELL) {
    const shell = "/opt/homebrew/bin/bash";
    if (!existsSync(shell) && process.env.GITHUB_ACTIONS) await capture(["brew", "install", "bash"]);
    env.A12_PROVIDER_FIXTURE_SHELL = shell;
  }
  if (process.platform !== "win32" && units.some(u => KEEPER_BIN_TARGETS.has(suiteOf(u)))) {
    env.FERRYX_PTY_KEEPER_BIN = await helpers.keeper();
  }
  if (units.some(u => RELAY_BIN_TARGETS.has(suiteOf(u)))) {
    env.FERRYX_RELAY_BIN = await helpers.relay();
  }
  const bin = exe("integration", "test");
  const list = await capture([bin, "--list", "--format", "terse"], { cwd: "src-tauri", env });
  const bySuite = Map.groupBy(listed(list.text).sort(), n => n.split("::")[0]);

  const defaultWorkers = process.env.GITHUB_ACTIONS ? 2 : Math.min(hostCpus(), 4);
  const workers = Math.max(1, Math.min(units.length || 1, parseConcurrency(concurrency ?? process.env.FLEET_TEST_CONCURRENCY, defaultWorkers)));

  const runOne = async unit => {
    const suite = suiteOf(unit);
    if (suite === "relay_mixed_versions" && !env.FERRYX_BASE_BIN_DIR) {
      return { skipped: [{ name: suite, reason: "needs the programs of an earlier revision (FERRYX_BASE_BIN_DIR)" }], names: [], listed: 0, passed: 0, ignored: 0, failed: [], complete: true, ran: false, log: "" };
    }
    const raw = unitTests(unit, bySuite.get(suite) ?? []);
    const names = parseList(raw.map(n => `${n}: test`).join("\n"));
    const skipped = raw.filter(n => !names.includes(n)).map(n => ({ name: n, reason: "needs a real GPU or the omo CLI" }));
    if (!names.length) {
      return { skipped, names: [], listed: 0, passed: 0, ignored: 0, failed: [], complete: list.code === 0, ran: false, log: "" };
    }
    const execWith = async targetEnv => {
      const started = Date.now();
      const done = await runNames(bin, names, targetEnv);
      done.complete &&= list.code === 0;
      for (const m of done.log.matchAll(/^test (\S+)(?: - should panic)? \.\.\. ignored(?:, (.*))?$/gm)) {
        skipped.push({ name: m[1], reason: m[2] ?? "#[ignore]" });
      }
      return {
        seconds: Math.round((Date.now() - started) / 1000),
        slow: done.slow,
        skipped,
        names,
        listed: names.length,
        passed: done.passed,
        ignored: done.ignored,
        failed: done.failed,
        complete: done.complete,
        ran: done.passed + done.failed.length > 0,
        log: done.log,
      };
    };
    return workers > 1 ? withIsolatedTemp(env, execWith) : execWith(env);
  };

  const outcomes = await runPool(units, workers, runOne);
  for (let idx = 0; idx < units.length; idx++) {
    const unit = units[idx], o = outcomes[idx];
    r.skipped.push(...o.skipped);
    r.slow.push(...(o.slow ?? []));
    if (o.seconds) r.unitSeconds[unit] = o.seconds;
    r.listed += o.listed;
    r.names.push(...o.names);
    r.passed += o.passed;
    r.ignored += o.ignored;
    r.failed.push(...o.failed);
    if (!o.complete) console.log(o.log.slice(-3000));
    else for (const f of o.failed) console.log(o.log.split(`---- ${f} stdout ----`)[1]?.slice(0, 1500) ?? o.log.slice(-1500));
    r.complete &&= o.complete;
    if (o.ran) r.ran.push(suiteOf(unit));
  }
}

async function runTargets(r, targets, exe, concurrency, helpers) {
  const env = { ...cargoStack(), ...testEnv(), CARGO_MANIFEST_DIR: resolve("src-tauri") };
  for (const m of exe.built.filter(m => m.target.kind.includes("bin") && !m.profile.test)) env[`CARGO_BIN_EXE_${m.target.name}`] = m.executable;
  // ps hides the environment of protected system programs, so the macOS provider fixture needs a
  // user-installed shell (docs/evidence/paired-daemon/A12-session-metadata.md).
  if (process.platform === "darwin" && !env.A12_PROVIDER_FIXTURE_SHELL) {
    const shell = "/opt/homebrew/bin/bash";
    // Hosted images ship only the system bash. A machine of ours is never installed into.
    if (!existsSync(shell) && process.env.GITHUB_ACTIONS) await capture(["brew", "install", "bash"]);
    env.A12_PROVIDER_FIXTURE_SHELL = shell;
  }
  if (process.platform !== "win32" && targets.some(t => KEEPER_BIN_TARGETS.has(t.name))) {
    env.FERRYX_PTY_KEEPER_BIN = await helpers.keeper();
  }
  if (targets.some(t => RELAY_BIN_TARGETS.has(t.name))) {
    env.FERRYX_RELAY_BIN = await helpers.relay();
  }
  const defaultWorkers = process.env.GITHUB_ACTIONS ? 2 : Math.min(hostCpus(), 4);
  const workers = Math.max(1, Math.min(targets.length || 1, parseConcurrency(concurrency ?? process.env.FLEET_TEST_CONCURRENCY, defaultWorkers)));

  const runOne = async t => {
    if (t.name === "relay_mixed_versions" && !env.FERRYX_BASE_BIN_DIR) {
      return { skipped: [{ name: t.name, reason: "needs the programs of an earlier revision (FERRYX_BASE_BIN_DIR)" }], names: [], listed: 0, passed: 0, ignored: 0, failed: [], complete: true, ran: false, log: "" };
    }
    const bin = exe(t.name, "test");
    const execWith = async targetEnv => {
      const skipped = [];
      const namesOut = [];
      let listedCount = 0;
      let done;
      if (t.harness) {
        const list = await capture([bin, "--list", "--format", "terse"], { cwd: "src-tauri", env: targetEnv });
        const names = parseList(list.text);
        for (const n of listed(list.text).filter(n => !names.includes(n))) skipped.push({ name: `${t.name}::${n}`, reason: "needs a real GPU or the omo CLI" });
        listedCount = names.length;
        namesOut.push(...names.map(n => `${t.name}::${n}`));
        done = await runNames(bin, names, targetEnv);
        done.complete &&= list.code === 0;
        for (const m of done.log.matchAll(/^test (\S+)(?: - should panic)? \.\.\. ignored(?:, (.*))?$/gm)) skipped.push({ name: `${t.name}::${m[1]}`, reason: m[2] ?? "#[ignore]" });
      } else {
        // Its own main: the whole program is one test.
        const p = Bun.spawn([bin], { cwd: "src-tauri", env: targetEnv, stdout: workers > 1 ? "pipe" : "inherit", stderr: workers > 1 ? "pipe" : "inherit", timeout: CHUNK_TIMEOUT_MS, killSignal: "SIGKILL" });
        const [so, se] = workers > 1 ? await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]) : ["", ""];
        const ok = (await p.exited) === 0;
        listedCount = 1;
        namesOut.push(`${t.name}::main`);
        done = { passed: ok ? 1 : 0, ignored: 0, failed: ok ? [] : ["main"], complete: true, log: so + se };
      }
      return {
        skipped,
        names: namesOut,
        listed: listedCount,
        passed: done.passed,
        ignored: done.ignored,
        failed: done.failed.map(f => `${t.name}::${f}`),
        rawFailed: done.failed,
        complete: done.complete,
        ran: done.passed + done.failed.length > 0,
        log: done.log,
      };
    };
    return workers > 1 ? withIsolatedTemp(env, execWith) : execWith(env);
  };

  const outcomes = await runPool(targets, workers, runOne);
  for (let idx = 0; idx < targets.length; idx++) {
    const t = targets[idx], o = outcomes[idx];
    r.skipped.push(...o.skipped);
    r.listed += o.listed;
    r.names.push(...o.names);
    r.passed += o.passed;
    r.ignored += o.ignored;
    r.failed.push(...o.failed);
    if (!o.complete) console.log(o.log.slice(-3000));
    else for (const f of o.rawFailed ?? []) console.log(o.log.split(`---- ${f} stdout ----`)[1]?.slice(0, 1500) ?? o.log.slice(-1500));
    r.complete &&= o.complete;
    if (o.ran) r.ran.push(t.name);
  }
}

async function run({ from, shards, index, out, concurrency }) {
  const { exe: bin, cli, keeper, ...built } = JSON.parse(readFileSync(join(from, "bins.json"), "utf8"));
  const commit = await head();
  if (built.commit !== commit) throw new Error(`the binaries were built from ${built.commit ?? "an unrecorded revision"}, not the checked out ${commit}`);
  const env = { ...built.env, ...testEnv(), "CARGO_BIN_EXE_ferryx-cli": cli, ...(keeper && { FERRYX_PTY_KEEPER_BIN: keeper }) };
  const all = await listTests(bin);
  const listSha = listHash(all);
  if (built.listSha && built.listSha !== listSha) throw new Error(`the binary lists other tests than at build time: ${listSha}, not ${built.listSha}`);
  mkdirSync(out, { recursive: true });
  const workers = Math.max(1, Math.min(index.length, parseConcurrency(concurrency ?? process.env.FLEET_TEST_CONCURRENCY, Math.min(hostCpus(), 4))));
  const runShard = async i => {
    const tests = shardOf(all, shards, i);
    const r = { index: i, shards, commit, listSha, total: all.length, machine: process.env.FLEET_MACHINE ?? process.platform, tests, passed: 0, ignored: 0, failed: [], complete: true };
    const started = Date.now();
    const { log, ...done } = workers > 1
      ? await withIsolatedTemp(env, shardEnv => runNames(bin, tests, shardEnv))
      : await runNames(bin, tests, env);
    Object.assign(r, done);
    r.seconds = (Date.now() - started) / 1000;
    writeFileSync(join(out, `shard-${i}.log`), log);
    writeFileSync(join(out, `shard-${i}.json`), JSON.stringify(r));
    console.log(`fleet: shard ${i}/${shards} ${tests.length} tests, ${r.passed} passed, ${r.failed.length} failed, complete=${r.complete}, ${r.seconds}s`);
    for (const f of r.failed) console.log(`fleet: FAILED ${f}`);
    if (!r.complete) console.log(log.slice(-3000));
    return !r.complete || r.failed.length > 0;
  };
  const results = await runPool(index, workers, runShard);
  return results.some(Boolean) ? 1 : 0;
}

if (import.meta.main) {
  const [mode, ...rest] = process.argv.slice(2);
  const opt = {}, dirs = [];
  for (let i = 0; i < rest.length; i++) rest[i].startsWith("--") ? (opt[rest[i].slice(2)] = rest[++i]) : dirs.push(rest[i]);
  const shards = Number(opt.shards);
  if (mode === "build" && opt.out) await build(opt.out, opt.bundle, opt.target);
  else if (mode === "integration" && Number(opt.of) > 0 && Number(opt.index) < Number(opt.of)) process.exit(await integration({ index: Number(opt.index), of: Number(opt.of), from: opt.from, concurrency: opt.concurrency }));
  else if (mode === "run" && opt.from && opt.out && shards > 0 && opt.index) {
    const index = opt.index.split(",").map(Number);
    if (index.some(i => !Number.isInteger(i) || i < 0 || i >= shards)) throw new Error(`--index outside 0..${shards - 1}`);
    process.exit(await run({ from: opt.from, shards, index, out: opt.out, concurrency: opt.concurrency }));
  } else if (mode === "merge" && shards > 0 && dirs.length) {
    const files = dirs.flatMap(d => readdirSync(d, { recursive: true }).filter(f => /shard-\d+\.json$/.test(f)).map(f => join(d, f)));
    const v = merge(files.map(f => JSON.parse(readFileSync(f, "utf8"))), shards);
    for (const p of v.problems) console.log(`fleet: ${p}`);
    console.log(`fleet: ${v.total} tests, ${v.passed} passed, ${v.failed.length} failed, ${v.ignored} ignored over ${shards} shards: ${v.problems.length ? "FAIL" : "PASS"}`);
    process.exit(v.problems.length ? 1 : 0);
  } else {
    console.error("usage: shard.mjs build --out DIR [--bundle FILE] | run --from DIR --shards N --index A,B --out DIR [--concurrency C] | integration --index I --of N [--concurrency C] | merge --shards N DIR...");
    process.exit(2);
  }
}
