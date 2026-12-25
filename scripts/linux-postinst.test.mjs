// Runs src-tauri/packaging/linux/postinst.sh against stand-ins for loginctl, id, groupadd, usermod
// and udevadm. Membership in `ferryx` opens /dev/uinput, so who joins matters.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";

const POSTINST = resolve(import.meta.dirname, "../src-tauri/packaging/linux/postinst.sh");
const skip = process.platform === "win32";

/** The names `usermod` added when `sessions` ([uid, class] each) are logged in. */
function joined(t, sessions, env = {}) {
  const dir = mkdtempSync(join(tmpdir(), "linux-postinst-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const log = join(dir, "usermod.log");
  const stub = (name, body) => writeFileSync(join(dir, name), `#!/bin/sh\n${body}\n`, { mode: 0o755 });
  const cases = sessions.map(([uid, cls], i) => `  s${i}) echo User=${uid}; echo Class=${cls} ;;`).join("\n");
  const rows = sessions.map(([uid], i) => `echo "  s${i} ${uid} u${uid} seat0 tty${i}"`).join("\n");
  stub("loginctl", `if [ "$1" = list-sessions ]; then\n${rows || ":"}\nexit 0\nfi\ncase "$2" in\n${cases}\nesac`);
  // Every account `uN` has the UID N.
  stub("id", 'if [ "$1" = -nu ]; then echo "u$2"; fi');
  stub("usermod", `echo "$*" >>"${log}"`);
  stub("groupadd", ":");
  stub("udevadm", ":");
  const res = spawnSync("/bin/sh", [POSTINST, "configure"], {
    encoding: "utf8",
    env: { PATH: `${dir}:/usr/bin:/bin`, ...env },
  });
  assert.equal(res.status, 0, res.stderr);
  const added = existsSync(log) ? readFileSync(log, "utf8").trim().split("\n") : [];
  // Whoever has to join by hand is told how.
  assert.equal(/usermod -aG ferryx/.test(res.stdout), added.length === 0, res.stdout);
  return added;
}

test("the user behind sudo or pkexec joins, whoever else is logged in", { skip }, (t) => {
  const others = [[1001, "user"], [1002, "user"]];
  assert.deepEqual(joined(t, others, { SUDO_USER: "u1000" }), ["-a -G ferryx u1000"]);
  assert.deepEqual(joined(t, others, { PKEXEC_UID: "1000" }), ["-a -G ferryx u1000"]);
});

test("without either, the only person logged in joins", { skip }, (t) => {
  assert.deepEqual(joined(t, [[1000, "user"]]), ["-a -G ferryx u1000"]);
  // The same person twice, next to a greeter, a user manager and a root shell.
  const sessions = [[120, "greeter"], [0, "user"], [1000, "user"], [1000, "user"], [1001, "manager"]];
  assert.deepEqual(joined(t, sessions), ["-a -G ferryx u1000"]);
});

test("nobody joins when the installing user cannot be told", { skip }, (t) => {
  assert.deepEqual(joined(t, []), []);
  assert.deepEqual(joined(t, [[1000, "user"], [1001, "user"]]), []);
  assert.deepEqual(joined(t, [[60578, "greeter"]]), []);
  assert.deepEqual(joined(t, [[998, "user"]]), []);
  assert.deepEqual(joined(t, [[65534, "user"]]), []);
});
