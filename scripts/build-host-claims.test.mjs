import assert from "node:assert/strict";
import test from "node:test";
import { spawn, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, watch, writeFileSync, utimesSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPTS = dirname(fileURLToPath(import.meta.url));
const LIB = join(SCRIPTS, "lib/build-host-claims.sh");

// Every case runs against a private lock directory. The real
// /tmp/ferryx-build-host-locks is never read or written by this suite.
function sandbox(t) {
  const root = mkdtempSync(join(tmpdir(), "fx-claim-"));
  const dir = join(root, "locks");
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return { root, dir };
}

function run(dir, script, extraEnv = {}) {
  return new Promise(resolve => {
    const child = spawn("bash", ["-c", `set -u\n. "${LIB}"\n${script}`, "fx"], {
      env: { ...process.env, FERRYX_BUILD_LOCKDIR: dir, LC_ALL: "C", ...extraEnv },
    });
    let out = "", err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, out, err }));
  });
}

// Above the largest pid any supported kernel can allocate (Linux 2^22-1, macOS 99998).
const DEAD_PID = 4194305;
const legacyPayload = (kind, val) => `${kind} ${val}\n`;

const sq = s => `'${s.replace(/'/g, `'\\''`)}'`;
const live = `pid ${process.pid}`;

test("legacy until-lease written by an old picker is honoured as held", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "h1"), legacyPayload("until", Math.floor(Date.now() / 1000) + 600));
  const r = await run(dir, 'fx_claim_acquire h1 "pid $$"');
  assert.equal(r.code, 2);
  assert.equal(readFileSync(join(dir, "h1"), "utf8").startsWith("until "), true);
});

test("legacy live pid-lease written by an old picker is honoured as held", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "h2"), legacyPayload("pid", process.pid));
  const r = await run(dir, 'fx_claim_acquire h2 "until 1"');
  assert.equal(r.code, 2);
  assert.equal(readFileSync(join(dir, "h2"), "utf8"), legacyPayload("pid", process.pid));
});

test("a claim this code writes is read as held by the legacy picker reader", async t => {
  const { dir } = sandbox(t);
  const own = await run(dir, `fx_claim_acquire h3 ${sq(live)} && cat "$(fx_lockdir)/h3"`);
  assert.equal(own.code, 0);
  assert.match(own.out.trim(), /^pid \d+$/, "claim file must stay two-field legacy shape");
  const legacyReader = `
    lock=${JSON.stringify(join(dir, "h3"))}
    claimed() {
      local kind val; [ -f "$1" ] || return 1; read -r kind val < "$1" || return 1
      case "$kind" in
        pid) kill -0 "$val" 2>/dev/null ;;
        until) [ "$(date +%s)" -lt "$val" ] ;;
        *) return 1 ;;
      esac
    }
    claimed "$lock"`;
  const legacy = await new Promise(resolve => {
    const child = spawn("bash", ["-c", legacyReader]);
    child.on("close", code => resolve(code));
  });
  assert.equal(legacy, 0, "legacy reader must see the new claim as held");
});

test("legacy rm -f release still clears a claim this code wrote", async t => {
  const { dir } = sandbox(t);
  await run(dir, `fx_claim_acquire h4 ${sq(live)}`);
  assert.equal(existsSync(join(dir, "h4")), true);
  await new Promise(resolve => {
    const child = spawn("bash", ["-c", `rm -f ${JSON.stringify(join(dir, "h4"))}`]);
    child.on("close", resolve);
  });
  assert.equal(existsSync(join(dir, "h4")), false);
  const again = await run(dir, `fx_claim_acquire h4 ${sq(live)}`);
  assert.equal(again.code, 0, "a legacy-released host must be acquirable again");
});

test("concurrent acquirers produce exactly one winner", async t => {
  const { dir } = sandbox(t);
  const results = await Promise.all(Array.from({ length: 12 }, () =>
    run(dir, `fx_claim_acquire racer ${sq(live)} || { [ $? -eq 2 ] && echo held; }`)));
  const winners = results.filter(r => r.code === 0 && r.out.trim() === "");
  assert.equal(winners.length, 1);
  assert.match(readFileSync(join(dir, "racer"), "utf8").trim(), /^pid \d+$/);
});

test("an unreadable or truncated claim is held, never free", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "trunc"), "");
  writeFileSync(join(dir, "garbage"), "not-a-claim\n");
  writeFileSync(join(dir, "badnum"), "until later\n");
  mkdirSync(join(dir, "adir"));
  for (const host of ["trunc", "garbage", "badnum", "adir"]) {
    const r = await run(dir, `fx_claim_acquire ${host} "pid $$"`);
    assert.equal(r.code, 2, `${host} must read as held`);
  }
  assert.equal(readFileSync(join(dir, "trunc"), "utf8"), "");
  assert.equal(readFileSync(join(dir, "garbage"), "utf8"), "not-a-claim\n");
});

test("release refuses a live claim owned by another pid", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "mine"), legacyPayload("pid", process.pid));
  const r = await run(dir, 'fx_claim_release mine $$');
  assert.equal(r.code, 5);
  assert.equal(existsSync(join(dir, "mine")), true);
});

test("release of an own pid claim succeeds once and is idempotent", async t => {
  const { dir } = sandbox(t);
  const first = await run(dir, 'fx_claim_acquire own "pid $$"; fx_claim_release own $$');
  assert.equal(first.code, 0);
  assert.equal(existsSync(join(dir, "own")), false);
  const second = await run(dir, "fx_claim_release own $$");
  assert.equal(second.code, 0);
});

test("release clears a stale legacy lease left by an interrupted run", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "stale"), legacyPayload("until", Math.floor(Date.now() / 1000) - 5));
  const r = await run(dir, "fx_claim_release stale -");
  assert.equal(r.code, 0);
  assert.equal(existsSync(join(dir, "stale")), false);
});

test("release never removes a live legacy pid claim, even when it owns the name", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "foreign"), legacyPayload("pid", process.pid));
  const r = await run(dir, "fx_claim_release foreign - --force");
  assert.equal(r.code, 5);
  assert.equal(existsSync(join(dir, "foreign")), true);
});

test("--force never removes a claim this process does not own", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "junk"), "junk\n");
  const plain = await run(dir, "fx_claim_release junk -");
  assert.equal(plain.code, 5);
  assert.equal(existsSync(join(dir, "junk")), true);
  const forced = await run(dir, "fx_claim_release junk - --force");
  assert.equal(forced.code, 5, "--force must not widen a release");
  assert.equal(readFileSync(join(dir, "junk"), "utf8"), "junk\n");
});

// A parseable-but-unreadable claim becomes reapable on the grace timer instead of
// being force-deleted: the timer is evidence that nothing is using the host, and
// --force is not. An acquire is the only caller that wants the host enough to reap.
test("a malformed claim is reaped by acquire after the grace window, never by release", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "junk2"), "junk\n");
  const refused = await run(dir, `fx_claim_release junk2 - --force`);
  assert.equal(refused.code, 5);
  const young = await run(dir, `fx_claim_acquire junk2 ${sq(live)}`);
  assert.equal(young.code, 2, "a young unreadable claim is held");
  const aged = await run(dir, `fx_claim_acquire junk2 ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(aged.code, 0, "past the grace window the host is reapable again");
  // The writer terminates a claim with a newline (`printf '%s\n' "$payload" >"$tmp"`); the reader
  // tolerates its absence so an old truncating writer still parses. Both shapes are the format, so
  // this file - written by the acquire above - must be accepted with or without the final newline.
  assert.match(readFileSync(join(dir, "junk2"), "utf8"), /^pid \d+\n?$/);
});

// Only a wall-clock lease has an end that is a fact. A dead owner's pid claim does
// not, because its remote command may still be running - so release refuses it and
// leaves reaping to an acquire that actually wants the host.
test("ownerless release refuses a stale pid claim and clears only an expired lease", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "deadpid"), legacyPayload("pid", DEAD_PID));
  const stale = await run(dir, "fx_claim_release deadpid -", { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(stale.code, 5, "a stale pid claim is not a release target");
  assert.equal(readFileSync(join(dir, "deadpid"), "utf8"), legacyPayload("pid", DEAD_PID));
  const absent = await run(dir, "fx_claim_release expired -");
  assert.equal(absent.code, 0, "nothing to release is not a failure");
  writeFileSync(join(dir, "expired"), legacyPayload("until", Math.floor(Date.now() / 1000) - 1));
  const cleared = await run(dir, "fx_claim_release expired -");
  assert.equal(cleared.code, 0);
  assert.equal(existsSync(join(dir, "expired")), false);
});

