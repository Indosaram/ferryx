#!/usr/bin/env bun
// Runs the whole merge gate for a pushed revision on GitHub-hosted runners, our own build hosts and
// disposable sandboxes at once, and gives one verdict.
//   bun scripts/test-fleet/fleet.mjs [--ref REV] [--os linux|darwin|windows] [--only job,...]
//       [--gha 8] [--hosts 1] [--sandboxes e2b,daytona,daytona-alt,freestyle|none] [--xeno 0]
//       [--deadline SEC] [--hedge SEC] [--shards 4] [--integration-jobs 8, darwin 1] [--batch 2] [--host-jobs 3] [--host-shards 8] [--ttl 1800] [--workflow-ref main]
//   bun scripts/test-fleet/fleet.mjs verdict RUN_DIR      the verdict of a finished run, again
// Every job lives in one table (jobs.json in the run directory). A machine claims jobs when it is
// free: GitHub takes the gate commands and compiles the test bundle once, sandboxes and further
// runners take its shards as they become ready, and a host runs a few gate commands in one checkout.
// A job whose machine is lost or fails it runs once more elsewhere; only two such machines end it.
// --gha: shard runners at once, 0 keeps GitHub out altogether; --hosts: builds started through
// build-remote.sh, which picks and claims each host. A host job can compile ferryx_lib, so it only
// takes a host with 16 GB of free RAM. --os darwin|windows runs the library suite and the integration
// targets that compile something only that OS has; --hosts
// (maho-win) and --xeno (a Xeno CI Mac through the box CLI) are used there only when asked for.
// Exit 0 only on a full PASS. Keys for R2 and the sandbox providers come from the environment or
// ~/.config/sccache/s3.env and ~/.config/compute-secrets.env.
// FERRYX_BUILD_ONLY_HOST=<roster name> pins the host job to one host, for tests.
import { EventEmitter } from "node:events";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { gunzipSync } from "node:zlib";
import { loadKeys, manifest, NAME_PREFIX, PREFIX, PROVIDERS, r2, runFleet, stage } from "./sandbox.mjs";
import { merge, suiteOf, testTargets } from "./shard.mjs";
import { github, pausableClock, runWatcher } from "./github.mjs";
import { NOT_ON_LINUX, testedCrates } from "../crate-policy.mjs";

const REPO = process.env.FERRYX_FARM_REPO ?? "Indosaram/ferryx";
// Sandboxes run the bundle on Ubuntu 24.04, so it is built there and not on the floating label.
const RUNNER = { linux: "ubuntu-24.04", darwin: "macos-26", windows: "windows-latest" };
// Where the test bundle is compiled when not on the runner that runs it: macOS runners are few.
const BUILDER = { darwin: { runner: "ubuntu-24.04-arm", target: "aarch64-apple-darwin" } };
// What the picker must see free on a host before it compiles ferryx_lib there.
const HOST_RAM_FLOOR_GB = "16";
// What a runner needs before fixtures commit through git and create repositories outside the checkout.
const FIXTURES = 'export FERRYX_NO_PREFLIGHT=1 TMPDIR="$RUNNER_TEMP/fleet-tmp" GIT_CEILING_DIRECTORIES="$RUNNER_TEMP/fleet-tmp"; mkdir -p "$TMPDIR"; git config --global user.name ferryx-ci; git config --global user.email ferryx-ci@users.noreply.github.com; git config --global init.defaultBranch main; ';

// Seconds per job after a runner started on it, by what was recorded. Linux: slowest gate command
// 1672 s, bundle build 1445 s typically and 2619 s at worst. Windows: bundle build 2330 s. macOS:
// cross-compiled on Linux, 1961 s with an empty cache.
const LIMITS = { linux: { deadline: 3600, hedge: 1800 }, windows: { deadline: 5400, hedge: 3000 }, darwin: { deadline: 5400, hedge: 3600 } };

// The gate, as codemagic.yaml and build-test.yml run it.
const GATE = {
  clippy: "cargo clippy --locked --manifest-path src-tauri/Cargo.toml --all-targets --all-features",
  check: "cargo check --locked --manifest-path src-tauri/Cargo.toml",
  // The unit tests inside the src-tauri binaries (`ferryx`, `ferryx-cli`).
  bins: "cargo test --locked --manifest-path src-tauri/Cargo.toml --bins --no-fail-fast",
  fmt: `{ if [ -f Cargo.toml ]; then printf "%s\\n" Cargo.toml crates/ferryx-rd/Cargo.toml crates/ferryx-browser-engine/Cargo.toml crates/ferryx-vt/Cargo.toml crates/ferryx-host/Cargo.toml; else printf "%s\\n" src-tauri/Cargo.toml crates/*/Cargo.toml; fi; } | xargs -P "\${FERRYX_FMT_JOBS:-8}" -I{} sh -c '[ ! -f "$1" ] || (cd "$(dirname "$1")" && cargo fmt --all -- --check) || { echo "fmt failed: $1" >&2; exit 1; }' _ {}`,
  ui: "bun run --cwd ui build && bun run --cwd ui typecheck:test",
  "native-app": "bun install --cwd native-app --frozen-lockfile && bun run --cwd native-app typecheck && bun run --cwd native-app test",
  policy: "bun scripts/release-workflow-policy.mjs && bun scripts/native-terminal-thread-policy.mjs && bun test scripts/native-terminal-thread-policy.test.mjs && bun scripts/multi-window-policy.mjs && bun test scripts/multi-window-policy.test.mjs && bun scripts/crate-policy.mjs && bun test scripts/crate-policy.test.mjs && bun test scripts/check-mail-disclosures.test.mjs && python3 scripts/ci_native_tests_test.py",
};
const CRATE_ALSO = { "crates/ferryx-rd/Cargo.toml": "bash scripts/lib/cargo-test-run.sh --manifest-path crates/ferryx-rd/ferryx-rd-app/Cargo.toml --features agent --lib dispatch_contract" };

// ferryx-rd's virtual-mic tests need a PipeWire session, which a hosted runner does not run. A
// machine without PipeWire still runs the other tests, and the mic tests fail there by name.
const CRATE_UNDER = { "crates/ferryx-rd/Cargo.toml": "$(command -v wireplumber >/dev/null && echo bash crates/ferryx-rd/ferryx-rd-host/tests/support/with-pipewire.sh) " };

function crateCommand(manifest, extra = "") {
  const lock = manifest.replace(/Cargo\.toml$/, "Cargo.lock");
  // The features src-tauri builds the crate with: tests behind one would silently not exist.
  // Workspace members share root Cargo.lock (--locked); excluded standalone sub-workspaces use
  // their own Cargo.lock when present. cargo-test-run.sh runs cargo-nextest across all cores.
  const extraFlag = extra ? ` ${extra}` : "";
  const test = `f=$(bun scripts/lib/crate-features.mjs ${manifest}) && ${CRATE_UNDER[manifest] ?? ""}bash scripts/lib/cargo-test-run.sh $({ [ -f ${lock} ] || { [ -f Cargo.lock ] && ! grep -q '^\\[workspace\\]' ${manifest}; }; } && echo --locked) --manifest-path ${manifest}${extraFlag} $f`;
  return CRATE_ALSO[manifest] ? `${test} && ${CRATE_ALSO[manifest]}` : test;
}


// Integration targets in which no test runs on Linux, and why. Every other target of src-tauri has to
// run a test, whatever features it needs.
export const NOT_RUN_ON_LINUX = {
  keeper_adopt_real_launchd: "macOS only: it drives a real launchd agent",
  native_terminal_drag_drop_coordinates: "macOS only: AppKit drag coordinates",
  wry_delegate_classes_macos: "macOS only: the Objective-C classes of a wry webview",
  q4_windows_paths: "Windows only: Windows path forms",
  ssh_windows_live: "Windows only: needs a Windows OpenSSH endpoint, every case is #[ignore]d",
  // Not tied to an OS: nothing in the fleet provides what they need, and every case is #[ignore]d.
  ssh_browse_live: "needs an SSH host (FERRYX_SSH_BROWSE_HOST)",
  ssh_posix_live: "needs an SSH host (FERRYX_SSH_POSIX_HOST)",
  ssh_project_identity_live: "needs a remote checkout over SSH (FERRYX_IDENTITY_HOST)",
  daemon_update_pending_contract: "needs a daemon built with --features qa-protocol-bump (FERRYX_QA_BUMPED_DAEMON)",
  relay_mixed_versions: "needs a full build of an earlier revision (scripts/relay-base-programs.sh, FERRYX_BASE_BIN_DIR), and its OLD-only combination fails with MACHINE_OFFLINE since before the crate split",
  relay_resume_matrix: "every case is #[ignore]d: the version matrix takes tens of minutes and needs the programs of an earlier revision (FERRYX_BASE_BIN_DIR), the other waits out the 45 s detach limit",
};

