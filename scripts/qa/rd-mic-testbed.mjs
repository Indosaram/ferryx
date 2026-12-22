#!/usr/bin/env bun
// A two-machine microphone testbed on one Linux box, for rd-mic-loopback.mjs.
//
//   bun scripts/qa/rd-mic-testbed.mjs --ferryx <bin> --cli <bin> --out <dir>
//     --relay-bin <ferryx-relay>     paired hosts are reached through a relay; a local one is run
//     [--relay-only]                 keep media on the relay (no direct UDP path)
//     [--grant off]                  leave the owner's microphone grant off
//     [--impair]                     run the harness's netem pass on the viewer's veth
//
// Host and viewer are separate Ferryx daemons (own runtime, data and home directories) in two
// network namespaces joined by a veth pair this script creates, sharing one private PipeWire
// graph with no hardware devices. The grant is set the way the owner's settings set it: a
// `remoteDesktopHostSet` request on the test host's own daemon socket. Needs passwordless sudo
// (namespaces), pipewire, wireplumber, pipewire-pulse, pipewire-alsa, pactl and Xvfb.
import { spawn } from "node:child_process";
import { createWriteStream } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createConnection, createServer } from "node:net";
import { homedir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

const HOST_IP = "10.77.0.1";
const VIEWER_IP = "10.77.0.2";
const GATEWAY_PORT = 43817;
const RELAY_PORT = 43818;
const PROTOCOL_VERSION = 6;

const { values: args } = parseArgs({
  options: {
    ferryx: { type: "string" },
    cli: { type: "string" },
    out: { type: "string" },
    "relay-bin": { type: "string" },
    grant: { type: "string", default: "on" },
    "relay-only": { type: "boolean", default: false },
    impair: { type: "boolean", default: false },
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
    console.error("usage: rd-mic-testbed.mjs --ferryx <bin> --cli <bin> --out <dir> [--relay-bin <bin>] [--grant off] [--impair]");
    return 64;
  }
  const out = path.resolve(args.out);
  await mkdir(out, { recursive: true });
  await mkdir(path.join(homedir(), ".cache/vtmp"), { recursive: true });
  const root = await mkdtemp(path.join(homedir(), ".cache/vtmp/rdmic-"));
  const cleanups = [() => rm(root, { recursive: true, force: true })];
  const id = process.pid % 100000;
  const hostNs = `rdm-h${id}`;
  const viewerNs = `rdm-v${id}`;
  const sudo = (...argv) => done(spawn("sudo", ["-n", ...argv], { stdio: ["ignore", "inherit", "inherit"] }), argv.join(" "));

  try {
    for (const ns of [hostNs, viewerNs]) {
      await sudo("ip", "netns", "add", ns);
      cleanups.push(() => sudo("ip", "netns", "del", ns));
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
      FERRYX_MACHINE_TOKEN: "rd-mic-testbed-token",
      FERRYX_DEPLOYMENT_MODE: "selfhost",
      // PIN pairing sends its authentication in the clear: the testbed's own relay allows it.
      FERRYX_RELAY_REQUIRE_E2E: "0",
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
    const hostEnv = await instance("host");
    const viewerEnv = await instance("viewer");

    // Every process runs as this user inside its namespace.
    const inNs = (ns, env, argv) => [
      "-n", "ip", "netns", "exec", ns, "setpriv", `--reuid=${process.getuid()}`, `--regid=${process.getgid()}`,
      "--init-groups", "env", "-i", ...Object.entries(env).map(([key, value]) => `${key}=${value}`), ...argv,
    ];
    const start = (name, ns, env, argv, ready) => {
      const child = spawn("sudo", inNs(ns, env, argv), { stdio: ["ignore", "pipe", "pipe"], detached: true });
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
      cleanups.push(async () => {
        if (child.exitCode !== null) return;
        const closed = new Promise((ok) => child.on("close", ok));
        // sudo forwards the signal to the command it runs.
        child.kill("SIGTERM");
        await bounded(closed, `${name} to exit`);
      });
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
    start("wireplumber", hostNs, hostEnv, ["wireplumber"]);
    start("pipewire-pulse", hostNs, hostEnv, ["pipewire-pulse"]);
    await retryUntil("the private Pulse server", () => tool(["pactl", "info"]));
    await tool(["pactl", "load-module", "module-null-sink", "sink_name=host_out", "rate=48000"]);
    await retryUntil("the host_out sink", () => tool(["sh", "-c", "pactl list short sinks | grep -q host_out"]));
    // Default sinks live in the session manager's metadata, which may not be up yet.
    await retryUntil("the session manager's default sink", () => tool(["pactl", "set-default-sink", "host_out"]));
    const display = await start("xvfb", hostNs, hostEnv, ["Xvfb", "-displayfd", "1", "-screen", "0", "1280x720x24", "-nolisten", "tcp"], /^(\d+)$/m);
    hostEnv.DISPLAY = `:${display[1]}`;

    let port = GATEWAY_PORT;
    if (args["relay-bin"]) {
      port = RELAY_PORT;
      await start("relay", hostNs, hostEnv, [args["relay-bin"], "--port", String(RELAY_PORT), "--machine-token", shared.FERRYX_MACHINE_TOKEN], /listening|bound|ferryx-relay/i);
    }
    await start("host-daemon", hostNs, { ...hostEnv, ...(args["relay-bin"] ? { FERRYX_RELAY_URL: `http://127.0.0.1:${RELAY_PORT}` } : {}) }, [args.ferryx, "--daemon"], /FERRYX_DAEMON_READY/);
    await start("viewer-daemon", viewerNs, viewerEnv, [args.ferryx, "--daemon"], /FERRYX_DAEMON_READY/);
    const hostRpc = await daemon(hostEnv);
    await hostRpc({
      type: "remoteConfigure",
      config: args["relay-bin"]
        ? { mode: "relay", port: GATEWAY_PORT, allowControl: true, relayUrl: `http://127.0.0.1:${RELAY_PORT}` }
        : { mode: "localNetwork", port: GATEWAY_PORT, allowControl: true },
    });
    const state = await hostRpc({
      type: "remoteDesktopHostSet",
      enabled: true,
      allowInput: false,
      allowClipboard: false,
      allowMicrophone: args.grant !== "off",
    });
    console.log(`host grant: allowMicrophone=${state.state.allowMicrophone}`);
    const gateway = await hostRpc({ type: "remoteGetStatus" });
    console.log(`host gateway: ${JSON.stringify({ mode: gateway.status?.mode, port: gateway.status?.port, running: gateway.status?.isRunning, bound: gateway.status?.boundAddress, gate: gateway.status?.gateReason, relay: gateway.status?.relayConnected })}`);
    // The gateway may listen on another port than the one asked for: forward the one it reports.
    if (!args["relay-bin"]) port = gateway.status.port;
    await start("forward", viewerNs, viewerEnv, [process.execPath, path.resolve(import.meta.path), "--forward", String(port)], /FORWARDING/);
    await sudo("ip", "netns", "exec", hostNs, "ss", "-ltnp");
    // In relay mode the daemon's relay connection is still being established here.
    const code = await retryUntil("a pairing code", () => hostRpc({ type: "remoteCreateMachinePairingCode" }));
    // Both the LAN gateway and the relay take the bare origin; the relay routes by the PIN.
    const relayOrigin = `http://127.0.0.1:${port}`;
    console.log(`pairing against ${relayOrigin} (viewer loopback, forwarded to ${HOST_IP}:${port})`);
    const viewerRpc = await daemon(viewerEnv);
    let paired;
    try {
      paired = await viewerRpc({
        type: "pairedHostPair",
        request: { relayOrigin, pin: code.code, displayLabel: "rd-mic-testbed" },
      });
    } catch (error) {
      // What the paired client's route shape answers, without any credential.
      const probe = `${relayOrigin}/host/probe/api/v1/capabilities`;
      await sudo("ip", "netns", "exec", viewerNs, "curl", "-sS", "-m", "10", "-w", "\nprobe status=%{http_code}\n", "-r", "0-199", probe);
      throw error;
    }
    const hostId = paired.host.hostId;
    console.log(`paired through the relay; media ${args["relay-only"] ? "relayed" : "may go direct"}`);

    const json = path.join(out, "harness.json");
    const harness = spawn(
      "sudo",
      inNs(viewerNs, { ...viewerEnv, ...(args["relay-only"] ? { FERRYX_RD_DIRECT_PATH: "0" } : {}), TMPDIR: root }, [
        process.execPath, path.join(import.meta.dir, "rd-mic-loopback.mjs"),
        "--host", hostId, "--json", json, "--ferryx", args.ferryx, "--cli", args.cli, "--same-graph",
        ...(args.impair ? ["--netem-dev", `rdmv${id}`] : []),
      ]),
      { stdio: "inherit" },
    );
    const exit = await new Promise((resolve) => harness.on("close", resolve));
    console.log(`harness exit=${exit}`);
    return exit;
  } finally {
    for (const cleanup of cleanups.reverse()) {
      await cleanup().catch((error) => console.error(`cleanup: ${error.message}`));
    }
  }
}

function bounded(promise, what, ms = 30_000) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out waiting for ${what}`)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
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