test("a live lease is never cleared by an ownerless release, expired or not", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  const future = Math.floor(Date.now() / 1000) + 3600;
  writeFileSync(join(dir, "held"), legacyPayload("until", future));
  const r = await run(dir, "fx_claim_release held -");
  assert.equal(r.code, 5);
  assert.equal(readFileSync(join(dir, "held"), "utf8"), legacyPayload("until", future));
});

test("release refuses host names that would escape the lock directory", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  const sentinel = join(dir, "sentinel");
  writeFileSync(sentinel, "");
  for (const host of ["../etc/passwd", "a/b", ".", "..", "-rf", "HOST", "h*"]) {
    const r = await run(dir, `fx_claim_release ${JSON.stringify(host)} - --force`);
    assert.equal(r.code, 1, `${host} must be refused`);
  }
  assert.equal(existsSync(sentinel), true);
});

test("the pre-flight ownership check rejects a claim a legacy picker replaced", async t => {
  const { dir } = sandbox(t);
  const owned = await run(dir, `fx_claim_acquire own2 ${sq(live)}; fx_claim_owned_by own2 ${process.pid}`);
  assert.equal(owned.code, 0);
  const stolen = await run(dir, 'fx_claim_owned_by own2 1');
  assert.equal(stolen.code, 1, "another owner must not pass the check");
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "legacy"), legacyPayload("until", Math.floor(Date.now() / 1000) + 600));
  const legacyUntil = await run(dir, `fx_claim_owned_by legacy ${process.pid}`);
  assert.equal(legacyUntil.code, 1, "a lease we did not write is not ours");
});

test("a stale pid claim is reapable and a live one is not", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "dead"), legacyPayload("pid", DEAD_PID));
  const reaped = await run(dir, `fx_claim_acquire dead ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(reaped.code, 0);
  const holder = await run(dir, `fx_claim_acquire live ${sq(live)}; cat "$(fx_lockdir)/live"`);
  assert.equal(holder.code, 0);
  const blocked = await run(dir, `fx_claim_acquire live ${sq(live)}`);
  assert.equal(blocked.code, 2);
});

test("quoted argv survives a remote shell round trip word for word", async t => {
  const { dir } = sandbox(t);
  const words = ["cargo", "test", "a b", "semi;colon", "$(id)", "`id`", "*", "a'b", 'a"b', "back\\slash", "", "-n", "&&"];
  const script = [
    `q=$(fx_quote_argv ${words.map(sq).join(" ")})`,
    `eval "set -- $q"`,
    `printf '%s\\0' "$@"`,
  ].join("\n");
  const r = await run(dir, script);
  assert.equal(r.code, 0);
  assert.deepEqual(r.out.split("\0").slice(0, -1), words);
});

test("a claim written without a trailing newline still parses", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "nonl"), live);
  const held = await run(dir, 'fx_claim_acquire nonl "until 1"');
  assert.equal(held.code, 2);
  writeFileSync(join(dir, "nonl"), `pid ${DEAD_PID}`);
  const reaped = await run(dir, `fx_claim_acquire nonl ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(reaped.code, 0);
});

test("a pid claim whose owner just died is held for the grace window", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "killed"), legacyPayload("pid", DEAD_PID));
  const fresh = await run(dir, `fx_claim_acquire killed ${sq(live)}`);
  assert.equal(fresh.code, 2, "a freshly dead owner may still have a remote command running");
  const expired = await run(dir, `fx_claim_acquire killed ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(expired.code, 0, "with the grace window closed the host is reapable again");
});

test("no-owner release never clears a live lease it did not write", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  const future = Math.floor(Date.now() / 1000) + 3600;
  writeFileSync(join(dir, "lease"), legacyPayload("until", future));
  for (const force of ["-", "- --force"]) {
    const r = await run(dir, `fx_claim_release lease ${force}`);
    assert.equal(r.code, 5, `no-owner release must refuse a live lease (${force})`);
    assert.equal(readFileSync(join(dir, "lease"), "utf8"), legacyPayload("until", future));
  }
});

// A lease names no process, so without its epoch the session that took it could only wait
// it out. The epoch the picker printed is the token: it ends exactly that lease, and a
// different epoch - another session's lease on the same name - is still refused.
test("a live lease is released by its own epoch and refused for any other", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  const future = Math.floor(Date.now() / 1000) + 3600;
  writeFileSync(join(dir, "lease"), legacyPayload("until", future));
  const wrong = await run(dir, `fx_claim_release lease - ${future + 1}`);
  assert.equal(wrong.code, 5, "another lease's epoch is a refusal");
  assert.equal(readFileSync(join(dir, "lease"), "utf8"), legacyPayload("until", future));
  writeFileSync(join(dir, "pidclaim"), legacyPayload("pid", process.pid));
  const pid = await run(dir, `fx_claim_release pidclaim - ${process.pid}`);
  assert.equal(pid.code, 5, "an epoch never matches a pid claim");
  assert.equal(existsSync(join(dir, "pidclaim")), true);
  const own = await run(dir, `fx_claim_release lease - ${future}`);
  assert.equal(own.code, 0);
  assert.equal(existsSync(join(dir, "lease")), false);
  const again = await run(dir, `fx_claim_release lease - ${future}`);
  assert.equal(again.code, 0, "releasing a lease that is already gone is not an error");
});

// Not a fix: a legacy writer's check-then-truncate cannot be made safe from this
// side. The best available property is that the overwrite is *detected* before
// the build starts, so a second run fails closed instead of sharing the host.
test("a legacy truncating write over this code's claim is detected, not prevented", async t => {
  const { dir } = sandbox(t);
  const r = await run(dir, [
    `fx_claim_acquire taken ${sq(live)}`,
    `printf 'until %s\\n' $(( $(date +%s) + 600 )) > "$(fx_lockdir)/taken"`,
    `fx_claim_owned_by taken ${process.pid} && echo still-ours || echo taken-over`,
  ].join("\n"));
  assert.equal(r.out.trim(), "taken-over", "the overwrite must be visible to the ownership check");
  assert.equal(readFileSync(join(dir, "taken"), "utf8").startsWith("until "), true);
});

test("marker status takes the last marker and stays empty when none is sent", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "ok"), "log line\n__FERRYX_EXIT__0\n");
  writeFileSync(join(dir, "fail"), "boom\n__FERRYX_EXIT__7\n");
  writeFileSync(join(dir, "none"), "boom\n");
  writeFileSync(join(dir, "spoof"), "__FERRYX_EXIT__0\n__FERRYX_EXIT__3\n");
  writeFileSync(join(dir, "crlf"), "__FERRYX_EXIT__4\r\n");
  assert.equal((await run(dir, `fx_marker_status ${JSON.stringify(join(dir, "ok"))}`)).out.trim(), "0");
  assert.equal((await run(dir, `fx_marker_status ${JSON.stringify(join(dir, "fail"))}`)).out.trim(), "7");
  assert.equal((await run(dir, `fx_marker_status ${JSON.stringify(join(dir, "none"))}`)).out.trim(), "");
  assert.equal((await run(dir, `fx_marker_status ${JSON.stringify(join(dir, "spoof"))}`)).out.trim(), "3");
  assert.equal((await run(dir, `fx_marker_status ${JSON.stringify(join(dir, "crlf"))}`)).out.trim(), "");
  assert.equal((await run(dir, `fx_marker_status ${JSON.stringify(join(dir, "absent"))}`)).out.trim(), "");
});

test("marker stripping leaves no marker line and keeps real output", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  const f = join(dir, "mix");
  writeFileSync(f, "compiling\n__FERRYX_EXIT__2\ndone\n");
  const r = await run(dir, `sed '/^__FERRYX_EXIT__[0-9][0-9]*$/d' ${JSON.stringify(f)}`);
  assert.equal(r.out, "compiling\ndone\n");
});

// --- compare-and-remove -------------------------------------------------------

// The restore branch of fx_claim_detach: when the file that was renamed away no
// longer satisfies the predicate, it goes back under its own name byte for byte.
// This is what keeps a release from discarding a claim a concurrent run installed.
test("a detach whose predicate fails puts the claim back unchanged", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  const bytes = legacyPayload("pid", process.pid);
  writeFileSync(join(dir, "restore"), bytes);
  const r = await run(dir, [
    `fx_claim_guard restore && fx_claim_detach restore fx_claim_owned_file 1; rc=$?`,
    `fx_claim_unguard restore; echo "rc=$rc"`,
  ].join("\n"));
  assert.match(r.out, /rc=1/, "a claim owned by another pid is not removed");
  assert.equal(readFileSync(join(dir, "restore"), "utf8"), bytes, "bytes survive the failed compare");
  assert.equal(existsSync(join(dir, ".restore.guard")), false, "the guard is dropped");
  assert.deepEqual(readdirSync(dir).filter(n => n.includes(".restore.tomb")), [],
    "no tombstone is left behind");
});

test("a reap of a stale claim has exactly one winner and leaves no guard or tombstone", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "reaped"), legacyPayload("pid", DEAD_PID));
  // Every contender installs the same live owner, so only the stale-reap decision
  // can let one through: a second winner would mean the reap dropped a claim.
  const results = await Promise.all(Array.from({ length: 16 }, () =>
    run(dir, `fx_claim_acquire reaped ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" })));
  const winners = results.filter(r => r.code === 0);
  assert.equal(winners.length, 1, "one reap wins, the rest see the installed claim");
  results.filter(r => r.code !== 0).forEach(r => assert.equal(r.code, 2));
  assert.match(readFileSync(join(dir, "reaped"), "utf8").trim(), /^pid \d+$/);
  const leftovers = readdirSync(dir).filter(n => n.startsWith(".reaped"));
  assert.deepEqual(leftovers, [], "guard and tombstone names are cleaned up");
});