// Failures that are known and accepted for now. The test still runs: its failure is printed and does
// not fail the run. Once it passes or no longer exists, the run fails until its entry is removed.
// test is the name a report lists (target::test for an integration target), machine an optional prefix
// of the machines the entry holds on.
export const KNOWN_FAILURES = [
  {
    test: "machine_session_metadata::publishes_owner_metadata_when_inactive_shell_changes_title_and_cwd",
    os: "darwin",
    machine: "gha-macos-15",
    reason: "timeout at session_metadata_provider.rs:110 on GitHub's macos-15 runners; it passes on macos-26",
    date: "2026-12-25",
  },
];

const knownFailure = (known, os, test, machine) => known.find(k => k.test === test && k.os === os && String(machine).startsWith(k.machine ?? ""));

export const PURE_RUST_CRATES = new Set([
  "browser-engine-protocol", "ferryx-account", "ferryx-agent-control-proto", "ferryx-agent-detect",
  "ferryx-attach-core", "ferryx-browser", "ferryx-browser-import", "ferryx-calendar", "ferryx-core",
  "ferryx-daemon-protocol", "ferryx-foundation", "ferryx-hub", "ferryx-hub-agent",
  "ferryx-hub-chat", "ferryx-hub-lanes", "ferryx-hub-ops", "ferryx-hub-policy", "ferryx-hub-supervisor",
  "ferryx-hub-checkpoint", "ferryx-hub-core", "ferryx-hub-engine", "ferryx-hub-http",
  "ferryx-hub-proto", "ferryx-hub-sync", "ferryx-hub-voice", "ferryx-mail", "ferryx-mail-core",
  "ferryx-mail-proto", "ferryx-mobile-ffi", "ferryx-notify", "ferryx-paired-host", "ferryx-power",
  "ferryx-ptykeeper", "ferryx-relay", "ferryx-remote-chat", "ferryx-remote-core",
  "ferryx-remote-push", "ferryx-terminal-types", "ferryx-theme", "fxsh", "session-core",
]);

export const VT_RUST_CRATES = new Set([
  "ferryx-agent-accounts", "ferryx-agent-control", "ferryx-browser-host", "ferryx-cloud-host",
  "ferryx-daemon-client", "ferryx-dag", "ferryx-file-preview", "ferryx-mcp-server", "ferryx-native-vt",
  "ferryx-paired-host-runtime", "ferryx-reference-chat", "ferryx-remote-direct",
  "ferryx-remote-relay-client", "ferryx-remote-ssh-server", "ferryx-scope", "ferryx-session",
  "ferryx-terminal-runtime", "ferryx-vault", "ferryx-worktree",
]);

// Runner setup tier for a command job (mirrors scripts/farm-test/ferryx-test.sh):
// pure-rust skips WebKit/FFmpeg/PipeWire/Zig/swap/submodules (~8s setup);
// vt-rust skips WebKit/FFmpeg/PipeWire/swap (~15s setup with cached Zig).
export function jobMode(job) {
  if (!job) return "full";
  if (job.group === "ui" || job.group === "native-app" || job.group === "policy") return "js";
  if (job.group === "fmt") return "fmt";
  if (job.group === "crates") {
    const base = job.id.replace(/-\d+$/, "");
    if (PURE_RUST_CRATES.has(base)) return "pure-rust";
    if (VT_RUST_CRATES.has(base)) return "vt-rust";
  }
  return "full";
}

export function jobList({ os, shards, crates, gha, integration = 8, uiShards = 4, hubShards = 4, daemonShards = 4 }) {
  const command = (id, cmd, group = id) => ({ id, group, kind: "cmd", cmd });
  // A cross-built bundle holds the integration targets too, so these jobs wait for it.
  const bundled = gha && !!BUILDER[os];
  const itests = Array.from({ length: integration }, (_, i) => ({ ...command(`itest-${i}`, `bun scripts/test-fleet/shard.mjs integration --index ${i} --of ${integration}${bundled ? " --from fleet-out" : ""}`, "integration"), ...(bundled && { bundled }) }));
  const uiTests = Array.from({ length: uiShards }, (_, i) => command(`ui-test-${i}`, `bun run --cwd ui test -- --shard=${i + 1}/${uiShards}`, "ui"));
  const crateJobs = crates.filter(m => !NOT_ON_LINUX[m]).flatMap(m => {
    const name = m.split("/").at(-2);
    if (name === "ferryx-hub-engine" && hubShards > 1) {
      return Array.from({ length: hubShards }, (_, i) =>
        command(`ferryx-hub-engine-${i}`, crateCommand(m, `--partition hash:${i + 1}/${hubShards}`), "crates"),
      );
    }
    if (name === "ferryx-daemon" && daemonShards > 1) {
      return Array.from({ length: daemonShards }, (_, i) =>
        command(`ferryx-daemon-${i}`, crateCommand(m, `--partition hash:${i + 1}/${daemonShards}`), "crates"),
      );
    }
    return [command(name, crateCommand(m), "crates")];
  });
  const linux = os !== "linux" ? [] : [
    command("clippy", GATE.clippy), command("check", GATE.check),
    ...crateJobs,
    command("bins", GATE.bins),
    command("fmt", GATE.fmt),
    command("ui-build", GATE.ui, "ui"),
    ...uiTests,
    command("native-app", GATE["native-app"]),
    command("policy", GATE.policy),
  ];
  // Only a GitHub build can be run elsewhere: its binaries embed the runner's checkout path.
  const build = gha ? [{ id: "lib-build", group: "lib", kind: "build" }] : [];
  const lib = Array.from({ length: shards }, (_, index) => ({ id: `lib-${index}`, group: "lib", kind: "shard", index }));
  // Off Linux, shard.mjs keeps only the integration targets that gate something on that OS.
  return [...linux, ...itests, ...build, ...lib].map(j => ({ ...j, state: "pending", attempts: 0, reports: 0 }));
}

export function select(jobs, only) {
  if (!only) return jobs;
  const names = only.split(",");
  const unknown = names.filter(n => !jobs.some(j => j.id === n || j.group === n));
  if (unknown.length) throw new Error(`unknown job ${unknown.join(",")}; known: ${[...new Set(jobs.flatMap(j => j.kind === "shard" ? [j.group] : [j.id, j.group]))].join(",")}`);
  const picked = jobs.filter(j => names.includes(j.id) || names.includes(j.group));
  // A test suite is only a verdict as a whole.
  const suites = ["lib", "integration"].filter(s => picked.some(j => j.group === s));
  const chosen = jobs.filter(j => picked.includes(j) || suites.includes(j.group));
  return jobs.filter(j => chosen.includes(j) || (j.kind === "build" && chosen.some(c => c.bundled)));
}

// Slowest successful seconds per command job on a hosted Ubuntu runner (2026-12-25). Jobs are packed
// into one run up to PACK_SECONDS; a job that has no figure yet counts as 300 s.
export const SECONDS = {
  "ferryx-foundation": 21, "ferryx-remote-chat": 29, "ferryx-cloud-host": 44, "ferryx-vault": 171,
  "ferryx-hub": 110,
  "ferryx-hub-core": 45, "ferryx-hub-voice": 25, "ferryx-hub-sync": 25,
  "ferryx-hub-engine": 210, "ferryx-hub-engine-0": 90, "ferryx-hub-engine-1": 90, "ferryx-hub-engine-2": 90, "ferryx-hub-engine-3": 90,
  "ferryx-hub-policy": 15, "ferryx-hub-lanes": 25, "ferryx-hub-supervisor": 105, "ferryx-hub-chat": 120, "ferryx-hub-ops": 65,
  "ferryx-hub-checkpoint": 45, "ferryx-hub-agent": 75, "ferryx-hub-http": 50,
  "ferryx-rd": 320, "ferryx-core": 18, "fmt": 14, "policy": 10,
  "browser-engine-protocol": 9, "ferryx-agent-control-proto": 134, "ferryx-agent-detect": 32,
  "ferryx-attach-core": 18, "ferryx-browser": 114, "ferryx-browser-import": 55, "ferryx-calendar": 39,
  "ferryx-daemon-client": 360, "ferryx-daemon-protocol": 114, "ferryx-host": 231, "ferryx-mail": 224,
  "ferryx-native-vt": 291, "ferryx-paired-host": 135, "ferryx-ptykeeper": 129, "ferryx-remote-core": 43,
  "ferryx-terminal": 333, "ferryx-terminal-types": 21, "ferryx-vt": 307, "fxsh": 19, "session-core": 73,
  "bins": 480, "ferryx-mail-core": 172, "ferryx-native-terminal": 321, "check": 480, "clippy": 650,
  "ui": 240, "ui-build": 45, "ui-test-0": 150, "ui-test-1": 150, "ui-test-2": 150, "ui-test-3": 150,
  "ferryx-browser-engine": 177, "ferryx-account": 120, "ferryx-relay": 180,
  "ferryx-hub-proto": 25, "ferryx-mail-proto": 20, "ferryx-dag": 25, "ferryx-power": 30,
  "ferryx-session": 35, "ferryx-mcp-server": 35, "ferryx-theme": 20, "ferryx-worktree": 90,
  "ferryx-agent-accounts": 45, "ferryx-scope": 65, "ferryx-ssh": 110, "ferryx-agent-control": 90,
  "ferryx-paired-host-runtime": 120, "ferryx-terminal-runtime": 180, "ferryx-browser-host": 135,
  "ferryx-browser-desktop": 160, "ferryx-notify": 85, "ferryx-native-terminal-host": 150,
  "ferryx-desktop-notify": 95, "ferryx-reference-chat": 95, "ferryx-remote-push": 75,
  "ferryx-push": 45, "ferryx-mail-seal": 11, "ferryx-mail-watch": 63, "ferryx-mobile-ffi": 240,
  "ferryx-remote-rd-gateway": 110, "ferryx-remote-relay-client": 95, "ferryx-remote-direct": 110,
  "ferryx-remote-ssh-server": 120, "ferryx-remote-gateway": 245, "ferryx-hub-runtime": 355,
  "ferryx-push": 35, "ferryx-mail-seal": 8, "ferryx-mail-watch": 30, "ferryx-daemon": 900, "ferryx-daemon-0": 350, "ferryx-daemon-1": 350, "ferryx-daemon-2": 530, "ferryx-daemon-3": 640, "ferryx-file-preview": 60, "ferryx-rd-viewer": 210, "ferryx-cli": 430,
};
const PACK_SECONDS = 900;

