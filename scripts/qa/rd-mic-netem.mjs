// The one tc netem rule the harness puts on an interface, and only ever that one.
//
// The rule carries the harness's own handle. It is added, never replaced, onto an interface that
// has no root qdisc of its own, and it is deleted only while it still carries that handle. A guard
// process holds a pipe from the harness and deletes the rule when the pipe closes, so a harness
// that crashes or is killed leaves nothing behind.
import { spawn } from "node:child_process";

const HANDLE = "5d1c:";

const OURS = `tc qdisc show dev "$1" root | grep -q "^qdisc netem ${HANDLE}"`;
const GUARD = `echo ready; cat >/dev/null; if ${OURS}; then tc qdisc del dev "$1" root; fi`;

function run(argv) {
  return new Promise((resolve, reject) => {
    const child = spawn(argv[0], argv.slice(1), { stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => (stdout += chunk));
    child.stderr.on("data", (chunk) => (stderr += chunk));
    child.on("error", reject);
    child.on("close", (code) => (code === 0 ? resolve(stdout) : reject(new Error(`${argv.join(" ")} exited ${code}: ${stderr.trim()}`))));
  });
}

/** `elevate` prefixes every command: nothing as root, passwordless sudo otherwise. */
export function netem(device, elevate = process.getuid() === 0 ? [] : ["sudo", "-n", "--preserve-env=PATH"]) {
  let guard = null;
  const tc = (...argv) => run([...elevate, "tc", ...argv]);
  const root = () => tc("qdisc", "show", "dev", device, "root");

  async function clear() {
    if (!guard) return;
    const { child, closed } = guard;
    guard = null;
    child.stdin.end();
    await closed;
    if ((await root()).startsWith(`qdisc netem ${HANDLE}`)) throw new Error(`the netem rule is still on ${device}`);
  }

  async function apply(rule) {
    if (guard) return void (await tc("qdisc", "change", "dev", device, "root", "handle", HANDLE, "netem", ...rule));
    const present = (await root()).trim();
    // The kernel's own default qdisc has handle 0:; anything else was put there by someone.
    if (present && !/^qdisc \S+ 0: /.test(present)) {
      throw new Error(`${device} already has a root qdisc this harness did not create: ${present}`);
    }
    const [command, ...argv] = [...elevate, "sh", "-c", GUARD, "rd-mic-netem", device];
    // Its own process group: a signal that takes the harness down must not take the guard too.
    const child = spawn(command, argv, { stdio: ["pipe", "pipe", "inherit"], detached: true });
    const closed = new Promise((resolve) => child.on("close", resolve));
    await new Promise((resolve, reject) => {
      child.on("error", reject);
      child.stdout.once("data", resolve);
      closed.then((code) => reject(new Error(`the netem guard exited ${code}`)));
    });
    guard = { child, closed };
    await tc("qdisc", "add", "dev", device, "root", "handle", HANDLE, "netem", ...rule);
  }

  return { apply, clear };
}