test("release and acquire racing on one host never lose the installed claim", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  // Owner releases its own claim while other runs acquire the same name. Whatever
  // the interleaving, the name must hold a well-formed claim or be absent - never a
  // half-written file, and never a claim whose owner was told it still holds it.
  const script = `
    fx_claim_acquire racer "pid $$" >/dev/null 2>&1
    fx_claim_release racer $$ >/dev/null 2>&1; echo "rel=$?"`;
  const rounds = Array.from({ length: 10 }, () => run(dir, script));
  const contenders = Array.from({ length: 10 }, (_, i) =>
    run(dir, `fx_claim_acquire racer "pid ${2000 + i}" >/dev/null 2>&1; echo "acq=$?"`));
  const all = await Promise.all([...rounds, ...contenders]);
  // Each contender echoes exactly one exit code; `echo` adds the newline, which is not part of it.
  all.forEach(r => assert.match(r.out.trim(), /^(rel|acq)=\d$/, "each contender reports one exit code"));
  if (existsSync(join(dir, "racer"))) {
    assert.match(readFileSync(join(dir, "racer"), "utf8").trim(), /^(pid \d+|until \d+)$/);
  }
  // Every run ended normally, so no guard, copy of one, breaker or tombstone is left.
  assert.deepEqual(readdirSync(dir).filter(n => n.startsWith(".racer")), []);
});

// The interleavings behind a guard left installed by the race above, step by step: the holder
// drops its guard while this run is deciding whether it is abandoned, and another run takes
// the name. That run releases at the liveness check, which is where this run stands at that
// moment, so it must still find its own guard there.
for (const [when, firstLook] of [
  ["before its pid is read", `
    eval "real_$(declare -f fx_guard_pid)"
    fx_guard_pid() {
      [ -e "$g.seen" ] || { : >"$g.seen"; takeover; return 0; }
      real_fx_guard_pid "$1"
    }`],
  ["before its pid is checked", ""],
]) {
  test(`a guard taken over ${when} stays its holder's to drop`, async t => {
    const { dir } = sandbox(t);
    mkdirSync(dir, { recursive: true });
    const guard = join(dir, ".raced.guard");
    writeFileSync(guard, `${DEAD_PID}\n`);
    const r = await run(dir, `
    g=${sq(guard)}
    takeover() { rm -f "$g"; printf '%s\\n' ${process.pid} >"$g"; }
    eval "real_$(declare -f fx_pid_alive)"
    fx_pid_alive() {
      case "$1" in
        ${DEAD_PID}) takeover; return 1 ;;
        ${process.pid}) # it releases once, and keeps running
          [ -n "\${released:-}" ] || { released=1; [ "$(fx_guard_pid "$g")" != "$1" ] || rm -f "$g"; }
          return 0 ;;
      esac
      real_fx_pid_alive "$1"
    }${firstLook}
    fx_claim_guard raced; echo "rc=$?"
    rm -f "$g.seen"`);
    assert.equal(r.out.trim(), "rc=1", "the other run holds the guard");
    assert.deepEqual(readdirSync(dir), [], "the guard its holder dropped does not come back");
  });
}

test("a breaker that died does not wedge the guard", async t => {
  const { dir } = sandbox(t);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, ".stuck.guard"), `${DEAD_PID}\n`);
  writeFileSync(join(dir, `.stuck.guard.break-${DEAD_PID}`), `${DEAD_PID}\n`);
  const r = await run(dir, "fx_claim_guard stuck && fx_claim_unguard stuck");
  assert.equal(r.code, 0);
  assert.deepEqual(readdirSync(dir), []);
});

// ln(1) reports success when its second argument is an existing directory, linking
// *inside* it. Without an explicit existence check a stray directory in the lock dir
// would read as a host this run had just acquired.
test("a directory where a claim name belongs is held, and nothing is linked into it", async t => {
  const { dir } = sandbox(t);
  mkdirSync(join(dir, "adir"), { recursive: true });
  const r = await run(dir, `fx_claim_acquire adir ${sq(live)}`);
  assert.equal(r.code, 2, "a directory claim is unparsable, so it is held");
  assert.deepEqual(readdirSync(join(dir, "adir")), [], "no claim is written inside it");
});