// The command jobs one runner takes at once. Retries, integration slices, the shards of a sharded crate
// (not other crates whose names start alike), and lightweight non-Rust jobs (fmt, policy, ui-build,
// ui-test-*) run alone so shards fan out in parallel and non-Rust jobs stay on the fast-boot path in
// farm-test.yml. Packed jobs share the exact same runner setup mode (`pure-rust`, `vt-rust`, or
// `full`) so a pure-Rust batch never pulls WebKit/FFmpeg/Zig/swap.
function pack(queue, seconds) {
  const [head] = queue;
  const alone = j => j.attempts || j.group === "integration" || j.group === "ui" || j.group === "native-app" || j.group === "fmt" || j.group === "policy" || (j.group === "crates" && /-\d+$/.test(j.id));
  if (!head || !seconds || alone(head)) return queue.slice(0, 1);
  const headMode = jobMode(head);
  const cost = j => seconds[j.id] ?? 300;
  let total = cost(head);
  return [head, ...queue.slice(1).filter(j => !alone(j) && jobMode(j) === headMode && total + cost(j) <= PACK_SECONDS && (total += cost(j)))];
}

// Deadlines a job may take: an integration slice compiles up to twice more than other commands, the
// split helper binaries and the integration test targets.
const weight = j => (j.group === "integration" ? 2 : 1);

// What a free machine takes. live: every lane that can still run something.
export function claim(lane, jobs, live, { batch = 2, hostJobs = 3, seconds } = {}) {
  const build = jobs.find(j => j.kind === "build");
  const bundle = build?.state === "done" && build.ok;
  const prebuilt = bundle && live.some(l => l.cls === "gha-shard" || l.cls === "sandbox");
  const serves = (l, kind) => kind === "shard" && prebuilt ? l.cls === "gha-shard" || l.cls === "sandbox"
    : l.cls === "host" ? kind !== "build" : l.cls === "gha" && kind !== "shard";
  // A lane that lost or failed a job leaves it to one that has not tried it, even if that one is busy.
  const elsewhere = j => j.tried?.includes(lane.name) && live.some(l => !j.tried.includes(l.name) && serves(l, j.kind));
  const pending = kind => jobs.filter(j => j.state === "pending" && j.kind === kind && !elsewhere(j) && (!j.bundled || (bundle && lane.cls === "gha")));
  const overdue = jobs.filter(j => j.overdue);
  if (lane.cls === "gha") {
    const first = [...overdue, ...pending("build")].slice(0, 1);
    return first.length ? first : pack(pending("cmd"), seconds);
  }
  if (lane.cls === "gha-shard" || lane.cls === "sandbox") return bundle ? pending("shard").slice(0, batch) : [];
  // A machine that was asked for takes its share of the suite at once and compiles it itself.
  const share = lane.share && !lane.claimed ? pending("shard").slice(-lane.share) : [];
  if (share.length) return share;
  const commands = pending("cmd").slice(0, hostJobs);
  if (commands.length) return commands;
  // Compiling the suite again pays only when no prebuilt route is left. A build that failed means
  // the revision does not build, which another machine will not change.
  const coming = build && (build.state === "running" || (build.state === "pending" && live.some(l => l.cls === "gha")));
  const broken = build?.state === "done" && !build.ok;
  return coming || broken || prebuilt ? [] : pending("shard");
}

const timeout = (ms, fn) => {
  const t = setTimeout(fn, ms);
  return () => clearTimeout(t);
};

// Runs the table until no free lane can take anything and nothing is still expected; jobs left then are
// named as an ERROR. A lane with renew set is a slot whose every run gets a new machine, so giving up
// on one run opens the slot again.
// lane.run(jobs, alive, signal) gives one result per job it finished; a thrown error means the machine
// class cannot be used, so the lane is dropped and its jobs go to another one. alive(machine, working)
// is the heartbeat: a lane silent for lane.silence ms is lost. A machine that keeps answering may still
// be stuck, so lane.deadline ms per job after it started working it counts as lost too, and a bundle
// build running past lane.hedge ms is started a second time, the first to succeed winning. A lane given
// up on has its signal aborted, and what it says later is discarded. record() gets only what counts.
export async function dispatch(jobs, lanes, { options, record = () => {}, timer = timeout, ticker = timer, every = 300_000 } = {}) {
  const idle = [...lanes], running = new Map(), dropped = [];
  let wake = () => {};
  // A job lost or failed by one machine may be that machine's doing, so it gets one more.
  const move = (j, lane, why, failed) => {
    if (++j.attempts > 1) return false;
    (j.tried ??= []).push(lane.name);
    Object.assign(j, { state: "pending", hedged: false, overdue: false, moved: { from: j.machine, why, failed } });
    console.log(`fleet: job ${j.id} ${why} on ${j.machine}, running it once more`);
    return true;
  };
  const start = (lane, batch) => {
    let cancel = () => {}, unhedge = () => {}, dequeue = () => {}, expire, over = false, resolve;
    const abort = new AbortController(), entry = { batch, machine: lane.name };
    const names = batch.map(j => j.id).join(", ");
    entry.done = new Promise(r => { resolve = r; });
    entry.drop = () => {
      over = true;
      cancel(); unhedge(); dequeue(); expire?.();
    };
    entry.abort = () => {
      entry.drop();
      abort.abort();
    };
    const finish = outcome => {
      if (over) return console.log(`fleet: discarding the late results of ${lane.name} for ${names}`);
      entry.drop();
      if (outcome.silent) abort.abort();
      resolve({ lane, entry, ...outcome });
    };
    const alive = (machine, working = true) => {
      if (over) return;
      if (machine) entry.machine = machine;
      // A job running twice keeps the first machine's name until one of the two wins.
      if (machine) for (const j of batch) if (!j.hedged) j.machine = machine;
      cancel();
      if (lane.silence) cancel = timer(lane.silence, () => finish({ silent: "no heartbeat" }));
      if (!working || expire) return;
      dequeue();
      expire = lane.deadline ? timer(lane.deadline * batch.reduce((n, j) => n + weight(j), 0), () => finish({ silent: "over its deadline" })) : () => {};
      const [build] = batch;
      if (lane.hedge && build.kind === "build" && !build.hedged) {
        unhedge = timer(lane.hedge, () => {
          build.overdue = true;
          console.log(`fleet: job ${build.id} is overdue on ${entry.machine}, starting it a second time`);
          wake();
        });
      }
    };
    alive(undefined, false);
    // Heartbeats from a queue say nothing about when it ends.
    if (lane.queue) dequeue = timer(lane.queue, () => finish({ silent: "never left the queue" }));
    Promise.resolve().then(() => lane.run(batch, alive, abort.signal)).then(results => finish({ results }), error => finish({ error }));
    return entry;
  };
  const renew = lane => {
    if (!lane.renew) return false;
    idle.push({ ...lane, claimed: false });
    return true;
  };
  for (;;) {
    for (const lane of [...idle]) {
      const batch = claim(lane, jobs, [...idle, ...running.keys()], options);
      if (!batch.length) continue;
      lane.claimed = true;
      for (const j of batch) {
        if (j.overdue) Object.assign(j, { overdue: false, hedged: true });
        else Object.assign(j, { state: "running", machine: lane.name });
      }
      idle.splice(idle.indexOf(lane), 1);
      running.set(lane, start(lane, batch));
    }
    if (!running.size) {
      const left = jobs.filter(j => j.state === "pending" || j.state === "running");
      if (left.length) console.log(`fleet: ERROR no machine can run ${left.map(j => j.id).join(", ")}`);
      return dropped;
    }
    const woken = new Promise(r => { wake = r; });
    // Says what it is waiting for while nothing happens.
    let quiet;
    const tell = () => {
      console.log(`fleet: waiting for ${[...running.values()].map(e => `${e.batch.map(j => j.id).join(",")} on ${e.machine}`).join("; ")}`);
      quiet = ticker(every, tell);
    };
    quiet = ticker(every, tell);
    const event = await Promise.race([woken, ...[...running.values()].map(e => e.done)]);
    quiet();
    if (!event) continue;
    const { lane, entry, results = [], error, silent } = event;
    const { batch } = entry;
    running.delete(lane);
    const counted = [];
    const twin = j => [...running].find(([, e]) => e.batch.includes(j));
    if (error) {
      dropped.push(`${lane.name}: ${error.message}`);
      console.log(`fleet: ${lane.name} unavailable, its jobs go elsewhere: ${error.message}`);
      for (const j of batch) if (!twin(j)) Object.assign(j, { state: "pending", overdue: false });
    } else {
      // Nothing says a silent machine would answer next time, so it takes no more work.
      if (!silent) idle.push(lane);
      else if (renew(lane)) console.log(`fleet: gave up on ${entry.machine} (${silent}), ${lane.name} opens a new run`);
      else dropped.push(`${lane.name}: ${silent}`);
      for (const r of results) {
        const j = jobs.find(j => j.id === r.id);
        const why = r.ok ? "" : r.shard ? `failed (${r.shard.failed.join(", ") || "tests unfinished"})` : r.failed?.length ? `failed (${r.failed.join(", ")})` : "failed";
        const other = twin(j);
        if (other && !r.ok) {
          // The copy still running is this job's other machine.
          j.attempts++;
          j.moved ??= { from: r.machine, why, failed: true };
          j.machine = other[1].machine;
          continue;
        }
        Object.assign(j, { machine: r.machine, seconds: r.seconds, overdue: false });
        if (!r.ok && move(j, lane, why, true)) continue;
        if (other) {
          console.log(`fleet: job ${j.id} finished first on ${r.machine}, cancelling ${other[1].machine}`);
          other[1].abort();
          running.delete(other[0]);
          renew(other[0]);
        }
        Object.assign(j, { state: "done", ok: r.ok, reports: j.reports + 1 });
        counted.push(r);
        console.log(`fleet: job ${j.id} ${r.ok ? "ok" : "FAILED"} on ${r.machine} ${r.seconds}s`);
      }
      const lost = `lost (${silent ?? "no result"})`;
      for (const j of batch.filter(j => j.state === "running" && !results.some(r => r.id === j.id))) {
        const other = twin(j);
        if (other) {
          j.attempts++;
          j.moved ??= { from: entry.machine, why: lost };
          j.machine = other[1].machine;
          continue;
        }
        if (move(j, lane, lost)) continue;
        Object.assign(j, { state: "lost", overdue: false });
        console.log(`fleet: job ${j.id} lost a second machine, ${j.machine}`);
      }
    }
    record(counted);
  }
}

