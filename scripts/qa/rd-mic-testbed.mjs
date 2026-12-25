#!/usr/bin/env bun
// A two-machine microphone testbed on one Linux box, for rd-mic-loopback.mjs.
//
//   bun scripts/qa/rd-mic-testbed.mjs --ferryx <bin> --cli <bin> --out <dir>
//     --relay-bin <ferryx-relay>     paired hosts are reached through a relay; a local one is run
//     [--separate]                   run the harness as against a host that shares no clock
//     [--relay-only]                 keep everything on the relay (no direct route or media path)
//     [--grant off]                  leave the owner's microphone grant off
//     [--impair]                     run the harness's netem pass on the viewer's veth
//     [--quantum <frames>]           force the PipeWire graph's cycle size
//
// Host and viewer are separate Ferryx daemons (own runtime, data and home directories) in two
// network namespaces joined by a veth pair this script creates, sharing one private PipeWire
// graph with no hardware devices. Both sign in to one account on the local relay, so they pair
// the way a user's own machines do, through the end-to-end encrypted tunnel remote desktop needs
// (a PIN pairing over a relay has no attach key, and the relay's plaintext proxy refuses remote
// desktop routes). The grant is set the way the owner's settings set it: a
// `remoteDesktopHostSet` request on the test host's own daemon socket. Needs passwordless sudo
// (namespaces), pipewire, wireplumber, pipewire-pulse, pipewire-alsa, pactl and Xvfb.
import { spawn } from "node:child_process";
import { createWriteStream } from "node:fs";
import { copyFile, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { createConnection, createServer } from "node:net";
import { homedir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

import { cleanupStack } from "./rd-mic-cleanup.mjs";

const HOST_IP = "10.77.0.1";
const VIEWER_IP = "10.77.0.2";
const GATEWAY_PORT = 43817;
const RELAY_PORT = 43818;
const RELAY_ORIGIN = `http://127.0.0.1:${RELAY_PORT}`;
const PROTOCOL_VERSION = 6;

const { values: args } = parseArgs({
  options: {
    ferryx: { type: "string" },
    cli: { type: "string" },
    out: { type: "string" },
    "relay-bin": { type: "string" },
    grant: { type: "string", default: "on" },
    separate: { type: "boolean", default: false },
    "relay-only": { type: "boolean", default: false },
    chirps: { type: "string", default: "60" },
    impair: { type: "boolean", default: false },
    quantum: { type: "string" },
    forward: { type: "string" },
  },
});

// Runs inside the viewer namespace: its loopback port reaches the same port on the host's side.
if (args.forward) {
  const port = Number(args.forward);
  createServer((client) => {
    const upstream = createConnection(port, HOST_IP);
    client.on("error", () => upstream.destroy());
    upstream.on("error", () => client.destroy());
    client.pipe(upstream).pipe(client);
  }).listen(port, "127.0.0.1", () => console.log("FORWARDING"));
} else {
  process.exit(await main());
}

async function main() {
  if (!args.ferryx || !args.cli || !args.out || !args["relay-bin"]) {
    console.error("usage: rd-mic-testbed.mjs --ferryx <bin> --cli <bin> --out <dir> --relay-bin <bin> [--relay-only] [--grant off] [--impair]");
    return 64;
  }
  const out = path.resolve(args.out);
  await mkdir(out, { recursive: true });
  await mkdir(path.join(homedir(), ".cache/vtmp"), { recursive: true });
  // Undone last to first: the daemons stop, their own log files are kept, then the tree goes.
  const cleanups = cleanupStack((error) => console.error(`cleanup: ${error.message}`));
  const root = await mkdtemp(path.join(homedir(), ".cache/vtmp/rdmic-"));
  const id = process.pid % 100000;
  const hostNs = `rdm-h${id}`;
  const viewerNs = `rdm-v${id}`;
  // Detached: Ctrl-C reaches this script, never a command that is half done.
  const sudo = (...argv) => done(spawn("sudo", ["-n", ...argv], { stdio: ["ignore", "inherit", "inherit"], detached: true }), argv.join(" "));

  try {
    cleanups.add(() => rm(root, { recursive: true, force: true }));
    cleanups.add(async () => {
      for (const file of await readdir(root, { recursive: true })) {
        if (/\.log(\.\d+)?$/.test(file)) await copyFile(path.join(root, file), path.join(out, file.replaceAll(path.sep, "-")));
      }
    });
    for (const ns of [hostNs, viewerNs]) {
      const added = sudo("ip", "netns", "add", ns);
      cleanups.add(() => added.then(() => sudo("ip", "netns", "del", ns), () => {}));
      await added;
      await sudo("ip", "-n", ns, "link", "set", "lo", "up");
    }
    await sudo("ip", "link", "add", `rdmh${id}`, "netns", hostNs, "type", "veth", "peer", "name", `rdmv${id}`, "netns", viewerNs);
    for (const [ns, dev, ip] of [[hostNs, `rdmh${id}`, HOST_IP], [viewerNs, `rdmv${id}`, VIEWER_IP]]) {
      await sudo("ip", "-n", ns, "addr", "add", `${ip}/24`, "dev", dev);
      await sudo("ip", "-n", ns, "link", "set", dev, "up");
    }

    const shared = {
      PATH: process.env.PATH,
      LANG: "C.UTF-8",
      USER: process.env.USER,
      XDG_RUNTIME_DIR: path.join(root, "xdg"),
      XDG_CONFIG_HOME: path.join(root, "config"),
      XDG_STATE_HOME: path.join(root, "state"),
      DBUS_SESSION_BUS_ADDRESS: `unix:path=${path.join(root, "xdg/bus")}`,
      // Test instances only: the harness LAN is a veth pair inside two namespaces.
      FERRYX_ALLOW_INSECURE_RELAY: "1",
      FERRYX_ALLOW_INSECURE_DIRECT: "1",
      FERRYX_RD_STUN_SERVERS: "",
      FERRYX_DEPLOYMENT_MODE: "selfhost",
      // Both instances run on one machine id: a device key would make the second sign-in take
      // over the first one's account record.
      FERRYX_ENROLL_DEVICE_KEY: "0",
      ...(args["relay-only"] ? { FERRYX_DIRECT_AUTO_TRUST: "0", FERRYX_RD_DIRECT_PATH: "0" } : {}),
      RUST_LOG: "info",
    };
    const instance = async (name) => {
      const dirs = Object.fromEntries(
        await Promise.all(
          ["home", "run", "data"].map(async (kind) => {
            const dir = path.join(root, name, kind);
            await mkdir(dir, { recursive: true, mode: 0o700 });
            return [kind, dir];
          }),
        ),
      );
      return { ...shared, HOME: dirs.home, FERRYX_RUNTIME_DIR: dirs.run, FERRYX_DATA_DIR: dirs.data };
    };
    await mkdir(shared.XDG_RUNTIME_DIR, { mode: 0o700 });
    // The host alone holds the relay's machine token: a second daemon announcing it is refused.
    const hostEnv = { ...(await instance("host")), FERRYX_MACHINE_TOKEN: "rd-mic-testbed-token" };
    const viewerEnv = await instance("viewer");

    // Every process runs as this user inside its namespace.
    const inNs = (ns, env, argv) => [
      "-n", "ip", "netns", "exec", ns, "setpriv", `--reuid=${process.getuid()}`, `--regid=${process.getgid()}`,
      "--init-groups", "env", "-i", ...Object.entries(env).map(([key, value]) => `${key}=${value}`), ...argv,
    ];
    const start = (name, ns, env, argv, ready) => {
      const child = spawn("sudo", inNs(ns, env, argv), { stdio: ["ignore", "pipe", "pipe"], detached: true });
      cleanups.add(() => stopped(child, name));
      const logFile = createWriteStream(path.join(out, `${name}.log`));
      let seen = "";
      let resolve;
      let reject;
      const isReady = new Promise((ok, fail) => ((resolve = ok), (reject = fail)));
      for (const stream of [child.stdout, child.stderr]) {
        stream.on("data", (chunk) => {
          logFile.write(chunk);
          if (!ready) return;
          seen += chunk;
          const match = seen.match(ready);
          if (match) resolve(match);
        });
      }
      if (ready) child.on("close", (code) => reject(new Error(`${name} exited ${code}; see ${name}.log`)));
      if (!ready) return undefined;
      return bounded(isReady, `${name} to be ready`);
    };
    const tool = (argv, env = hostEnv) => done(spawn(argv[0], argv.slice(1), { env, stdio: ["ignore", "ignore", "inherit"] }), argv.join(" "));

    await mkdir(path.join(shared.XDG_CONFIG_HOME, "wireplumber/wireplumber.conf.d"), { recursive: true });
    await writeFile(
      path.join(shared.XDG_CONFIG_HOME, "wireplumber/wireplumber.conf.d/90-testbed.conf"),
      "wireplumber.profiles = { main = { monitor.alsa = disabled, monitor.alsa-midi = disabled, monitor.bluez = disabled, monitor.bluez-midi = disabled, monitor.v4l2 = disabled, monitor.libcamera = disabled } }\n",
    );
    await start("dbus", hostNs, hostEnv, ["dbus-daemon", "--session", "--nofork", "--print-address=1", `--address=${shared.DBUS_SESSION_BUS_ADDRESS}`], /unix:/);
    // The session manager and the Pulse server exit if the PipeWire socket is not there yet.
    start("pipewire", hostNs, hostEnv, ["pipewire"]);
    await retryUntil("the private PipeWire server", () => tool(["pw-cli", "info", "0"]));
    if (args.quantum) await tool(["pw-metadata", "-n", "settings", "0", "clock.force-quantum", args.quantum]);
    start("wireplumber", hostNs, hostEnv, ["wireplumber"]);
    start("pipewire-pulse", hostNs, hostEnv, ["pipewire-pulse"]);
    await retryUntil("the private Pulse server", () => tool(["pactl", "info"]));
    await tool(["pactl", "load-module", "module-null-sink", "sink_name=host_out", "rate=48000"]);
    await retryUntil("the host_out sink", () => tool(["sh", "-c", "pactl list short sinks | grep -q host_out"]));
    // Default sinks live in the session manager's metadata, which may not be up yet.
    await retryUntil("the session manager's default sink", () => tool(["pactl", "set-default-sink", "host_out"]));
    // A real X server outlives its clients; without -noreset Xvfb resets when the last one
    // leaves and refuses the host's next connection.
    const display = await start("xvfb", hostNs, hostEnv, ["Xvfb", "-noreset", "-displayfd", "1", "-screen", "0", "1280x720x24", "-nolisten", "tcp"], /^(\d+)$/m);
    hostEnv.DISPLAY = `:${display[1]}`;

    const accountDir = path.join(root, "account");
    const mailDir = path.join(accountDir, "mail");
    await mkdir(mailDir, { recursive: true, mode: 0o700 });
    const relayEnv = {
      ...hostEnv,
      FERRYX_ACCOUNT_ORIGIN: RELAY_ORIGIN,
      FERRYX_ACCOUNT_RELAY_ORIGIN: RELAY_ORIGIN,
      FERRYX_ACCOUNT_DATA_DIR: accountDir,
    };
    await start("relay", hostNs, relayEnv, [args["relay-bin"], "--port", String(RELAY_PORT), "--machine-token", hostEnv.FERRYX_MACHINE_TOKEN], /listening|bound|ferryx-relay/i);
    await start("forward", viewerNs, viewerEnv, [process.execPath, path.resolve(import.meta.path), "--forward", String(RELAY_PORT)], /FORWARDING/);
    await start("host-daemon", hostNs, { ...hostEnv, FERRYX_RELAY_URL: RELAY_ORIGIN }, [args.ferryx, "--daemon"], /FERRYX_DAEMON_READY/);
    await start("viewer-daemon", viewerNs, viewerEnv, [args.ferryx, "--daemon"], /FERRYX_DAEMON_READY/);

    /** Signs an instance in with `account login`, approving the emailed link as its owner would. */
    const signIn = async (name, ns, env) => {
      const before = new Set(await readdir(mailDir));
      const login = spawn("sudo", inNs(ns, env, [args.cli, "account", "login", "--email", "rd-mic@testbed.invalid", "--origin", RELAY_ORIGIN]), { stdio: ["ignore", "ignore", "pipe"] });
      cleanups.add(() => stopped(login, `${name} login`));
      let output = "";
      login.stderr.on("data", (chunk) => (output += chunk));
      const signedIn = bounded(done(login, `${name} login`), `the ${name} to sign in`, 60_000).catch((error) => {
        throw new Error(`${error.message}: ${output.replace(/Confirmation Code:.*/g, "").trim()}`);
      });
      const approve = async () => {
        const link = await retryUntil(`the ${name} approval mail`, async () => {
          const mail = (await readdir(mailDir)).find((file) => !before.has(file));
          const url = mail && (await readFile(path.join(mailDir, mail), "utf8")).match(/http:\/\/\S+\/device\/approve\?\S+/)?.[0];
          if (!url) throw new Error("not delivered");
          return new URL(url);
        });
        // The form goes over stdin, so the one-time token never shows in a process list or log.
        const curl = spawn("sudo", inNs(hostNs, hostEnv, ["curl", "-sS", "-f", "-o", "/dev/null", "--data", "@-", `${RELAY_ORIGIN}${link.pathname}`]), { stdio: ["pipe", "ignore", "inherit"] });
        curl.stdin.end(link.search.slice(1));
        await done(curl, `approving the ${name}`);
      };
      await Promise.all([signedIn, approve()]);
    };
    await signIn("host", hostNs, hostEnv);
    await signIn("viewer", viewerNs, viewerEnv);

    const hostRpc = await daemon(hostEnv);
    await hostRpc({
      type: "remoteConfigure",
      config: { mode: "relay", port: GATEWAY_PORT, allowControl: true, relayUrl: RELAY_ORIGIN },
    });
    const state = await hostRpc({
      type: "remoteDesktopHostSet",
      enabled: true,
      allowInput: false,
      allowClipboard: false,
      allowMicrophone: args.grant !== "off",
    });
    console.log(`host grant: allowMicrophone=${state.state.allowMicrophone}`);
    await retryUntil("the host's relay connection", async () => {
      const { status } = await hostRpc({ type: "remoteGetStatus" });
      if (!status?.relayConnected) throw new Error(`gate=${status?.gateReason ?? "none"}`);
    });
    const viewerRpc = await daemon(viewerEnv);
    let hostId;
    await retryUntil("the viewer to pair with the host", async () => {
      const { report } = await viewerRpc({ type: "pairedHostReconcile" });
      hostId = report.paired[0] ?? hostId;
      if (!hostId) {
        const { hosts } = await viewerRpc({ type: "pairedHostList" });
        hostId = hosts.find((host) => host.authStatus === "paired")?.hostId;
      }
      if (!hostId) throw new Error(`blocked=${report.blocked ?? "no"} skipped=${report.skipped.map(({ code }) => code).join(",") || "none"}`);
    });
    console.log(`paired through the account; media ${args["relay-only"] ? "relayed" : "may go direct"}`);

    const json = path.join(out, "harness.json");
    const harness = spawn(
      "sudo",
      inNs(viewerNs, { ...viewerEnv, TMPDIR: root }, [
        process.execPath, path.join(import.meta.dir, "rd-mic-loopback.mjs"),
        "--host", hostId, "--json", json, "--ferryx", args.ferryx, "--cli", args.cli, ...(args.separate ? [] : ["--same-graph"]), "--chirps", args.chirps,
        ...(args.impair ? ["--netem-dev", `rdmv${id}`] : []),
      ]),
      { stdio: "inherit" },
    );
    // It undoes its own audio devices, so the services it needs for that stop after it.
    cleanups.add(() => stopped(harness, "the harness"));
    const exit = await new Promise((resolve) => harness.on("close", resolve));
    console.log(`harness exit=${exit}`);
    return exit;
  } finally {
    await cleanups.run();
  }
}

function bounded(promise, what, ms = 30_000) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out waiting for ${what}`)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

async function stopped(child, name) {
  if (child.exitCode !== null || child.signalCode !== null) return;
  const closed = new Promise((ok) => child.on("close", ok));
  // sudo forwards the signal to the command it runs.
  child.kill("SIGTERM");
  await bounded(closed, `${name} to exit`);
}

function done(child, what) {
  return new Promise((resolve, reject) => {
    child.on("error", reject);
    child.on("close", (code) => (code === 0 ? resolve() : reject(new Error(`${what} exited ${code}`))));
  });
}

/** A server that is still coming up has no event to subscribe to: retry, bounded. */
async function retryUntil(what, attempt) {
  const deadline = Date.now() + 30_000;
  for (;;) {
    try {
      return await attempt();
    } catch (error) {
      if (Date.now() > deadline) throw new Error(`${what}: ${error.message}`);
      await new Promise((resolve) => setImmediate(resolve));
    }
  }
}

/** One handshaken connection to a daemon's own socket, answering one request per line. */
async function daemon(env) {
  const socket = createConnection(path.join(env.FERRYX_RUNTIME_DIR, "daemon.sock"));
  const lines = [];
  let waiting;
  let buffered = "";
  socket.on("data", (chunk) => {
    buffered += chunk;
    for (let at = buffered.indexOf("\n"); at >= 0; at = buffered.indexOf("\n")) {
      lines.push(buffered.slice(0, at));
      buffered = buffered.slice(at + 1);
    }
    waiting?.();
  });
  socket.unref();
  const request = async (body) => {
    socket.write(`${JSON.stringify(body)}\n`);
    await bounded(new Promise((resolve) => (waiting = () => lines.length && resolve())), `the daemon's reply to ${body.type}`);
    const reply = JSON.parse(lines.shift());
    if (/error/i.test(reply.type)) {
      const { code = "", message = "" } = reply.error ?? reply;
      throw new Error(`${body.type}: ${code} ${message}`);
    }
    return reply;
  };
  await request({ type: "handshake", version: PROTOCOL_VERSION });
  return request;
}