// The guard only has to serialise the reap path, so it is exercised through a stale
// claim: a live writer stops the reap, and a writer that is gone is taken over.
test("a guard held by a live writer blocks the reap; an abandoned one is taken over", async t => {
  const { dir } = sandbox(t);
  mkdirSync(join(dir, ".guarded.guard"), { recursive: true });
  writeFileSync(join(dir, ".guarded.guard", "pid"), `${process.pid}\n`);
  writeFileSync(join(dir, "guarded"), legacyPayload("pid", DEAD_PID));
  const blocked = await run(dir, `fx_claim_acquire guarded ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(blocked.code, 2, "a live guard stops the reap");
  assert.equal(readFileSync(join(dir, "guarded"), "utf8"), legacyPayload("pid", DEAD_PID));
  assert.equal(readFileSync(join(dir, ".guarded.guard", "pid"), "utf8"), `${process.pid}\n`,
    "a live guard is never broken");
});

// The pre-repair code wrote the guard as a directory holding a `pid` child, and a
// claim as an unconditional rm target. A tree upgraded mid-run can hold both.
test("an abandoned directory-layout guard is cleared so it cannot wedge a host", async t => {
  const { dir } = sandbox(t);
  mkdirSync(join(dir, ".old.guard"), { recursive: true });
  writeFileSync(join(dir, ".old.guard", "pid"), `${DEAD_PID}\n`);
  writeFileSync(join(dir, "old"), legacyPayload("pid", DEAD_PID));
  const r = await run(dir, `fx_claim_acquire old ${sq(live)}`, { FERRYX_BUILD_CLAIM_GRACE: "0" });
  assert.equal(r.code, 0, "the stale claim is reapable once the guard is abandoned");
  assert.equal(existsSync(join(dir, ".old.guard")), false, "the abandoned guard is removed");
  assert.match(readFileSync(join(dir, "old"), "utf8").trim(), /^pid \d+$/);
});

// The picker maps the library's three outcomes onto its own exit codes, and phase G
// of the runbook runs exactly this command. A wrong mapping turns "not ours" into
// "bad host name" and invites a retry that shares the machine.
test("picker --release maps each library outcome to its documented exit code", async t => {
  const { root, dir } = sandbox(t);
  const scripts = join(root, "scripts");
  mkdirSync(join(scripts, "lib"), { recursive: true });
  copyFileSync(LIB, join(scripts, "lib", "build-host-claims.sh"));
  copyFileSync(join(SCRIPTS, "pick-build-host.sh"), join(scripts, "pick-build-host.sh"));
  chmodSync(join(scripts, "pick-build-host.sh"), 0o755);
  const invoke = (args, extraEnv = {}) => new Promise(resolve => {
    const child = spawn("bash", [join(scripts, "pick-build-host.sh"), ...args], {
      env: {
        ...process.env,
        FERRYX_BUILD_LOCKDIR: dir,
        FERRYX_BUILD_HOSTS_FILE: join(root, "roster"),
        FERRYX_BUILD_CLAIM_GRACE: "0",
        LC_ALL: "C",
        ...extraEnv,
      },
    });
    let err = "";
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, err }));
  });
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "mine"), legacyPayload("pid", process.pid));
  const other = await invoke(["--release", "mine"], { FERRYX_BUILD_OWNER_PID: "1" });
  assert.equal(other.code, 5, "another pid's claim is a refusal, not a usage error");
  assert.equal(existsSync(join(dir, "mine")), true);
  writeFileSync(join(dir, "own"), legacyPayload("pid", 4242));
  const ok = await invoke(["--release", "own"], { FERRYX_BUILD_OWNER_PID: "4242" });
  assert.equal(ok.code, 0);
  assert.equal(existsSync(join(dir, "own")), false);
  const absent = await invoke(["--release", "nothing-here"]);
  assert.equal(absent.code, 0, "releasing a free host is not an error");
  for (const bad of ["../etc/passwd", "a/b", "-rf", "HOST", "."]) {
    const r = await invoke(["--release", bad], { FERRYX_BUILD_OWNER_PID: "4242" });
    assert.equal(r.code, 2, `${bad} is a usage error`);
  }
  const noarg = await invoke(["--release"]);
  assert.equal(noarg.code, 2);
  const future = Math.floor(Date.now() / 1000) + 3600;
  writeFileSync(join(dir, "leased"), legacyPayload("until", future));
  const bare = await invoke(["--release", "leased"]);
  assert.equal(bare.code, 5, "a live lease without its epoch stays held");
  assert.match(bare.err, /--lease <epoch>/, "the refusal names the way to release a lease");
  const badLease = await invoke(["--release", "leased", "--lease", "soon"]);
  assert.equal(badLease.code, 2, "a non-numeric epoch is a usage error");
  const mine = await invoke(["--release", "leased", "--lease", String(future)]);
  assert.equal(mine.code, 0);
  assert.equal(existsSync(join(dir, "leased")), false);
});

// --- build-remote.sh, end to end over stub transports -------------------------

// build-remote.sh reads its sccache step from scripts/sccache. These stand-ins report a ready
// host and pass the command's status through, so no test installs sccache on this machine.
function stubSccache(scripts) {
  mkdirSync(join(scripts, "sccache"), { recursive: true });
  for (const f of ["install-host.sh", "sccache-wrap", "s3.toml"]) writeFileSync(join(scripts, "sccache", f), "");
  writeFileSync(join(scripts, "sccache", "ensure-host.sh"), "echo __FERRYX_SCCACHE_READY__\n");
  writeFileSync(join(scripts, "sccache", "build-env.sh"), 'fx_scc_report() { exit "$1"; }\n');
}

// A private copy of the real build-remote.sh, with the roster-reading picker and
// the ssh binary replaced by stubs. Nothing here reaches a network or a real host:
// the claim library under test is the shipped one.
function remoteSandbox(t, mode) {
  const { root, dir } = sandbox(t);
  const scripts = join(root, "scripts");
  const bin = join(root, "bin");
  mkdirSync(join(scripts, "lib"), { recursive: true });
  mkdirSync(bin, { recursive: true });
  copyFileSync(LIB, join(scripts, "lib", "build-host-claims.sh"));
  writeFileSync(join(scripts, "lib", "prune-shared-target.sh"), "");
  stubSccache(scripts);
  copyFileSync(join(SCRIPTS, "build-remote.sh"), join(scripts, "build-remote.sh"));
  for (const f of ["test-env.sh", "test-inputs.txt"]) copyFileSync(join(SCRIPTS, "lib", f), join(scripts, "lib", f));
  chmodSync(join(scripts, "build-remote.sh"), 0o755);
  writeFileSync(join(scripts, "pick-build-host.sh"), [
    "#!/usr/bin/env bash",
    "set -u",
    `HERE=$(cd "$(dirname "$0")" && pwd)`,
    ". \"$HERE/lib/build-host-claims.sh\"",
    '[ -n "${FERRYX_BUILD_OWNER_PID:-}" ] || exit 1',
    '[ -z "${STUBARGS:-}" ] || echo "args:$*" > "$STUBARGS"',
    `fx_claim_acquire "\${STUBCLAIM:-stubhost}" "pid $FERRYX_BUILD_OWNER_PID" || exit 3`,
    `echo stubhost`,
  ].join("\n"));
  chmodSync(join(scripts, "pick-build-host.sh"), 0o755);
  const roster = join(root, "roster");
  writeFileSync(roster, "stubhost ssh-unix stub-target\n");
  // The stub ssh consumes its stdin, then emits exactly what the mode says. The
  // "steal" mode replaces the claim mid-run, which is what a legacy picker does.
  writeFileSync(join(bin, "ssh"), [
    "#!/usr/bin/env bash",
    "cat >/dev/null",
    // The sccache setup call runs `sh -s` on the host; the build itself names no command.
    'if [ "${*: -1}" = "sh -s" ]; then',
    '  if [ "$STUBMODE" = noscc ]; then echo "sccache-setup: no server"; echo __FERRYX_SCCACHE_FAILED__; else echo __FERRYX_SCCACHE_READY__; fi',
    "  exit 0",
    "fi",
    'case "$STUBMODE" in',
    `  noscc) touch "$FERRYX_BUILD_LOCKDIR/ran"; echo "__FERRYX_EXIT__0" ;;`,
    `  ok) echo "__FERRYX_EXIT__0" ;;`,
    `  fail) echo "remote boom"; echo "__FERRYX_EXIT__7" ;;`,
    `  nomarker) echo "remote log, then silence" ;;`,
    `  steal) printf 'until %s\\n' "$(( $(date +%s) + 600 ))" > "$FERRYX_BUILD_LOCKDIR/stubhost"; echo "__FERRYX_EXIT__0" ;;`,
    "esac",
  ].join("\n"));
  chmodSync(join(bin, "ssh"), 0o755);
  const invoke = (extraEnv = {}, pre = [], tail = ["s", "--", "true"]) => new Promise(resolve => {
    const child = spawn("bash", [join(scripts, "build-remote.sh"), ...pre, ...tail], {
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        FERRYX_BUILD_LOCKDIR: dir,
        FERRYX_BUILD_HOSTS_FILE: roster,
        FERRYX_BUILD_CLAIM_GRACE: "0",
        LC_ALL: "C",
        STUBMODE: mode,
        ...extraEnv,
      },
    });
    let err = "";
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, err }));
  });
  return { dir, invoke, root };
}

test("build-remote releases its own claim on a marker-reported success", async t => {
  const { dir, invoke } = remoteSandbox(t, "ok");
  const r = await invoke();
  assert.equal(r.code, 0, r.err);
  assert.equal(existsSync(join(dir, "stubhost")), false, "the claim is gone after a clean run");
});

test("build-remote reports the remote status from the marker", async t => {
  const { dir, invoke } = remoteSandbox(t, "fail");
  const r = await invoke();
  assert.equal(r.code, 7, r.err);
  assert.equal(existsSync(join(dir, "stubhost")), false, "a failed build still releases");
});

test("a host whose sccache cannot be set up builds nothing and exits 6", async t => {
  const { dir, invoke } = remoteSandbox(t, "noscc");
  const r = await invoke();
  assert.equal(r.code, 6, r.err);
  assert.match(r.err, /refusing to build uncached/);
  assert.equal(existsSync(join(dir, "ran")), false, "the command never reached the host");
  assert.equal(existsSync(join(dir, "stubhost")), false, "the claim is released");
});

// No marker means the command may still be running on the host, but that run keeps its
// own heartbeat there, so the claim is released like any other ending: it never outlives
// the process that took it.
test("a missing marker fails the run and still releases the claim", async t => {
  const { dir, invoke } = remoteSandbox(t, "nomarker");
  const r = await invoke();
  assert.equal(r.code, 1, "an absent marker is a failure, not a success");
  assert.equal(existsSync(join(dir, "stubhost")), false, "no lease is left behind");
});

// The other repaired defect: a release that refuses must not be swallowed. Here the
// claim is replaced under the run's feet, which is what a legacy picker does.
test("build-remote surfaces a refused release instead of exiting clean", async t => {
  const { dir, invoke } = remoteSandbox(t, "steal");
  const r = await invoke();
  assert.equal(r.code, 5, r.err);
  assert.match(r.err, /not ours/, "the refusal is reported, not discarded");
  const claim = readFileSync(join(dir, "stubhost"), "utf8").trim();
  assert.match(claim, /^until \d+$/, "the claim that replaced ours is untouched");
});

// --- remote run heartbeats, end to end ---

// Resolves once cond() holds, re-checked on every change in dirPath; the watch is set up
// before the first check, so a change that lands in between is not missed.
function whenDir(dirPath, what, cond, ms = 15000) {
  return new Promise((resolve, reject) => {
    const w = watch(dirPath, () => { if (cond()) done(); });
    const timer = setTimeout(() => { w.close(); reject(new Error(`timed out waiting for ${what}`)); }, ms);
    function done() { clearTimeout(timer); w.close(); resolve(); }
    if (cond()) done();
  });
}

// build-remote.sh over a stub ssh that runs the remote side on this machine in a session
// of its own, so killing the local driver leaves it running the way a real host would.
// The real picker probes through the same stub (`-n`, command last), which runs the real
// probe here; only its heartbeat verdict is asserted, since it comes before any idle
// check of this machine. build-remote's own pick is the stub picker, as above.
function liveRemote(t) {
  const { root, dir } = sandbox(t);
  const scripts = join(root, "scripts"), bin = join(root, "bin");
  const runs = join(root, "runs"), mark = join(root, "mark"), real = join(root, "real");
  for (const d of [join(scripts, "lib"), join(real, "lib"), bin, runs, mark, dir]) mkdirSync(d, { recursive: true });
  for (const d of [scripts, real]) copyFileSync(LIB, join(d, "lib", "build-host-claims.sh"));
  // The stub ssh runs the command on this machine: a real prune would empty its shared target.
  writeFileSync(join(scripts, "lib", "prune-shared-target.sh"), "");
  stubSccache(scripts);
  copyFileSync(join(SCRIPTS, "build-remote.sh"), join(scripts, "build-remote.sh"));
  for (const f of ["test-env.sh", "test-inputs.txt"]) copyFileSync(join(SCRIPTS, "lib", f), join(scripts, "lib", f));
  copyFileSync(join(SCRIPTS, "pick-build-host.sh"), join(real, "pick-build-host.sh"));
  writeFileSync(join(scripts, "pick-build-host.sh"), [
    "#!/usr/bin/env bash",
    `HERE=$(cd "$(dirname "$0")" && pwd)`,
    '. "$HERE/lib/build-host-claims.sh"',
    'fx_claim_acquire stubhost "pid $FERRYX_BUILD_OWNER_PID" || exit 3',
    "echo stubhost",
  ].join("\n"));
  for (const f of [join(scripts, "build-remote.sh"), join(scripts, "pick-build-host.sh"), join(real, "pick-build-host.sh")]) chmodSync(f, 0o755);
  writeFileSync(join(root, "roster"), "stubhost ssh-unix stub-target\n");
  writeFileSync(join(bin, "ssh"), [
    "#!/usr/bin/env bash",
    'for a in "$@"; do last=$a; done',
    'case " $* " in *" -n "*) exec bash -c "$last" ;; esac',
    "exec perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' bash -s",
  ].join("\n"));
  chmodSync(join(bin, "ssh"), 0o755);
  const env = {
    ...process.env,
    PATH: `${bin}:${process.env.PATH}`,
    FERRYX_BUILD_LOCKDIR: dir,
    FERRYX_BUILD_HOSTS_FILE: join(root, "roster"),
    FERRYX_BUILD_RUN_DIR: runs,
    FERRYX_BUILD_CLAIM_GRACE: "0",
    MARK: mark,
    LC_ALL: "C",
  };
  const collect = child => new Promise(resolve => {
    let out = "", err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("close", (code, signal) => resolve({ code, signal, out, err }));
  });
  const build = (cmd, opts = {}) => {
    const child = spawn("bash", [join(scripts, "build-remote.sh"), "s", "--", "sh", "-c", cmd], { env, ...opts });
    return { child, done: collect(child) };
  };
  const pick = () => collect(spawn("bash", [join(real, "pick-build-host.sh")],
    { env: { ...env, FERRYX_BUILD_OWNER_PID: String(process.pid) } }));
  return { root, scripts, dir, runs, mark, env, build, pick };
}

test("a remote command runs under a heartbeat that ends with it", async t => {
  const { dir, runs, build } = liveRemote(t);
  const r = await build('cat "$FERRYX_BUILD_RUN_DIR/stubhost"; exit 7').done;
  assert.equal(r.code, 7, r.err);
  assert.match(r.out, /^\d{10}\n$/, "the heartbeat held the current epoch while the command ran");
  assert.deepEqual(readdirSync(runs), [], "the heartbeat is gone once the command ended");
  assert.equal(existsSync(join(dir, "stubhost")), false, "and so is the claim");
});

const canPrune = spawnSync("sh", ["-c", "command -v flock && test -d /proc/self"]).status === 0;

test("a slot run prunes the slot target it builds into", { skip: !canPrune && "needs flock and /proc" }, async t => {
  const { root, scripts, env, build } = liveRemote(t);
  copyFileSync(join(SCRIPTS, "lib", "prune-shared-target.sh"), join(scripts, "lib", "prune-shared-target.sh"));
  const profile = join(root, "home", "code", "ferryx-wt", ".target-slot-1", "debug");
  const stale = join(profile, "incremental", "ferryx_lib-1old");
  mkdirSync(stale, { recursive: true });
  const old = new Date(Date.now() - 72 * 3600 * 1000);
  utimesSync(stale, old, old);
  writeFileSync(join(profile, ".cargo-lock"), "");
  Object.assign(env, { HOME: join(root, "home"), CARGO_TARGET_DIR: "", FERRYX_SHARED_TARGET: "" });
  const r = await build('echo "$CARGO_TARGET_DIR"').done;
  assert.equal(r.code, 0, r.out + r.err);
  assert.match(r.out, /\.target-slot-1$/m);
  assert.equal(existsSync(stale), false, r.err);
});

// The case wall-clock leases used to guess at: the driver is killed outright while its
// remote command keeps running. The claim dies with the driver, and every picker still
// sees the host as busy until the command itself ends - with nobody to ask.
test("a run that outlives its killed driver keeps the host busy until it ends", async t => {
  const { dir, runs, mark, build, pick } = liveRemote(t);
  const beat = join(runs, "stubhost"), pidFile = join(mark, "pid");
  t.after(() => { try { process.kill(Number(readFileSync(pidFile, "utf8")), "SIGKILL"); } catch {} });
  const started = whenDir(runs, "the heartbeat", () => existsSync(beat));
  const { child, done } = build('echo $$ > "$MARK/pid"; exec sleep 300', { detached: true });
  await started;
  await whenDir(mark, "the command pid", () => existsSync(pidFile) && readFileSync(pidFile, "utf8").endsWith("\n"));
  process.kill(-child.pid, "SIGKILL");
  const killed = await done;
  assert.equal(killed.signal, "SIGKILL");
  assert.match(claimText(dir, "stubhost"), /^pid \d+$/, "the dead driver's claim is all that is left locally");

  const busy = await pick();
  assert.equal(busy.code, 3, busy.err);
  assert.match(busy.err, /stubhost: busy \(remote run still alive: stubhost\)/);
  assert.equal(busy.out, "");

  const ended = whenDir(runs, "the heartbeat to go", () => !existsSync(beat));
  process.kill(Number(readFileSync(pidFile, "utf8")), "SIGTERM");
  await ended;
  const after = await pick();
  assert.doesNotMatch(after.err, /busy \(remote run/, after.err);
});

test("the probe deletes a heartbeat too old to belong to a live run", async t => {
  const { runs, pick } = liveRemote(t);
  writeFileSync(join(runs, "stubhost"), "1000\n");
  const r = await pick();
  assert.doesNotMatch(r.err, /busy \(remote run/, r.err);
  assert.deepEqual(readdirSync(runs), []);
});

// --- roster fields (floor overrides and priority) ---

const roster = async (tail) => {
  const r = await run("/nonexistent", `. "${LIB}"