// What a failed command's log names as the failing tests (libtest, cargo-nextest, bun test, and Vitest).
export const failedTests = log => [...new Set([...log.matchAll(/(?:^|[\t ])test (\S+) \.\.\. FAILED|\(fail\) (.+?)(?: \[[\d.]+m?s\])?$|(?:^|[\t ])FAIL \[[^\]]+\] (\S+ \S+)|^\s*FAIL\s+(.+\.(?:test|spec)\.[cm]?[jt]sx?(?: > .+)?)$/gm)].map(m => m[1] ?? m[2] ?? m[3] ?? m[4]))].slice(0, 20);

// leftovers: what the cleanup found, or null when it never ran to its end.
export function verdict(jobs, { sha, shards, results, integration = [], leftovers = [], groups = [], targets = [], os = "linux", known = KNOWN_FAILURES }) {
  const problems = [];
  const excused = (f, r) => !!knownFailure(known, os, f, r.machine);
  for (const g of groups) if (!jobs.some(j => j.id === g || j.group === g)) problems.push(`${g} was selected and has no job`);
  const suite = (reports, count, label) => {
    const v = merge(reports, count, excused);
    problems.push(...v.problems.map(p => label + p));
    for (const r of reports) if (r.commit !== sha) problems.push(`${label}shard ${r.index} tested ${r.commit}, not ${sha}`);
    return v;
  };
  const lib = jobs.some(j => j.kind === "shard") ? suite(results, shards, "") : undefined;
  // Counted by target: each is in exactly one slice, and each slice accounts for every test it listed.
  const slices = jobs.filter(j => j.group === "integration").length;
  const itests = slices ? suite(integration, slices, "integration: ") : undefined;
  if (lib && !lib.total) problems.push("no library test was listed");
  if (itests) {
    if (!integration.some(r => r.listed)) problems.push("integration: no test was listed");
    const ran = new Set(integration.flatMap(r => r.ran ?? []));
    for (const t of targets) if (!ran.has(t) && !NOT_RUN_ON_LINUX[t]) problems.push(`integration: no test of ${t} ran and it has no written exception`);
  }
  // Every entry for this OS has to be seen failing. Only a run of both whole suites can say a test is gone.
  const reports = [...results, ...integration];
  const whole = lib && itests && results.length === shards && integration.length === slices;
  const knownFailures = [];
  for (const k of known.filter(k => k.os === os)) {
    const holder = reports.find(r => (r.names ?? r.tests).includes(k.test));
    if (!holder) {
      if (whole) problems.push(`known failure ${k.test} did not run or no longer exists: remove its entry`);
    } else if (knownFailure([k], os, k.test, holder.machine)) {
      if (holder.failed.includes(k.test)) knownFailures.push(`KNOWN FAILURE ${k.test}: ${k.reason}`);
      else problems.push(`known failure ${k.test} did not fail on ${holder.machine}: remove its entry`);
    }
  }
  // A lost bundle build does not matter once every shard has run some other way.
  const covered = jobs.every(j => j.kind !== "shard" || results.some(r => r.index === j.index));
  for (const j of jobs.filter(j => j.kind !== "shard")) {
    if (j.reports > 1) problems.push(`job ${j.id} was reported twice`);
    if (j.state !== "done") { if (!(j.kind === "build" && covered)) problems.push(`job ${j.id} did not finish (${j.state})`); }
    else if (!j.ok) problems.push(`job ${j.id} failed on ${j.machine}`);
  }
  if (!jobs.length) problems.push("there was no job to run");
  // Failed once and then passed: the verdict stands, but somebody has to look.
  const flaked = j => j.moved?.failed && j.state === "done" && j.ok;
  const unstable = jobs.filter(flaked).map(j => `UNSTABLE ${j.id}: ${j.moved.why} on ${j.moved.from}, then passed on ${j.machine}`);
  const moves = jobs.filter(j => j.moved && !flaked(j)).map(j => {
    const then = j.state === "pending" ? "no machine was left to run it" : `then ${j.state !== "done" ? j.state : j.ok ? "ok" : "FAILED"} on ${j.machine}`;
    return `moved ${j.id}: ${j.moved.why} on ${j.moved.from}, ${then}`;
  });
  if (!leftovers) problems.push("leftover boxes and R2 objects were never checked");
  return { problems: [...problems, ...(leftovers ?? [])], lib, itests, moves, unstable, knownFailures };
}

export const hostEnv = (env = {}, ramFloorGb = HOST_RAM_FLOOR_GB) => {
  const raw = typeof env?.FERRYX_BUILD_RAM_FLOOR_GB === "string" ? env.FERRYX_BUILD_RAM_FLOOR_GB.trim() : "";
  const floor = /^[1-9][0-9]*$/.test(raw) ? raw : ramFloorGb;
  const out = { ...env, FERRYX_BUILD_RAM_FLOOR_GB: floor };
  if (!("FERRYX_BUILD_NO_CLOUD" in env)) out.FERRYX_BUILD_NO_CLOUD = "1";
  if (!("FERRYX_BUILD_NO_METERED" in env)) out.FERRYX_BUILD_NO_METERED = "1";
  return out;
};

// The environment as the caller gave it: machines and tools we start never get the provider keys.
let childEnv = process.env;

async function sh(cmd, ok = true) {
  const p = Bun.spawn(cmd, { stdout: "pipe", stderr: "pipe", env: childEnv });
  const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
  const code = await p.exited;
  if (ok && code) throw new Error(`${cmd.slice(0, 4).join(" ")} exited ${code}: ${err.trim()}`);
  return out.trim();
}

function readResults(dir, kind = "shard") {
  if (!existsSync(dir)) return [];
  return readdirSync(dir, { recursive: true }).filter(f => new RegExp(`${kind}-\\d+\\.json$`).test(f)).map(f => JSON.parse(readFileSync(join(dir, f), "utf8")));
}

const unpack = line => JSON.parse(gunzipSync(Buffer.from(line, "base64")).toString());

// A job whose only failures are known ones is done with: running it again would not change them.
export const shardResult = (s, os) => ({ id: `${s.kind === "integration" ? "itest" : "lib"}-${s.index}`, ok: s.complete && s.failed.every(f => knownFailure(KNOWN_FAILURES, os, f, s.machine)), machine: s.machine, seconds: s.seconds, shard: s });

async function farmRun(ctx, fields, alive, signal) {
  const tag = `${ctx.tag}-g${++ctx.seq}`;
  const inputs = Object.fromEntries(Object.entries({ runner: RUNNER[ctx.os], ...fields, ref: ctx.sha }).map(([k, v]) => [k, String(v)]));
  await ctx.watcher.dispatch(inputs, tag);
  let id, misses = 0;
  const cancel = () => ctx.gh.request("POST", `/actions/runs/${id}/cancel`);
  // GitHub ends a run whose runner stopped its heartbeat; only its answer about the run ends one.
  const run = await ctx.watcher.watch(tag, run => {
    if (!run) {
      if (!id && ++misses >= 40) throw new Error(`GitHub never showed run ${tag}`);
      return;
    }
    if (!id) {
      id = run.id;
      signal?.addEventListener("abort", cancel, { once: true });
      if (signal?.aborted) cancel();
      console.log(`fleet: gha ${fields.index ? `shards ${fields.index}` : fields.job} https://github.com/${REPO}/actions/runs/${id}`);
    }
    // Time spent queued for a runner does not count towards the deadline.
    alive(`gha-${inputs.runner}#${id}`, run.status === "in_progress");
    return run.status === "completed" && run;
  });
  // Cancelled or timed out: the machine stopped before its command had its say.
  return { id, ran: run.conclusion === "success" || run.conclusion === "failure" };
}

async function runLog(ctx, id) {
  const { jobs } = await ctx.gh.json("GET", `/actions/runs/${id}/jobs`);
  const job = jobs.find(j => j.conclusion !== "skipped");
  const bytes = job && (await ctx.gh.download(`/actions/jobs/${job.id}/logs`));
  return bytes ? new TextDecoder().decode(bytes).replaceAll("\r", "") : "";
}

// Several command jobs in one shell; each reports by itself, so one failure hides none of the rest,
// and each may run for deadline seconds times its weight, so a stuck one does not hold up the rest.
// macOS has no timeout command and Windows has another one of that name; without the GNU one only the
// lane's deadline ends a stuck job.
export const packScript = (jobs, deadline = LIMITS.linux.deadline) => [
  `fleet_job() { if timeout --version >/dev/null 2>&1; then timeout -k 30 "$1" bash -c "$2"; else bash -c "$2"; fi </dev/null; }`,
  ...jobs.map(j => `s=$SECONDS; r=0; fleet_job ${deadline * weight(j)} '${j.cmd.replaceAll("'", "'\\''")}' || r=$?; [ $r = 0 ] || rc=1; echo "FLEET_JOB ${j.id} exit=$r seconds=$((SECONDS - s)) machine=$(uname -n)"`),
  "exit $rc",
].join("\n");

export function jobResults(text) {
  let from = 0;
  return [...text.matchAll(/FLEET_JOB (\S+) exit=(\d+) seconds=(\d+) machine=(\S+)/g)].map(m => {
    // A job's output is what the log holds since the previous job's line.
    const failed = m[2] === "0" ? undefined : [...(m[2] === "124" ? ["stopped at its deadline"] : []), ...failedTests(text.slice(from, m.index))];
    from = m.index + m[0].length;
    return { id: m[1], ok: m[2] === "0", machine: m[4], seconds: Number(m[3]), failed };
  });
}

export async function onGha(batch, ctx, alive, signal) {
  const [job] = batch;
  // Each build has its own object: a second one must not overwrite what shards are downloading.
  const bundle = `${PREFIX}/${ctx.tag}/fleet-${++ctx.seq}.tgz`;
  const cmd = job.kind === "build"
    ? `bun scripts/test-fleet/shard.mjs build --out fleet-out --bundle fleet.tgz${BUILDER[ctx.os] ? ` --target ${BUILDER[ctx.os].target}` : ""} && bun scripts/test-fleet/fleet.mjs put ${bundle} fleet.tgz`
    : batch.length > 1 ? `rc=0\n${packScript(batch, ctx.deadline)}` : job.cmd;
  const name = batch.length > 1 ? `${job.id}+${batch.length - 1}` : job.id;
  const mode = job.kind === "build" ? "full" : jobMode(job);
  const { id, ran } = await farmRun(ctx, { cmd: FIXTURES + cmd, no_preflight: true, job: name, mode, ...(job.kind === "build" && BUILDER[ctx.os] && { runner: BUILDER[ctx.os].runner }), ...(job.bundled && { bundle: ctx.built.key }) }, alive, signal);
  const log = await runLog(ctx, id);
  writeFileSync(join(ctx.dir, `${job.id}-${id}.log`), log);
  const machine = `gha-${(job.kind === "build" && BUILDER[ctx.os]?.runner) || RUNNER[ctx.os]}#${id}`;
  // What a cut-off run had already finished still counts.
  if (batch.length > 1) return jobResults(log).map(r => ({ ...r, machine }));
  // The recipe prints this once the command itself ran; without it the runner was lost.
  const m = log.match(/== farm-test cmd_seconds=(\d+) exit=(\d+)/);
  if (!ran || !m) return [];
  const result = { id: job.id, ok: m[2] === "0", machine, seconds: Number(m[1]) };
  if (!result.ok) result.failed = failedTests(log);
  if (result.ok && job.kind === "build") {
    const built = log.match(/fleet: bundle commit=([0-9a-f]{40}) listSha=([0-9a-f]{64}|unlisted)/);
    if (built) result.built = { key: bundle, commit: built[1], listSha: built[2] };
    result.ok = !!built;
  }
  if (job.group === "integration") {
    const report = log.match(/FLEET_RESULT (\S+)/);
    // The command exits 1 for a known failure too, so the report decides.
    if (report) result.shard = { ...unpack(report[1]), machine: result.machine };
    result.ok = !!report && shardResult(result.shard, ctx.os).ok;
  }
  return [result];
}

export async function onGhaShards(batch, ctx, alive, signal) {
  const { id, ran } = await farmRun(ctx, { bundle: ctx.built.key, shards: ctx.shards, index: batch.map(j => j.index).join(",") }, alive, signal);
  const out = join(ctx.dir, `gha-${id}`);
  const { artifacts } = await ctx.gh.json("GET", `/actions/runs/${id}/artifacts`);
  const found = artifacts.find(a => a.name === "fleet-results");
  const zip = found && (await ctx.gh.download(`/actions/artifacts/${found.id}/zip`));
  if (zip) {
    mkdirSync(out, { recursive: true });
    writeFileSync(join(out, "results.zip"), zip);
    await sh(["unzip", "-q", "-o", join(out, "results.zip"), "-d", out]);
  }
  // A run that was cut off still uploads; only the shards it finished count.
  return readResults(out).filter(s => ran || s.complete).map(s => shardResult({ ...s, machine: `${s.machine}#${id}` }, ctx.os));
}

// Cancels every run of this fleet and waits up to two minutes for GitHub to end them; returns the ones
// it could not cancel. limit: ms one GitHub answer may take, for a caller that cannot wait out an outage.
export async function cancelRuns(ctx, limit) {
  const answer = p => (limit ? Promise.race([p, Bun.sleep(limit).then(() => { throw new Error(`no answer in ${limit / 1000} s`); })]) : p);
  const cancelled = new Set();
  const urls = runs => runs.map(r => `https://github.com/${REPO}/actions/runs/${r.id}`).join(" ");
  let mine = [], why;
  try {
    // A runner can still upload while it is being cancelled, which the cleanup has to see.
    for (let i = 0; ctx.gh; i++) {
      mine = (await answer(ctx.watcher.list())).filter(r => r.display_title.includes(` ${ctx.tag}-g`) && r.status !== "completed");
      if (!mine.length) break;
      if (i === 12) {
        const ending = mine.filter(r => cancelled.has(r.id)), refused = mine.filter(r => !cancelled.has(r.id));
        if (ending.length) console.log(`fleet: cancelled, but not ended yet: ${urls(ending)}`);
        return refused.length ? [`GitHub did not cancel (${why}): ${urls(refused)}`] : [];
      }
      for (const r of mine.filter(r => !cancelled.has(r.id))) {
        const res = await answer(ctx.gh.request("POST", `/actions/runs/${r.id}/cancel`));
        // A run that ended in the meantime is refused too, and gone from the next list.
        if (res.ok) cancelled.add(r.id);
        else why = `HTTP ${res.status}`;
      }
      await ctx.gh.sleep(10_000);
    }
  } catch (e) {
    return [`GitHub runs may still be going (${e.message}): ${urls(mine.filter(r => !cancelled.has(r.id))) || `those named ${ctx.tag}-g*`}`];
  }
  return [];
}

async function onSandbox(provider, batch, ctx, alive) {
  const id = `${ctx.tag}-s${++ctx.seq}`;
  alive(`${NAME_PREFIX}${id}-${provider}`);
  const out = join(ctx.dir, "sandbox", id);
  const run = runFleet({ names: [provider], store: ctx.store, staged: ctx.built, rev: ctx.sha, shards: ctx.shards, index: batch.map(j => j.index).join(","), ttl: ctx.ttl, out, signals: ctx.signals, id });
  ctx.sandboxRuns.add(run);
  if (await run.finally(() => ctx.sandboxRuns.delete(run)) === 130) return [];
  const read = file => JSON.parse(readFileSync(join(out, file), "utf8"));
  ctx.leftovers.push(...read("leaks.json").map(l => `${provider} left ${l.box ?? l.key ?? l.name} behind: ${l.error}`));
  const [report] = read("report.json");
  if (!report.box) throw new Error(report.error);
  ctx.boxes.set(report.box, provider);
  return readResults(join(out, provider)).map(s => shardResult(s, ctx.os));
}