fx_roster_fields ${tail}
printf '%s %s %s %s\n' "$MD" "$MR" "$PRIO" "$FLOORS"`);
  assert.equal(r.code, 0, r.err);
  return r.out.trim();
};

test("no tail keeps the fleet defaults and priority 0", async () => {
  assert.equal(await roster(""), "15 8 0 0");
});

test("one bare number overrides the disk floor only", async () => {
  assert.equal(await roster("3"), "3 8 0 1");
});

test("two bare numbers override disk then RAM", async () => {
  assert.equal(await roster("3 4"), "3 4 0 2");
});

test("a priority field does not consume a floor position", async () => {
  assert.equal(await roster("priority=100 3 4"), "3 4 100 2");
  assert.equal(await roster("3 4 priority=100"), "3 4 100 2");
});

test("a malformed priority falls back to 0 instead of failing the line", async () => {
  assert.equal(await roster("3 4 priority=high"), "3 4 0 2");
});

test("an unknown tail field is ignored rather than shifting the floors", async () => {
  assert.equal(await roster("3 4 bogus=1"), "3 4 0 2");
});

test("higher priority wins over a lower load", async () => {
  // candidate: prio 100, score 900 (busier) - best: prio 0, score 100 (idler)
  const r = await run("/nonexistent", "fx_roster_better 100 900 0 100");
  assert.equal(r.code, 0, "a preferred host is taken first whenever it is idle");
});

test("equal priority compares load, so an idle preferred host still loses to an idler one", async () => {
  const better = await run("/nonexistent", "fx_roster_better 5 100 5 900");
  assert.equal(better.code, 0);
  const worse = await run("/nonexistent", "fx_roster_better 5 900 5 100");
  assert.equal(worse.code, 1);
});

test("lower priority loses however idle it is", async () => {
  const r = await run("/nonexistent", "fx_roster_better 0 0 100 9999");
  assert.equal(r.code, 1);
});

// --- multi-slot hosts (roster slots=<n>) ---

test("slots=<n> is read from the roster tail without shifting floors or priority", async () => {
  const slots = async tail => {
    const r = await run("/nonexistent", `fx_roster_fields ${tail}
printf '%s %s %s %s\n' "$MD" "$MR" "$PRIO" "$SLOTS"`);
    assert.equal(r.code, 0, r.err);
    return r.out.trim();
  };
  assert.equal(await slots(""), "15 8 0 1");
  assert.equal(await slots("3 4 priority=100 slots=4"), "3 4 100 4");
  assert.equal(await slots("slots=2 3"), "3 8 0 2");
  for (const bad of ["slots=0", "slots=", "slots=two", "slots=02"]) {
    assert.equal(await slots(bad), "15 8 0 1", `${bad} falls back to one slot`);
  }
});

test("slot claim names are <host> or <host>@<k> with k >= 2, and nothing else", async () => {
  for (const ok of ["h", "h@2", "h@10", "bb0cbcf0d1d3@3"]) {
    assert.equal((await run("/nonexistent", `fx_valid_claim ${sq(ok)}`)).code, 0, ok);
  }
  for (const bad of ["h@1", "h@0", "h@02", "h@", "@2", "h@2@3", "../x@2", "H@2", "h@-2", "h@2/x"]) {
    assert.equal((await run("/nonexistent", `fx_valid_claim ${sq(bad)}`)).code, 1, bad);
  }
});

// The reader an older picker uses: it only ever looks at the bare host name.
const legacyHeld = path => new Promise(resolve => {
  const child = spawn("bash", ["-c", `
    claimed() {
      local kind val; [ -f "$1" ] || return 1; read -r kind val < "$1" || return 1
      case "$kind" in
        pid) kill -0 "$val" 2>/dev/null ;;
        until) [ "$(date +%s)" -lt "$val" ] ;;
        *) return 1 ;;
      esac
    }
    claimed ${JSON.stringify(path)}`]);
  child.on("close", code => resolve(code === 0));
});

// The real picker over a fake roster. Every roster entry uses the ssh-unix transport,
// and a stub ssh answers the probe with the line stored for its target, so nothing
// leaves this machine. Probe line: <cores> <load> <freeRAM> <freeDisk> <builds>.
const IDLE = "32 0.10 64 200 0";
function pickerSandbox(t, rosterText, probes) {
  const { root, dir } = sandbox(t);
  const scripts = join(root, "scripts");
  const bin = join(root, "bin");
  const probeDir = join(root, "probe");
  mkdirSync(join(scripts, "lib"), { recursive: true });
  mkdirSync(bin, { recursive: true });
  mkdirSync(probeDir, { recursive: true });
  mkdirSync(dir, { recursive: true });
  copyFileSync(LIB, join(scripts, "lib", "build-host-claims.sh"));
  copyFileSync(join(SCRIPTS, "pick-build-host.sh"), join(scripts, "pick-build-host.sh"));
  chmodSync(join(scripts, "pick-build-host.sh"), 0o755);
  writeFileSync(join(root, "roster"), rosterText);
  writeFileSync(join(bin, "ssh"), ["#!/usr/bin/env bash", 'args=("$@")', 'cat "$PROBEDIR/${args[$#-2]}"'].join("\n"));
  chmodSync(join(bin, "ssh"), 0o755);
  const setProbe = (target, line) => writeFileSync(join(probeDir, target), `${line}\n`);
  for (const [target, line] of Object.entries(probes)) setProbe(target, line);
  const pick = (args = [], extraEnv = {}) => new Promise(resolve => {
    const child = spawn("bash", [join(scripts, "pick-build-host.sh"), ...args], {
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        PROBEDIR: probeDir,
        FERRYX_BUILD_LOCKDIR: dir,
        FERRYX_BUILD_HOSTS_FILE: join(root, "roster"),
        FERRYX_BUILD_OWNER_PID: String(process.pid),
        FERRYX_BUILD_OS: "",
        LC_ALL: "C",
        ...extraEnv,
      },
    });
    let out = "", err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, out, err }));
  });
  return { dir, pick, setProbe };
}
const claimText = (dir, name) => readFileSync(join(dir, name), "utf8").trim();
const ownClaim = `pid ${process.pid}`;

test("the picker refuses to claim without a live owner process", async t => {
  const { dir, pick } = pickerSandbox(t, "one ssh-unix one\n", { one: IDLE });
  for (const owner of ["", "abc", String(DEAD_PID)]) {
    const r = await pick([], { FERRYX_BUILD_OWNER_PID: owner });
    assert.equal(r.code, 2, `owner ${JSON.stringify(owner)}: ${r.err}`);
    assert.equal(r.out, "", "no host is handed out");
    assert.match(r.err, /build-remote\.sh/, "the refusal names the way to run a build");
  }
  assert.deepEqual(readdirSync(dir).filter(n => !n.startsWith(".")), [], "no claim is written");
});

test("a slot whose remote run still beats on the host is never handed out", async t => {
  const { dir, pick, setProbe } = pickerSandbox(t, "one ssh-unix one\nbig ssh-unix big slots=2\n",
    { one: `${IDLE} one,`, big: `${IDLE} big,` });
  const r = await pick();
  assert.equal(r.code, 0, r.err);
  assert.match(r.err, /one: busy \(remote run still alive: one\)/);
  assert.equal(r.out, "big\n", "the free slot of a shared host is still usable");
  assert.equal(existsSync(join(dir, "big")), false, "slot 1 is the remote run's");
  assert.equal(claimText(dir, "big@2"), ownClaim);
  assert.equal(existsSync(join(dir, "one")), false);
  setProbe("one", `${IDLE} -`);
  const freed = await pick();
  assert.equal(freed.code, 0, freed.err);
  assert.equal(freed.out, "one\n", "once the run is gone the host is free again");
});

test("two concurrent picks on a slots=2 host win different slots and a third gets exit 3", async t => {
  const { dir, pick } = pickerSandbox(t, "big ssh-unix big slots=2\n", { big: IDLE });
  const results = await Promise.all([pick(), pick(), pick()]);
  const winners = results.filter(r => r.code === 0);
  assert.equal(winners.length, 2, results.map(r => r.err).join("\n---\n"));
  assert.equal(results.filter(r => r.code === 3).length, 1);
  winners.forEach(r => assert.equal(r.out, "big\n", "stdout is the host name alone"));
  winners.forEach(r => assert.match(r.err, /big: claimed slot [12] of 2 /));
  assert.equal(claimText(dir, "big"), ownClaim);
  assert.equal(claimText(dir, "big@2"), ownClaim);
  const fourth = await pick();
  assert.equal(fourth.code, 3);
  assert.match(fourth.err, /big: claimed \(all 2 slots\)/);
});

test("slots=1 keeps the single claim file, messages and exit codes", async t => {
  const { dir, pick } = pickerSandbox(t, "one ssh-unix one\n", { one: IDLE });
  const first = await pick();
  assert.equal(first.code, 0, first.err);
  assert.equal(first.out, "one\n");
  assert.equal(first.err, "one: cores=32 load=0.10 freeRAM=64G/min=8G freeDisk=200G/min=15G builds=0 prio=0 idle=1\n",
    "a pid claim prints no lease and no slot");
  assert.deepEqual(readdirSync(dir).filter(n => !n.startsWith(".")), ["one"]);
  assert.equal(claimText(dir, "one"), ownClaim);
  const second = await pick();
  assert.equal(second.code, 3);
  assert.ok(second.err.includes(`one: claimed (${ownClaim})`), second.err);
});

test("a live sibling slot drops the load and build checks but keeps the floors", async t => {
  // Every core saturated (load/core 2.0) with builds running: one cargo build looks like this.
  const BUSY = "32 64.00 60 180 3";
  const { dir, pick, setProbe } = pickerSandbox(t, "big ssh-unix big slots=2\n", { big: BUSY });
  const none = await pick();
  assert.equal(none.code, 3, "with no claim of ours the running builds belong to someone else");
  writeFileSync(join(dir, "big"), legacyPayload("pid", process.pid));
  setProbe("big", "32 64.00 2 180 3");
  const lowRam = await pick();
  assert.equal(lowRam.code, 3, "the RAM floor still applies to a shared host");
  setProbe("big", "32 64.00 60 3 3");
  const lowDisk = await pick();
  assert.equal(lowDisk.code, 3, "the disk floor still applies to a shared host");
  setProbe("big", BUSY);
  const shared = await pick();
  assert.equal(shared.code, 0, "a fully loaded host with a live sibling is still eligible: " + shared.err);
  assert.equal(shared.out, "big\n");
  assert.equal(claimText(dir, "big@2"), ownClaim);
  assert.equal(readFileSync(join(dir, "big"), "utf8"), legacyPayload("pid", process.pid), "slot 1 is untouched");
});

test("slot 1 is filled first and an older picker reads it as held", async t => {
  const { dir, pick } = pickerSandbox(t, "big ssh-unix big slots=2\n", { big: IDLE });
  writeFileSync(join(dir, "big@2"), legacyPayload("pid", process.pid));
  const r = await pick();
  assert.equal(r.code, 0, r.err);
  assert.match(r.err, /big: claimed slot 1 of 2 /);
  assert.equal(claimText(dir, "big"), ownClaim);
  assert.equal(await legacyHeld(join(dir, "big")), true, "the bare host name stays a held claim");
});

test("picker --release removes only the caller's own pid slot", async t => {
  const { dir, pick } = pickerSandbox(t, "", {});
  writeFileSync(join(dir, "big"), legacyPayload("pid", process.pid));
  writeFileSync(join(dir, "big@2"), legacyPayload("pid", 4242));
  writeFileSync(join(dir, "big@3"), legacyPayload("pid", 4243));
  const mine = await pick(["--release", "big"], { FERRYX_BUILD_OWNER_PID: "4242" });
  assert.equal(mine.code, 0, mine.err);
  assert.equal(existsSync(join(dir, "big@2")), false);
  assert.equal(readFileSync(join(dir, "big"), "utf8"), legacyPayload("pid", process.pid));
  assert.equal(readFileSync(join(dir, "big@3"), "utf8"), legacyPayload("pid", 4243));
  const again = await pick(["--release", "big"], { FERRYX_BUILD_OWNER_PID: "4242" });
  assert.equal(again.code, 5, "what is left belongs to other callers");
  assert.match(again.err, /slot claims: big@3/);
  assert.equal(existsSync(join(dir, "big")), true);
  assert.equal(existsSync(join(dir, "big@3")), true);
});

test("an older picker's lease is released by its epoch without touching a sibling lease", async t => {
  const { dir, pick } = pickerSandbox(t, "", {});
  const e1 = Math.floor(Date.now() / 1000) + 3600, e2 = e1 + 1;
  writeFileSync(join(dir, "big"), legacyPayload("until", e1));
  writeFileSync(join(dir, "big@2"), legacyPayload("until", e2));
  const wrong = await pick(["--release", "big", "--lease", String(e1 + e2)]);
  assert.equal(wrong.code, 5);
  assert.equal(existsSync(join(dir, "big")) && existsSync(join(dir, "big@2")), true);
  const second = await pick(["--release", "big", "--lease", String(e2)]);
  assert.equal(second.code, 0, second.err);
  assert.equal(existsSync(join(dir, "big@2")), false);
  assert.equal(claimText(dir, "big"), `until ${e1}`, "the sibling lease survives");
  const first = await pick(["--release", "big", "--lease", String(e1)]);
  assert.equal(first.code, 0, first.err);
  assert.equal(existsSync(join(dir, "big")), false);
  const gone = await pick(["--release", "big", "--lease", String(e1)]);
  assert.equal(gone.code, 0, "releasing a lease that is already gone is not an error");
});

test("build-remote holds and releases the slot it was given", async t => {
  const ok = remoteSandbox(t, "ok");
  mkdirSync(ok.dir, { recursive: true });
  writeFileSync(join(ok.dir, "stubhost"), legacyPayload("pid", process.pid));
  const r = await ok.invoke({ STUBCLAIM: "stubhost@2" });
  assert.equal(r.code, 0, r.err);
  assert.equal(existsSync(join(ok.dir, "stubhost@2")), false, "its own slot is released");
  assert.equal(readFileSync(join(ok.dir, "stubhost"), "utf8"), legacyPayload("pid", process.pid),
    "the sibling slot is untouched");
  const nm = remoteSandbox(t, "nomarker");
  mkdirSync(nm.dir, { recursive: true });
  writeFileSync(join(nm.dir, "stubhost"), legacyPayload("pid", process.pid));
  const held = await nm.invoke({ STUBCLAIM: "stubhost@2" });
  assert.equal(held.code, 1);
  assert.equal(existsSync(join(nm.dir, "stubhost@2")), false, "a run without a marker releases its slot too");
  assert.equal(readFileSync(join(nm.dir, "stubhost"), "utf8"), legacyPayload("pid", process.pid));
});

// --- cloud sandbox fallback (roster `<name> cloud <provider> slots=<n>`) ---

function cloudPicker(t, rosterText, probes, configured, { oldCli = false } = {}) {
  const sb = pickerSandbox(t, rosterText, probes);
  const bin = join(sb.dir, "..", "bin");
  const providers = configured.map(id => `{"id":"${id}","transport":"ssh","configured":true,"secretKeys":["K"],"missingKeys":[]}`);
  providers.push(`{"id":"freestyle","transport":"ssh","configured":false,"secretKeys":["K"],"missingKeys":["K"]}`);
  writeFileSync(join(bin, "ferryx-cli"), [
    "#!/usr/bin/env bash",
    oldCli ? `[ "$2" = exec ] && { echo 'ferryx-cli exec (NOT_FOUND): no paired host named cloud'; exit 3; }` : "",
    `echo '[${providers.join(",")}]'`,
  ].join("\n"));
  chmodSync(join(bin, "ferryx-cli"), 0o755);
  return sb;
}

test("an idle real host wins over a cloud line", async t => {
  const { pick } = cloudPicker(t, "sbx cloud daytona slots=2\nreal ssh-unix real\n", { real: IDLE }, ["daytona"]);
  const r = await pick();
  assert.equal(r.code, 0, r.err);
  assert.equal(r.out, "real\n");
});

test("with no idle host the first configured cloud line is claimed instead of exit 3", async t => {
  const { dir, pick } = cloudPicker(t,
    "busy ssh-unix busy\noff cloud freestyle\nsbx cloud daytona slots=2\n", { busy: "32 64.00 60 180 3" }, ["daytona"]);
  const first = await pick();
  assert.equal(first.code, 0, first.err);
  assert.equal(first.out, "sbx\n");
  assert.match(first.err, /off: cloud provider freestyle is not configured/);
  assert.match(first.err, /sbx: no idle host; using a cloud sandbox on daytona/);
  const second = await pick();
  assert.equal(second.code, 0, second.err);
  assert.equal(claimText(dir, "sbx"), ownClaim);
  assert.equal(claimText(dir, "sbx@2"), ownClaim);
  const third = await pick();
  assert.equal(third.code, 3, "every cloud slot is taken");
  assert.match(third.err, /sbx: claimed \(all 2 slots\)/);
});

test("a ferryx-cli that reads `cloud exec` as a host is refused rather than given a box", async t => {
  const { pick } = cloudPicker(t, "sbx cloud daytona\n", {}, ["daytona"], { oldCli: true });
  const r = await pick();
  assert.equal(r.code, 3, r.err);
  assert.match(r.err, /sbx: ferryx-cli cannot run `cloud exec`/);
});

// --- host filters: FERRYX_BUILD_OS and FERRYX_BUILD_NO_CLOUD ---

// A relay line's OS comes from `uname -s` through ferryx-cli exec; the stub answers with
// `uname` (or fails when it is empty). FERRYX_RUNTIME_DIR points nowhere, so a relay line
// that passes the filter reaches the load probe and reports itself unreachable.
function osPicker(t, rosterText, probes, uname = "") {
  const sb = pickerSandbox(t, rosterText, probes);
  const bin = join(sb.dir, "..", "bin");
  writeFileSync(join(bin, "ferryx-cli"), [
    "#!/usr/bin/env bash",
    `[ "$1" = exec ] && [ -n ${sq(uname)} ] && { printf '%s\\r\\n' ${sq(uname)}; exit 0; }`,
    "exit 1",
  ].join("\n"));
  chmodSync(join(bin, "ferryx-cli"), 0o755);
  const runtime = join(sb.dir, "..", "no-daemon");
  const pickOs = (os, extra = {}) => sb.pick([], { FERRYX_BUILD_OS: os, FERRYX_RUNTIME_DIR: runtime, ...extra });
  return { ...sb, runtime, pickOs };
}

test("os filter derives from transport", async t => {
  const { dir, pickOs } = osPicker(t, "lin ssh-unix lin\nwin ssh-win32 win\nmac ssh-darwin mac\n",
    { lin: IDLE, win: IDLE, mac: IDLE });
  for (const [os, host] of [["windows", "win"], ["darwin", "mac"], ["linux", "lin"]]) {
    const r = await pickOs(os);
    assert.equal(r.code, 0, r.err);
    assert.equal(r.out, `${host}\n`, `FERRYX_BUILD_OS=${os}`);
    assert.equal(claimText(dir, host), ownClaim);
  }
  const bad = await pickOs("freebsd");
  assert.equal(bad.code, 2, "an unknown OS name is a usage error");
  assert.equal(bad.out, "");
});

test("os filter honours os= field", async t => {
  const { pickOs } = osPicker(t, "box ssh-unix box 20 os=darwin priority=5\nlin ssh-unix lin\nwin ssh-win32 win os=bogus\n",
    { box: IDLE, lin: IDLE, win: IDLE });
  const mac = await pickOs("darwin");
  assert.equal(mac.code, 0, mac.err);
  assert.equal(mac.out, "box\n", "os= overrides the transport's linux");
  assert.match(mac.err, /box: .*freeDisk=200G\/min=20G .*prio=5 /, "os= does not shift floors or priority");
  const lin = await pickOs("linux");
  assert.equal(lin.code, 0, lin.err);
  assert.equal(lin.out, "lin\n");
  assert.match(lin.err, /box: os darwin, not linux/);
  const win = await pickOs("windows");
  assert.equal(win.code, 0, win.err);
  assert.equal(win.out, "win\n", "an invalid os= value falls back to the transport");
});

test("os filter skips unknown transport", async t => {
  const { pickOs, pick, runtime } = osPicker(t, "sal salad org1\nodd sbx box1\nrmac relay rmac\n", {}, "Darwin");
  const lin = await pickOs("linux");
  assert.equal(lin.code, 3, lin.err);
  assert.equal(lin.out, "");
  assert.match(lin.err, /sal: OS of transport salad is unknown; skipped \(FERRYX_BUILD_OS=linux\)/);
  assert.match(lin.err, /odd: OS of transport sbx is unknown; skipped/);
  assert.match(lin.err, /rmac: os darwin, not linux/, "a relay line is asked its OS");
  assert.match(lin.err, /no idle host with os linux/, "exit 3 names the OS");
  const mac = await pickOs("darwin");
  assert.equal(mac.code, 3, mac.err);
  assert.match(mac.err, /rmac: unreachable/, "the darwin relay line passes the filter to the load probe");
  const unset = await pick([], { FERRYX_RUNTIME_DIR: runtime, HOME: runtime });
  assert.equal(unset.code, 3, unset.err);
  assert.doesNotMatch(unset.err, /skipped|, not /, "no filter keeps today's behaviour");
  assert.match(unset.err, /odd: unreachable/, "an unknown transport is still listed as before");
  assert.match(unset.err, /rmac: unreachable/);
});

test("os filter skips a relay line whose OS probe fails", async t => {
  const { pickOs } = osPicker(t, "rmac relay rmac\nlin ssh-unix lin\n", { lin: IDLE }, "");
  const mac = await pickOs("darwin");
  assert.equal(mac.code, 3, mac.err);
  assert.match(mac.err, /rmac: OS probe \(uname -s via ferryx-cli exec\) failed; skipped \(FERRYX_BUILD_OS=darwin\)/);
  assert.match(mac.err, /lin: os linux, not darwin/);
  assert.match(mac.err, /no idle host with os darwin/);
});

test("no-cloud filter skips cloud lines", async t => {
  const { pick } = cloudPicker(t, "busy ssh-unix busy\nsbx cloud daytona slots=2\n", { busy: "32 64.00 60 180 3" }, ["daytona"]);
  const none = await pick([], { FERRYX_BUILD_NO_CLOUD: "1" });
  assert.equal(none.code, 3, none.err);
  assert.match(none.err, /sbx: cloud line skipped \(FERRYX_BUILD_NO_CLOUD=1\)/);
  const windows = await pick([], { FERRYX_BUILD_OS: "windows" });
  assert.equal(windows.code, 3, "a cloud box is linux, never a windows fallback: " + windows.err);
  assert.match(windows.err, /sbx: os linux, not windows/);
  const cloud = await pick();
  assert.equal(cloud.code, 0, cloud.err);
  assert.equal(cloud.out, "sbx\n", "without the filter the cloud fallback is unchanged");
});

test("--os is the flag form of FERRYX_BUILD_OS and win32 names windows", async t => {
  const rosterText = "relay1 relay bb0 priority=100 slots=3\nlin ssh-unix lin priority=50\nwin ssh-win32 win\n";
  for (const [args, env] of [[["--os", "windows"], {}], [["--os", "win32"], {}], [[], { FERRYX_BUILD_OS: "win32" }]]) {
    const { dir, pick } = osPicker(t, rosterText, { lin: IDLE, win: IDLE });
    const r = await pick(args, { FERRYX_RUNTIME_DIR: join(dir, "..", "no-daemon"), ...env });
    assert.equal(r.code, 0, `${args.join(" ")} ${JSON.stringify(env)}: ${r.err}`);
    assert.equal(r.out, "win\n", "stdout is the host name alone");
    assert.match(r.err, /lin: os linux, not windows/);
    assert.match(r.err, /relay1: OS probe \(uname -s via ferryx-cli exec\) failed; skipped/);
    assert.deepEqual(readdirSync(dir).filter(n => !n.startsWith(".")), ["win"], "only the picked host is claimed");
  }
});

test("a cloud line's stated ram= passes a RAM floor it meets, not one it misses", async t => {
  const { pick } = cloudPicker(t,
    "busy ssh-unix busy\nbig cloud daytona ram=16\nsmall cloud daytona ram=8\nbare cloud daytona\n",
    { busy: "32 64.00 60 180 3" }, ["daytona"]);
  const env = { FERRYX_BUILD_RAM_FLOOR_GB: "16" };
  const r = await pick([], env);
  assert.equal(r.code, 0, r.err);
  assert.equal(r.out, "big\n", "the first line whose stated RAM meets the floor is taken");
  assert.match(r.err, /small: cloud line skipped \(ram=8G < floor 16G\)/);
  assert.match(r.err, /bare: cloud line skipped \(box RAM is not probed; add ram=<n> to the line/);
});

test("an unknown or missing --os value is a usage error", async t => {
  const { dir, pick } = pickerSandbox(t, "lin ssh-unix lin\n", { lin: IDLE });
  for (const [args, env] of [[["--os", "macos"], {}], [["--os"], {}], [["--os", ""], {}], [["--os", "linux", "extra"], {}], [[], { FERRYX_BUILD_OS: "solaris" }]]) {
    const r = await pick(args, env);
    assert.equal(r.code, 2, `${args.join(" ")} ${JSON.stringify(env)}: ${r.err}`);
    assert.equal(r.out, "");
  }
  assert.deepEqual(readdirSync(dir).filter(n => !n.startsWith(".")), [], "a usage error claims nothing");
});

test("build-remote forwards --os to the picker and nothing otherwise", async t => {
  const sb = remoteSandbox(t, "ok");
  const argsFile = join(sb.root, "picker-args");
  const withOs = await sb.invoke({ STUBARGS: argsFile }, ["--os", "win32"]);
  assert.equal(withOs.code, 0, withOs.err);
  assert.equal(readFileSync(argsFile, "utf8"), "args:--os win32\n");
  const plain = await sb.invoke({ STUBARGS: argsFile });
  assert.equal(plain.code, 0, plain.err);
  assert.equal(readFileSync(argsFile, "utf8"), "args:\n", "the default call passes no picker arguments");
  rmSync(argsFile);
  const bare = await sb.invoke({ STUBARGS: argsFile }, ["--os"], []);
  assert.equal(bare.code, 2, `a bare --os is a usage error: ${bare.err}`);
  const empty = await sb.invoke({ STUBARGS: argsFile }, ["--os", ""]);
  assert.equal(empty.code, 2, `an explicit empty --os is a usage error: ${empty.err}`);
  assert.equal(existsSync(argsFile), false, "a usage error never runs the picker");
});

test("build-remote exports FERRYX_BUILD_SLOT and per-slot CARGO_TARGET_DIR", async t => {
  const sb = remoteSandbox(t, "ok");
  const fakeHome = join(sb.root, "home");
  mkdirSync(join(fakeHome, "code", "ferryx-wt"), { recursive: true });
  const sshOut = join(sb.root, "ssh-run.out");
  // Replace stub ssh with one that executes the stdin bash script locally and captures stdout.
  writeFileSync(
    join(sb.root, "bin", "ssh"),
    `#!/usr/bin/env bash\nHOME=${JSON.stringify(fakeHome)} bash -s > ${JSON.stringify(sshOut)} 2>&1\ncat ${JSON.stringify(sshOut)}\n`,
    { mode: 0o755 },
  );
  const r = await sb.invoke(
    { HOME: fakeHome, CARGO_TARGET_DIR: "", FERRYX_SHARED_TARGET: "" },
    [],
    ["s", "--", "sh", "-c", 'printf "slot=%s claim=%s target=%s\\n" "$FERRYX_BUILD_SLOT" "$FERRYX_BUILD_CLAIM" "$CARGO_TARGET_DIR"'],
  );
  assert.equal(r.code, 0, r.err);
  const out = readFileSync(sshOut, "utf8");
  assert.match(out, /slot=1 claim=stubhost target=.*\/code\/ferryx-wt\/\.target-slot-1/);
});