// The submodule checkout the batch gate uses too.
const SUBMODULE_LIB = readFileSync(join(import.meta.dir, "../lib/batch-setup.sh"), "utf8");

export function hostScript({ sha, shards, index, slug, jobs, deadline }) {
  const needsUiBuild = !jobs || jobs.some(j => !["crates", "fmt", "native-app", "policy", "ui"].includes(j.group));
  const needsUiDeps = needsUiBuild || jobs.some(j => j.group === "ui");
  const needsRootBun = needsUiBuild || jobs.some(j => j.group === "policy");
  const needsSubmodules = !jobs || jobs.some(j => !["fmt", "native-app", "policy", "ui"].includes(j.group));
  const needsNextest = !jobs || jobs.some(j => j.group === "crates");
  const payload = jobs
    ? packScript(jobs, deadline)
    : `bun scripts/test-fleet/shard.mjs build --out fleet-out
rc=0; FLEET_MACHINE="$(uname -n)" bun scripts/test-fleet/shard.mjs run --from fleet-out --shards ${shards} --index ${index.join(",")} --out fleet-results || rc=$?
for f in fleet-results/shard-*.log; do [ -e "$f" ] || continue; n="$(basename "$f" .log)"; j="fleet-results/$n.json"; grep -q '"failed":\\[\\]' "$j" 2>/dev/null && grep -q '"complete":true' "$j" && continue; echo "FLEET_LOG $n $(gzip -c "$f" | base64 | tr -d '\\r\\n')"; done
for f in fleet-results/shard-*.json; do [ -e "$f" ] || continue; echo "FLEET_RESULT $(gzip -c "$f" | base64 | tr -d '\\r\\n')"; done
exit $rc`;
  const submodSetup = !needsSubmodules ? "" : `if [ -f .gitmodules ]; then
  submods="$(git config -f .gitmodules --get-regexp '^submodule\\..*\\.path$' 2>/dev/null || true)"
  while read -r key p; do
    [ -n "$p" ] || continue
    key="\${key%.path}"
    cfg_url="$(git config --get "$key.url" 2>/dev/null || true)"
    mod_url="$(git config -f .gitmodules --get "$key.url" 2>/dev/null || true)"
    url="\${cfg_url:-$mod_url}"
    [ -n "$url" ] || { echo "fleet: missing submodule URL for $p" >&2; exit 1; }
    case "$url" in
      /*|file://*)
        src="\${url#file://}"
        if [ ! -d "$src" ] || { [ ! -e "$src/.git" ] && { [ ! -f "$src/HEAD" ] || [ ! -d "$src/objects" ]; }; }; then
          echo "fleet: missing submodule source for $p at $url" >&2
          exit 1
        fi
        ;;
    esac
    fx_submodule_checkout "$c" "$p" || {
      echo "fleet: failed to check out submodule $p from $url" >&2
      exit 1
    }
    [ -e "$w/$p/.git" ] || {
      echo "fleet: submodule $p was not checked out from $url" >&2
      exit 1
    }
  done <<EOF_SUBMOD
$submods
EOF_SUBMOD
fi
[ ! -f scripts/zig-prefetch.sh ] || bash scripts/zig-prefetch.sh src-tauri/vendor/ghostty >&2 || echo 'fleet: zig package prefetch failed; the ghostty build fetches them itself' >&2
`;
  const bunSetup = needsUiBuild
    ? "bun install --frozen-lockfile >/dev/null; bun install --cwd ui --frozen-lockfile >/dev/null; bun run --cwd ui build >/dev/null\n"
    : needsUiDeps && needsRootBun
      ? "bun install --frozen-lockfile >/dev/null; bun install --cwd ui --frozen-lockfile >/dev/null\n"
      : needsUiDeps
        ? "bun install --cwd ui --frozen-lockfile >/dev/null\n"
        : needsRootBun
          ? "bun install --frozen-lockfile >/dev/null\n"
          : "";
  const ffmpegSetup = !needsSubmodules ? "" : `sdk="$w/src-tauri/resources/ffmpeg/sdk"
if [ -z "\${FFMPEG_DIR:-}" ] && [ -f "$w/scripts/fetch-ffmpeg.mjs" ]; then
  if [ -d "$c/src-tauri/resources/ffmpeg/sdk" ] && cmp -s "$c/src-tauri/resources/ffmpeg/pin.json" "$w/src-tauri/resources/ffmpeg/pin.json"; then
    mkdir -p "$sdk" && cp -R "$c/src-tauri/resources/ffmpeg/sdk/." "$sdk/"
  fi
  bun scripts/fetch-ffmpeg.mjs >/dev/null
fi
export PATH="\${FFMPEG_DIR:-$sdk}/bin:$PATH" LD_LIBRARY_PATH="\${FFMPEG_DIR:-$sdk}/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}" DYLD_FALLBACK_LIBRARY_PATH="\${FFMPEG_DIR:-$sdk}/lib"
`;
  const nextestSetup = !needsNextest ? "" : `if ! command -v cargo-nextest >/dev/null 2>&1 && [ -f scripts/farm-test/lib.sh ]; then
  (source scripts/farm-test/lib.sh >/dev/null 2>&1 && ensure_nextest >/dev/null 2>&1) || true
fi
for _nd in "$HOME/.build-farm"/nextest-*; do [ -d "$_nd" ] && PATH="$_nd:$PATH"; done
`;
  return `set -e
${SUBMODULE_LIB}
c=""
for cand in "\${FERRYX_CANONICAL_ROOT:-}" "$HOME/code/ferryx" "$HOME/code/project/ferryx" "$HOME/ferryx"; do
  [ -n "$cand" ] && [ -d "$cand/.git" ] && { c="$cand"; break; }
done
[ -n "$c" ] || { echo "fleet: no canonical ferryx clone found on $(uname -n)" >&2; exit 1; }
w="$(dirname "$c")/ferryx-wt/${slug}"; export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:$PATH"
git -C "$c" cat-file -e "${sha}^{commit}" 2>/dev/null || git -C "$c" fetch -q origin ${sha}
trap 'cd "$HOME" || true; git -C "$c" worktree remove --force "$w" >/dev/null 2>&1 || rm -rf -- "$w"; git -C "$c" worktree prune >/dev/null 2>&1 || true' EXIT
git -C "$c" worktree add -q --detach "$w" ${sha}
cd "$w"
[ ! -f scripts/sccache/ci-profile.sh ] || sh scripts/sccache/ci-profile.sh
${submodSetup}${bunSetup}${ffmpegSetup}${nextestSetup}export PATH CARGO_INCREMENTAL=0
rc=0
${payload}`;
}


// A Xeno CI Mac is empty, so it first gets the canonical clone and the toolchain a build host has.
const xenoSetup = sha => `set -e
git clone -q https://github.com/${REPO}.git "$HOME/code/ferryx"; cd "$HOME/code/ferryx"; git checkout -q --detach ${sha}
. scripts/farm-test/lib.sh; ensure_rustup; ensure_bun; ensure_zig 0.17.0
`;

const stopped = new WeakSet(), xenoRuns = new WeakSet();

// Ends a host run: the whole process group, because bash runs build-remote.sh's trap, which releases
// the host claim, only once the ssh in its foreground is gone. An ssh that bash was just starting
// misses the signal, so it is repeated until the run ends; build-remote.sh shields its trap from that.
// The box CLI has no such shield and gets the signal itself, so once is enough.
function stopHost(p) {
  if (stopped.has(p)) return;
  stopped.add(p);
  const stop = () => {
    try {
      process.kill(-p.pid, "SIGTERM");
    } catch (e) {
      // Already gone; macOS answers EPERM for a group that has only zombies left.
      if (e.code !== "ESRCH" && e.code !== "EPERM") throw e;
    }
  };
  stop();
  if (xenoRuns.has(p)) return;
  const again = setInterval(stop, 1000);
  p.exited.then(() => clearInterval(again));
}

const CRATE_TEST_FLOOR_GB = "4";
export const batchFloor = batch =>
  batch[0]?.kind === "shard" ? HOST_RAM_FLOOR_GB : batch.every(j => j.kind === "cmd") ? CRATE_TEST_FLOOR_GB : HOST_RAM_FLOOR_GB;

export async function onHost(batch, ctx, slug, xeno = false, signal) {
  const work = batch[0].kind === "shard" ? { shards: ctx.shards, index: batch.map(j => j.index) } : { jobs: batch };
  const script = hostScript({ sha: ctx.sha, slug, deadline: ctx.deadline, ...work });
  // Written as it runs, so a stuck host can be looked at.
  mkdirSync(ctx.dir, { recursive: true });
  const log = join(ctx.dir, `host-${slug}.log`);
  let argv = ["bash", join(import.meta.dir, "../build-remote.sh"), "--os", ctx.os, "--no-preflight", slug, "--", "bash", "-c", script];
  if (xeno) {
    // box runs a command over a project folder, so the script is the project.
    const project = join(ctx.dir, slug);
    mkdirSync(project, { recursive: true });
    writeFileSync(join(project, "fleet.sh"), xenoSetup(ctx.sha) + script);
    argv = ["box", "exec", "--path", project, "--project", "ferryx-fleet", "--platform", "ios", "--no-secrets", "--no-session", "--no-save", "--timeout", "120", "--", "bash", "fleet.sh"];
  }
  const floor = batchFloor(batch);
  const p = Bun.spawn(["bash", "-c", 'exec "$@" >"$0" 2>&1', log, ...argv], { env: hostEnv(childEnv, floor), detached: true });
  if (xeno) xenoRuns.add(p);
  ctx.procs?.add(p);
  signal?.addEventListener("abort", () => stopHost(p), { once: true });
  const code = await p.exited, text = readFileSync(log, "utf8");
  ctx.procs?.delete(p);
  const reports = [...text.matchAll(/^FLEET_RESULT (\S+)/gm)].map(m => shardResult(unpack(m[1]), ctx.os));
  for (const m of text.matchAll(/^FLEET_LOG (shard-\d+) (\S+)/gm)) writeFileSync(join(ctx.dir, `host-${slug}-${m[1]}.log`), gunzipSync(Buffer.from(m[2], "base64")));
  // A report decides its job, as on a runner.
  const commands = jobResults(text).map(r => {
    const report = reports.find(s => s.id === r.id);
    return { ...r, ok: report ? report.ok : r.ok, shard: report?.shard };
  });
  const got = [...commands, ...reports.filter(r => !commands.some(c => c.id === r.id))];
  console.log(`fleet: host run ${slug} exit ${code}, ${got.length}/${batch.length} results, log ${log}`);
  const why = text.split(/\r?\n/).findLast(l => /^(fleet|fatal|build-remote|box|error): /.test(l)) ?? `exit ${code}`;
  // 3: no idle host, 4: no roster, 5: claim lost; box exits 2 or 3 when it cannot run at all.
  if (!got.length && (xeno ? code === 2 || code === 3 : code >= 3 && code <= 5)) throw new Error(why);
  if (!got.length && code) console.log(`fleet: ${why}`);
  return got;
}

// Deletes what the run left anywhere and names it: a box still there is a failed run.
async function cleanup(ctx, providers) {
  const leftovers = [];
  for (const provider of providers) {
    try {
      const p = PROVIDERS[provider]();
      const mine = (await p.list()).filter(b => ctx.boxes.get(b.id) === provider || b.name.startsWith(`${NAME_PREFIX}${ctx.tag}-`));
      for (const b of mine) {
        leftovers.push(`${provider} left box ${b.id} behind`);
        await p.destroy(b.id);
      }
      console.log(`fleet: ${provider} lists ${mine.length} box(es) of this run`);
    } catch (e) {
      // A provider that never gave us a box has nothing of ours to leave behind.
      if ([...ctx.boxes.values()].includes(provider)) leftovers.push(`cannot list ${provider}: ${e.message}`);
      else console.log(`fleet: cannot list ${provider}: ${e.message}`);
    }
  }
  if (!ctx.store) return ctx.built ? [...leftovers, `R2 object ${ctx.built.key} cannot be deleted without R2 keys`] : leftovers;
  try {
    const keys = async () => ((await ctx.store.list({ prefix: `${PREFIX}/${ctx.tag}` })).contents ?? []).map(o => o.key);
    for (const key of await keys()) await ctx.store.delete(key);
    const left = await keys();
    console.log(`fleet: R2 lists ${left.length} object(s) under ${PREFIX}/${ctx.tag}`);
    leftovers.push(...left.map(key => `R2 object ${key} was left behind`));
  } catch (e) {
    leftovers.push(`cannot clean R2 under ${PREFIX}/${ctx.tag}: ${e.message}`);
  }
  return leftovers;
}

function report(table, dir) {
  const results = readResults(join(dir, "results"));
  const integration = readResults(join(dir, "results"), "itest");
  const v = verdict(table.jobs, { ...table, leftovers: table.leftovers ?? null, results, integration });
  const state = j => j.kind === "shard" && j.state === "done" && !results.some(r => r.index === j.index) ? "MISSING"
    : j.state === "done" ? (j.ok ? "ok" : "FAILED") : j.state;
  for (const j of table.jobs) console.log(`fleet: ${j.id.padEnd(20)} ${state(j)} ${j.machine ?? "-"} ${j.seconds === undefined ? "-" : `${j.seconds}s`}`);
  for (const m of v.moves) console.log(`fleet: ${m}`);
  for (const p of v.problems) console.log(`fleet: ${p}`);
  for (const u of v.unstable) console.log(`fleet: ${u}`);
  for (const d of table.dropped ?? []) console.log(`fleet: unavailable ${d}`);
  if (v.lib) console.log(`fleet: ${v.lib.total} library tests, ${v.lib.passed} passed, ${v.lib.failed.length} failed, ${v.lib.ignored} ignored`);
  if (v.itests) {
    for (const s of integration.flatMap(r => r.skipped)) console.log(`fleet: skipped ${s.name}: ${s.reason}`);
    const ran = new Set(integration.flatMap(r => r.ran ?? []));
    for (const t of table.targets ?? []) if (!ran.has(t) && NOT_RUN_ON_LINUX[t]) console.log(`fleet: not run ${t}: ${NOT_RUN_ON_LINUX[t]}`);
    console.log(`fleet: ${new Set(integration.flatMap(r => r.tests.map(suiteOf))).size} integration targets, ${ran.size} ran a test, ${integration.reduce((a, r) => a + r.listed, 0)} tests listed, ${v.itests.passed} passed, ${v.itests.failed.length} failed, ${v.itests.ignored} ignored`);
  }
  for (const k of v.knownFailures) console.log(`fleet: ${k}`);
  const passed = v.knownFailures.length ? `PASS with ${v.knownFailures.length} known failures` : "PASS";
  console.log(`fleet: ${table.jobs.length} jobs, wall ${table.wallSeconds}s: ${v.problems.length ? "FAIL" : passed}`);
  return v.problems.length ? 1 : 0;
}

const USAGE = `usage: fleet.mjs [--ref REV] [--os linux|darwin|windows] [--only job,...] [--gha 8] [--hosts 1]
  [--sandboxes e2b,daytona,daytona-alt,freestyle|none] [--xeno 0] [--deadline SEC] [--hedge SEC] [--shards 4]
  [--integration-jobs 8, darwin 1] [--ui-shards 4] [--hub-shards 4] [--daemon-shards 4] [--batch 2] [--host-jobs 3] [--host-shards 8] [--ttl 1800] [--workflow-ref main]
  fleet.mjs verdict RUN_DIR`;

// The smallest value of each numeric option.
const MINIMUM = { gha: 0, hosts: 0, xeno: 0, shards: 1, "integration-jobs": 1, "ui-shards": 1, "hub-shards": 1, "daemon-shards": 1, batch: 1, "host-jobs": 1, "host-shards": 1, ttl: 60, deadline: 1, hedge: 1 };

function badUsage(why) {
  console.error(`fleet: ${why}\n${USAGE}`);
  process.exit(2);
}

async function main() {
  const [mode, ...args] = process.argv.slice(2);
  if (mode === "verdict" && args.length === 1) process.exit(report(JSON.parse(readFileSync(join(args[0], "jobs.json"), "utf8")), args[0]));
  // Used by the runners, which hold the R2 keys the shared sccache already uses.
  if (mode === "put" && args.length === 2) {
    await stage(r2(), ...args);
    const { commit, listSha } = await manifest(args[1]);
    return console.log(`fleet: bundle commit=${commit} listSha=${listSha ?? "unlisted"}`);
  }
  if (mode === "get" && args.length === 2) {
    const res = await fetch(r2().presign(args[0], { method: "GET", expiresIn: 3600 }));
    if (!res.ok) throw new Error(`R2 get ${args[0]} -> ${res.status}`);
    return Bun.write(args[1], res);
  }
  if (mode === "--help" || mode === "-h") return console.log(USAGE);
  const o = { ref: "HEAD", os: "linux", only: "", gha: 8, hosts: -1, xeno: 0, sandboxes: "e2b,daytona,daytona-alt,freestyle", shards: 4, "integration-jobs": 0, "ui-shards": 4, "hub-shards": 4, "daemon-shards": 4, batch: 2, "host-jobs": 3, "host-shards": 8, ttl: 1800, deadline: 0, hedge: 0, "workflow-ref": "main" };
  const a = process.argv.slice(2);
  for (let i = 0; i < a.length; i += 2) {
    const k = a[i].replace(/^--/, "");
    const value = a[i + 1];
    if (!Object.hasOwn(o, k) || value === undefined) badUsage(`bad option ${a[i]}`);
    if (!Object.hasOwn(MINIMUM, k)) { o[k] = value; continue; }
    o[k] = /^\d+$/.test(value) ? Number(value) : NaN;
    if (!(Number.isSafeInteger(o[k]) && o[k] >= MINIMUM[k])) badUsage(`${a[i]} needs an integer of at least ${MINIMUM[k]}, not "${value}"`);
  }
  if (o.hosts < 0) o.hosts = o.os === "linux" ? 1 : 0;
  // Few targets gate on macOS and its bundle holds them compiled, so one runner is enough.
  o["integration-jobs"] ||= o.gha && BUILDER[o.os] ? 1 : 8;
  o.deadline ||= LIMITS[o.os]?.deadline;
  o.hedge ||= LIMITS[o.os]?.hedge;
  const providers = o.os !== "linux" || !o.gha || o.sandboxes === "none" ? [] : o.sandboxes.split(",");
  const unknown = providers.filter(p => !PROVIDERS[p]);
  if (unknown.length || !RUNNER[o.os]) { console.error(`fleet: unknown ${unknown.join(",") || o.os}`); process.exit(2); }
  childEnv = { ...process.env };
  loadKeys();
  const sha = await sh(["git", "rev-parse", "--verify", `${o.ref}^{commit}`]);
  if (!(await sh(["git", "branch", "-r", "--contains", sha]))) throw new Error(`${sha} is not pushed`);
  const tree = (await sh(["git", "ls-tree", "-r", "--name-only", sha, "crates"])).split("\n");
  const blobs = new Map();
  for (const f of (await sh(["git", "grep", "-lE", "#\\[(tokio::)?test", sha, "--", "crates"], false)).split("\n")) blobs.set(f.slice(sha.length + 1), "#[test]");
  const crates = testedCrates(tree, f => blobs.get(f) ?? "");
  const jobs = select(jobList({ os: o.os, shards: o.shards, crates, gha: o.gha > 0, integration: o["integration-jobs"], uiShards: o["ui-shards"], hubShards: o["hub-shards"], daemonShards: o["daemon-shards"] }), o.only);
  const tag = `fleet-${Date.now().toString(36)}`, dir = join(homedir(), ".cache/test-fleet", tag);
  mkdirSync(join(dir, "results"), { recursive: true });
  const ctx = { sha, os: o.os, shards: o.shards, dir, tag, ttl: o.ttl, deadline: o.deadline, workflowRef: o["workflow-ref"], seq: 0, boxes: new Map(), leftovers: [], sandboxRuns: new Set(), procs: new Set(), signals: new EventEmitter() };
  const needsBundle = jobs.some(j => j.kind === "build");
  let unusable;
  // A runner puts the bundle into R2 even without a sandbox lane, so the cleanup needs the store.
  if (needsBundle) {
    try {
      ctx.store = r2();
    } catch (e) {
      unusable = `sandboxes: ${e.message}`;
      console.log(`fleet: ${unusable}`);
    }
  }

  // Seconds without a heartbeat after which a lane is lost. A runner answers through GitHub every
  // 30 s. The sandbox runner watches its box itself and ssh keepalives end a dead host, so for
  // those two this only bounds a machine that never comes back.
  const silence = { gha: 600, "gha-shard": 600, sandbox: o.ttl + 600, host: 3 * 3600 };
  // A second bundle build starts after --hedge and any job past --deadline is lost (see LIMITS). A
  // shard run only downloads and tests, so it gets a quarter of that per shard. A run GitHub keeps
  // queued for two hours is given up too. A sandbox box ends itself at --ttl.
  const limits = { gha: { deadline: o.deadline, hedge: o.hedge, queue: 7200 }, "gha-shard": { deadline: o.deadline / 4, queue: 7200 }, host: { deadline: o.deadline } };
  // After a signal nothing new starts; the handler ends the process once everything is deleted.
  const lane = (cls, name, run, extra) => ({ cls, name, silence: silence[cls] * 1000, ...Object.fromEntries(Object.entries(limits[cls] ?? {}).map(([k, v]) => [k, v * 1000])), run: (batch, alive, signal) => (ctx.stopping ? new Promise(() => {}) : run(batch, alive, signal)), renew: cls.startsWith("gha"), ...extra });
  const host = (name, xeno) => {
    const share = xeno || o.os !== "linux" ? o["host-shards"] : 0;
    return lane("host", name, (batch, alive, signal) => {
      const slug = `${tag}-h${++ctx.seq}`;
      alive(`host:${slug}`);
      return onHost(batch, ctx, slug, xeno, signal);
    }, { share });
  };
  const clock = pausableClock();
  if (o.gha) {
    ctx.gh = github({ repo: REPO, token: await sh(["gh", "auth", "token"]) });
    ctx.gh.events.on("pause", clock.pause).on("resume", clock.resume);
    ctx.watcher = runWatcher(ctx.gh, { ref: ctx.workflowRef, since: Date.now() - 60_000 });
  }
  const lanes = [
    ...Array.from({ length: o.hosts }, (_, n) => host(`host-${n}`, false)),
    ...Array.from({ length: o.os === "darwin" ? o.xeno : 0 }, (_, n) => host(`xeno-${n}`, true)),
    ...(ctx.store ? providers.map(p => lane("sandbox", p, (batch, alive) => onSandbox(p, batch, ctx, alive))) : []),
    // Gate commands are not limited: there is one of each.
    // One more than that for the second copy of an overdue build.
    ...(o.gha ? Array.from({ length: jobs.filter(j => j.kind !== "shard").length + 1 }, (_, n) => lane("gha", `gha-job-${n}`, (batch, alive, signal) => onGha(batch, ctx, alive, signal))) : []),
    ...Array.from({ length: needsBundle ? o.gha : 0 }, (_, n) => lane("gha-shard", `gha-shards-${n}`, (batch, alive, signal) => onGhaShards(batch, ctx, alive, signal))),
  ];

  const started = Date.now();
  // What the verdict holds the run to, taken from the request and the revision, not from the jobs.
  const groups = o.only ? o.only.split(",") : o.os === "linux" ? [...Object.keys(GATE), "crates", "integration", "lib"] : ["integration", "lib"];
  // Off Linux only what gates on that OS runs, so the Linux run is the one held to every target.
  const integrationRs = o.os === "linux" ? await sh(["git", "show", `${sha}:src-tauri/tests/integration.rs`], false) : "";
  const targets = o.os !== "linux" ? [] : testTargets((await sh(["git", "ls-tree", "-r", "--name-only", sha, "src-tauri/tests"])).split("\n"), await sh(["git", "show", `${sha}:src-tauri/Cargo.toml`]), integrationRs);
  const table = { sha, os: o.os, shards: o.shards, groups, targets, jobs };
  let files = 0;
  const record = results => {
    for (const r of results) if (r.built) ctx.built = r.built;
    for (const r of results) if (r.shard) writeFileSync(join(dir, "results", `${files++}-${r.shard.kind === "integration" ? "itest" : "shard"}-${r.shard.index}.json`), JSON.stringify(r.shard));
    table.wallSeconds = Math.round((Date.now() - started) / 1000);
    writeFileSync(join(dir, "jobs.json"), JSON.stringify(table, null, 2));
  };
  // Stops what is still out there: on a signal, and at the end for lanes given up on.
  const halt = async (signal, limit) => {
    const hosts = [...ctx.procs];
    hosts.forEach(stopHost);
    ctx.signals.emit(signal, signal);
    // Releasing a claim is quick, but it may also have a codespace to stop.
    await Promise.race([Promise.all(hosts.map(p => p.exited)), Bun.sleep(60_000)]);
    await Promise.allSettled(ctx.sandboxRuns);
    return cancelRuns(ctx, limit);
  };
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.on(signal, () => {
      // A closing terminal can send SIGHUP twice, which is nobody asking again.
      if (ctx.stopping && signal !== "SIGHUP") {
        console.log(`fleet: stopped before the cleanup of ${tag} ended`);
        process.exit(130);
      }
      ctx.stopping ??= (async () => {
        const left = await halt(signal, 30_000);
        for (const p of [...left, ...(await cleanup(ctx, providers))]) console.log(`fleet: ${p}`);
        process.exit(130);
      })();
    });
  }
  console.log(`fleet: ${sha.slice(0, 9)} ${o.os}, ${jobs.length} jobs, run directory ${dir}`);
  record([]);
  table.dropped = await dispatch(jobs, lanes, { options: { batch: o.batch, hostJobs: o["host-jobs"], seconds: SECONDS }, record, timer: clock.timer, ticker: timeout });
  // The signal handler ends the process.
  if (ctx.stopping) await ctx.stopping;
  if (unusable) table.dropped.push(unusable);
  const left = await halt("SIGTERM");
  table.leftovers = [...ctx.leftovers, ...left, ...(await cleanup(ctx, providers))];
  record([]);
  if (ctx.gh) console.log(`fleet: ${ctx.gh.requests} GitHub API requests`);
  process.exit(report(table, dir));
}

if (import.meta.main) await main();
