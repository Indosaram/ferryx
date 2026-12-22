#!/usr/bin/env bun
// Microphone loopback harness: a real viewer session (`ferryx rd-probe --mic`) on this Linux
// machine talks into a paired host, and the harness measures what arrives.
//
//   bun scripts/qa/rd-mic-loopback.mjs --host <paired-host-id> --json out.json
//     [--ferryx <ferryx binary>] [--cli <ferryx-cli binary>]
//     [--same-graph]        the host is a test instance on this PipeWire graph: measure its
//                           "Ferryx Microphone" directly on the recorder's clock
//     [--netem-dev <dev>]   run the impaired pass with tc netem on this interface (only one
//                           the caller created)
//
// The harness never grants the microphone and never changes a default device. It exits 2 with
// {"error":"not_granted"} when the host owner has not allowed microphones.
import { spawn } from "node:child_process";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { watch } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

import { babble, chirpSnrDb, chirpTrain, db, delaysMs, longestGapMs, percentile, readWav, rms, wav } from "./rd-mic-signal.mjs";

const { values: args } = parseArgs({
  options: {
    host: { type: "string" },
    json: { type: "string" },
    ferryx: { type: "string", default: "ferryx" },
    cli: { type: "string", default: "ferryx-cli" },
    "same-graph": { type: "boolean", default: false },
    "netem-dev": { type: "string" },
  },
});
if (!args.host || !args.json) {
  console.error("usage: rd-mic-loopback.mjs --host <id> --json <file> [--ferryx <bin>] [--cli <bin>] [--same-graph] [--netem-dev <dev>]");
  process.exit(64);
}

const CHIRPS = 20;
const STEP_TIMEOUT_MS = 30_000;
const NETEM = ["netem", "loss", "5%", "delay", "15ms", "30ms"];
const cleanups = [];
const log = (message) => console.error(`[rd-mic] ${message}`);
const round = (value) => (value === null || value === undefined ? null : Math.round(value * 10) / 10);

function bounded(promise, what, ms = STEP_TIMEOUT_MS) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out waiting for ${what}`)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

/** Runs a command to completion and returns its stdout; a failure carries its stderr. */
function run(command, argv, { env, allowFailure = false } = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, argv, { env: env ?? process.env, stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => (stdout += chunk));
    child.stderr.on("data", (chunk) => (stderr += chunk));
    child.on("error", reject);
    child.on("close", (code) => {
      if (code === 0 || allowFailure) resolve(stdout);
      else reject(new Error(`${command} ${argv.join(" ")} exited ${code}: ${stderr.trim()}`));
    });
  });
}

/** Resolves once `check` holds, re-checking whenever PipeWire reports a graph change. */
async function graphReaches(what, check) {
  const monitor = spawn("pw-mon", ["--no-colors"], { stdio: ["ignore", "pipe", "ignore"] });
  try {
    await bounded(
      new Promise((resolve, reject) => {
        let busy = false;
        let again = false;
        const probe = async () => {
          if (busy) return void (again = true);
          busy = true;
          try {
            do {
              again = false;
              if (await check()) return resolve();
            } while (again);
          } catch (error) {
            reject(error);
          } finally {
            busy = false;
          }
        };
        monitor.stdout.on("data", probe);
        monitor.on("error", reject);
        void probe();
      }),
      what,
    );
  } finally {
    monitor.kill();
  }
}

const ports = async (flag) => (await run("pw-link", [flag])).split("\n").map((line) => line.trim());

async function loadModule(...argv) {
  const id = (await run("pactl", ["load-module", ...argv])).trim();
  cleanups.push(() => run("pactl", ["unload-module", id], { allowFailure: true }));
  return id;
}

/** (a) the viewer's virtual input and (b) the acoustic coupling of its playback into it. */
async function setUpViewerAudio(work) {
  const defaults = async () => [await run("pactl", ["get-default-sink"]), await run("pactl", ["get-default-source"])];
  const before = await defaults();
  cleanups.push(async () => {
    const after = await defaults();
    if (after[0] !== before[0]) await run("pactl", ["set-default-sink", before[0].trim()]);
    if (after[1] !== before[1]) await run("pactl", ["set-default-source", before[1].trim()]);
  });
  await loadModule("module-null-sink", "sink_name=rdmic_in", "rate=48000", "channels=1", "channel_map=mono");
  await loadModule("module-remap-source", "master=rdmic_in.monitor", "source_name=rdmic_mic", "channels=1", "channel_map=mono");
  await loadModule("module-null-sink", "sink_name=rdmic_out", "rate=48000");
  const coupling = await loadModule("module-loopback", "source=rdmic_out.monitor", "sink=rdmic_in", "latency_msec=40");
  // 52057 of 65536 is -6 dB on PulseAudio's cubic volume scale.
  const inputs = await run("pactl", ["list", "sink-inputs"]);
  const input = inputs.split("Sink Input #").find((block) => new RegExp(`Owner Module: ${coupling}\\b`).test(block));
  if (!input) throw new Error("the coupling loopback has no sink input");
  await run("pactl", ["set-sink-input-volume", input.split("\n")[0].trim(), "52057"]);

  // Only the probe sees these devices as its defaults.
  const alsa = path.join(work, "asound.conf");
  await writeFile(
    alsa,
    `</usr/share/alsa/alsa.conf>\npcm.!default {\n  type pipewire\n  playback_node "rdmic_out"\n  capture_node "rdmic_mic"\n}\n`,
  );
  return { ...process.env, ALSA_CONFIG_PATH: alsa };
}

/** Records the named output ports side by side on one clock until `stop()`. */
async function record(work, name, sources) {
  const file = path.join(work, `${name}.wav`);
  const node = `rdmic_rec_${name}`;
  const child = spawn(
    "pw-record",
    ["--target", "0", "--rate", "48000", "--channels", String(sources.length), "--format", "f32",
      "-P", `{ node.name=${node} }`, file],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  const exited = new Promise((resolve) => child.on("close", resolve));
  cleanups.push(async () => child.kill("SIGINT"));
  let inputs = [];
  await graphReaches(`recorder ${name}'s ports`, async () => {
    inputs = (await ports("-i")).filter((port) => port.startsWith(`${node}:`));
    return inputs.length === sources.length;
  });
  for (const [index, source] of sources.entries()) {
    let output;
    await graphReaches(`the port of ${source}`, async () => {
      output = (await ports("-o")).find((port) => source.test(port));
      return output !== undefined;
    });
    await run("pw-link", [output, inputs[index]]);
  }
  // The start marker: samples are on disk, so the links are live.
  const started = (await stat(file)).size;
  await bounded(
    new Promise((resolve) => {
      const watcher = watch(file, async () => {
        if ((await stat(file)).size > started + 4096) {
          watcher.close();
          resolve();
        }
      });
    }),
    `recorder ${name}'s first samples`,
  );
  return async () => {
    child.kill("SIGINT");
    await bounded(exited, `recorder ${name} to stop`);
    return readWav(await readFile(file));
  };
}

async function play(work, name, samples, sink = "rdmic_in") {
  const file = path.join(work, `${name}.wav`);
  await writeFile(file, wav(samples));
  await run("pw-play", ["--target", sink, file]);
}

/** Commands on the host, through the paired connection. */
function hostShell() {
  const exec = (argv, options) => run(args.cli, ["exec", "--host", args.host, "-n", "--", ...argv], options);
  return async () => {
    const uname = (await exec(["uname", "-s"], { allowFailure: true })).trim();
    const os = uname === "Linux" ? "linux" : uname === "Darwin" ? "macos" : "windows";
    const noise = "anoisesrc=r=48000:a=0.25:d=8";
    const commands = {
      linux: {
        // "Ferryx Microphone" played to the host's default output.
        loopback: ["pw-loopback", "--capture-props={ node.target=ferryx_mic node.dont-fallback=true }"],
        farEnd: ["sh", "-c", "head -c 768000 /dev/urandom | pw-play --raw --format s16 --rate 48000 --channels 1 --volume 0.25 -"],
        record: (file) => ["pw-record", "--target", "ferryx_mic", "--rate", "48000", "--channels", "1", "--format", "f32", file],
      },
      macos: {
        loopback: ["ffmpeg", "-nostdin", "-f", "avfoundation", "-i", ":Ferryx Microphone", "-f", "audiotoolbox", "-"],
        farEnd: ["ffmpeg", "-nostdin", "-f", "lavfi", "-i", noise, "-f", "audiotoolbox", "-"],
        record: (file) => ["ffmpeg", "-nostdin", "-y", "-f", "avfoundation", "-i", ":Ferryx Microphone", "-ac", "1", "-ar", "48000", "-c:a", "pcm_f32le", file],
      },
      windows: {
        loopback: ["ffplay", "-nodisp", "-fflags", "nobuffer", "-f", "dshow", "-i", "audio=Ferryx Microphone"],
        farEnd: ["ffplay", "-nodisp", "-autoexit", "-f", "lavfi", "-i", noise],
        record: (file) => ["ffmpeg", "-nostdin", "-y", "-f", "dshow", "-i", "audio=Ferryx Microphone", "-ac", "1", "-ar", "48000", "-c:a", "pcm_f32le", file],
      },
    }[os];
    /** Starts a command on the host and returns its stop function. */
    const start = (argv) => {
      const child = spawn(args.cli, ["exec", "--host", args.host, "-n", "--", ...argv], { stdio: "ignore" });
      const exited = new Promise((resolve) => child.on("close", resolve));
      const stop = async () => {
        // Closing the exec connection ends the command on the host.
        if (child.exitCode === null) child.kill("SIGINT");
        await bounded(exited, `${argv[0]} to stop`);
      };
      cleanups.push(stop);
      return stop;
    };
    const fetch = async (file) => {
      const encode = os === "windows"
        ? ["powershell", "-NoProfile", "-Command", `[Convert]::ToBase64String([IO.File]::ReadAllBytes('${file}'))`]
        : ["sh", "-c", `base64 < '${file}' && rm '${file}'`];
      return Buffer.from((await exec(encode)).replace(/\s+/g, ""), "base64");
    };
    return { os, commands, start, fetch, exec };
  };
}

/** The viewer: a probe with the microphone on, stopped by closing its stdin. */
function startViewer(env) {
  const child = spawn(args.ferryx, ["rd-probe", args.host, "--mic", "--stop-on-eof", "--seconds", "600"], {
    env,
    stdio: ["pipe", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  let live;
  const isLive = new Promise((resolve) => (live = resolve));
  child.stdout.on("data", (chunk) => (stdout += chunk));
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
    process.stderr.write(chunk);
    if (stderr.includes("RD_PROBE_MIC_LIVE")) live();
  });
  const report = new Promise((resolve, reject) => {
    child.on("error", reject);
    child.on("close", (code) => {
      const line = stdout.trim().split("\n").pop();
      try {
        resolve({ code, body: JSON.parse(line) });
      } catch {
        reject(new Error(`rd-probe exited ${code} without a report: ${stderr.slice(-2000)}`));
      }
    });
  });
  cleanups.push(async () => child.kill());
  return {
    live: bounded(
      Promise.race([
        isLive,
        report.then(({ code, body }) => {
          throw Object.assign(new Error(body.error ?? `rd-probe ended early (${code})`), { exit: code });
        }),
      ]),
      "the viewer microphone to go live",
      60_000,
    ),
    finish: async () => {
      child.stdin.end();
      const { code, body } = await bounded(report, "the viewer to end");
      if (code !== 0) throw Object.assign(new Error(body.error), { exit: code });
      return body;
    },
  };
}

async function netem(device, rule) {
  const tc = (...argv) => run(process.getuid() === 0 ? "tc" : "sudo", [...(process.getuid() === 0 ? [] : ["-n", "tc"]), ...argv]);
  await tc("qdisc", "replace", "dev", device, "root", ...rule);
  return () => tc("qdisc", "del", "dev", device, "root").catch((error) => log(`netem removal: ${error.message}`));
}

async function main() {
  const work = await mkdtemp(path.join(process.env.TMPDIR ?? tmpdir(), "rdmic-"));
  cleanups.push(() => rm(work, { recursive: true, force: true }));
  const viewerEnv = await setUpViewerAudio(work);
  const viewer = startViewer(viewerEnv);
  await viewer.live;
  const host = await hostShell()();
  log(`viewer microphone live; host is ${host.os}`);

  const micPort = /^ferryx_mic:/;
  if (args["same-graph"]) {
    await graphReaches("Ferryx Microphone", async () => (await ports("-o")).some((port) => micPort.test(port)));
  }
  const viewerPorts = [/^rdmic_mic:capture_/, /^rdmic_out:monitor_FL/];
  const sources = args["same-graph"] ? [...viewerPorts, micPort] : viewerPorts;

  // Latency pass: chirps go in, come back through the host, and are timed on one clock.
  const stopLoopback = host.start(host.commands.loopback);
  if (args["same-graph"]) {
    await graphReaches("the host loopback", async () => (await run("pw-link", ["-l"])).includes("ferryx_mic:"));
  }
  const stopLatency = await record(work, "latency", sources);
  const latencyFrom = Date.now();
  await play(work, "chirps", chirpTrain(CHIRPS));
  const latencyUntil = Date.now();
  const [sent, returned, direct] = await stopLatency();
  await stopLoopback();

  // ERL pass: the host talks, the viewer stays silent; what reaches the microphone is echo.
  const hostRecording = args["same-graph"] ? null : `rdmic-erl-${process.pid}.wav`;
  const stopHostRecording = hostRecording ? host.start(host.commands.record(hostRecording)) : null;
  const stopEcho = await record(work, "echo", sources);
  await bounded(host.exec(host.commands.farEnd), "the far-end noise to finish", 60_000);
  const echo = await stopEcho();
  if (stopHostRecording) await stopHostRecording();
  const residual = hostRecording ? readWav(await host.fetch(hostRecording))[0] : echo[2];
  const coupled = echo[0];
  // The canceller's first two seconds of adaptation are not the steady state IS-3 describes.
  const skip = 2 * 48_000;
  const coupledLevel = rms(coupled, skip);
  if (coupledLevel < 1e-4) throw new Error("no coupled playback reached the viewer input; ERL is unmeasurable");
  const erlDb = db(coupledLevel / Math.max(rms(residual, skip), 1e-6));

  let impaired = null;
  if (args["netem-dev"]) {
    if (!args["same-graph"]) throw new Error("the impaired pass records the host microphone and needs --same-graph");
    const clear = await netem(args["netem-dev"], NETEM);
    cleanups.push(clear);
    const stopImpaired = await record(work, "impaired", sources);
    await play(work, "babble", babble(20));
    const [, , lossy] = await stopImpaired();
    // A one second jitter spike; recovery is timed from its end.
    const spike = await netem(args["netem-dev"], ["netem", "delay", "200ms", "100ms"]);
    await play(work, "spike", babble(1));
    await spike();
    const spikeEnd = Date.now();
    await play(work, "after-spike", babble(6));
    impaired = { gap_ms_max: longestGapMs(lossy), spikeEnd };
  }

  const report = await viewer.finish();
  const inPass = report.mic.latency.filter(([at]) => at >= latencyFrom && at <= latencyUntil);
  const statsMs = percentile(inPass.map(([, us]) => us / 1000), 0.5);
  const roundTrip = delaysMs(sent, returned, CHIRPS);
  const downlink = report.mic.downlink.filter(([at]) => at >= latencyFrom && at <= latencyUntil);
  const downstreamMs = (percentile(downlink.map(([, us]) => us), 0.5) ?? Number.NaN) / 1000;
  const derived = roundTrip.map((ms) => ms - downstreamMs);
  const uplink = args["same-graph"] ? delaysMs(sent, direct, CHIRPS) : derived;
  if (uplink.length < CHIRPS / 2) throw new Error(`only ${uplink.length} of ${CHIRPS} chirps arrived`);
  const p50 = percentile(uplink, 0.5);
  if (impaired) {
    const settled = report.mic.latency.find(([at, , buffered]) => at >= impaired.spikeEnd && buffered < 60);
    impaired = { gap_ms_max: impaired.gap_ms_max, recovery_ms: settled ? settled[0] - impaired.spikeEnd : null };
  }
  return {
    host_os: host.os,
    method: args["same-graph"] ? "direct-recording" : "round-trip-minus-downstream",
    route: report.route,
    direct_path: report.directPath,
    chirps: uplink.length,
    uplink_latency_ms: { p50: round(p50), p95: round(percentile(uplink, 0.95)) },
    stats_latency_ms: round(statsMs),
    stats_latency_delta_ms: statsMs === null ? null : round(statsMs - p50),
    stats_latency_agree: statsMs !== null && Math.abs(statsMs - p50) <= 10,
    round_trip_ms: { p50: round(percentile(roundTrip, 0.5)), p95: round(percentile(roundTrip, 0.95)) },
    downstream_ms: round(downstreamMs),
    derived_uplink_ms: round(percentile(derived, 0.5)),
    latency_drift_ms: round(percentile(uplink.slice(-5), 0.5) - percentile(uplink.slice(0, 5), 0.5)),
    erl_db: round(erlDb),
    snr_db: round(chirpSnrDb(args["same-graph"] ? direct : returned, CHIRPS)),
    loss_permille: report.mic.lossPermille,
    fec_frames: report.mic.fecFrames,
    plc_frames: report.mic.plcFrames,
    impaired,
  };
}

let exit = 0;
try {
  const result = await main();
  await writeFile(args.json, `${JSON.stringify(result, null, 2)}\n`);
  console.log(JSON.stringify(result));
} catch (error) {
  exit = error.exit === 2 ? 2 : 1;
  await writeFile(args.json, `${JSON.stringify({ error: error.message })}\n`);
  console.error(`[rd-mic] ${error.message}`);
} finally {
  for (const cleanup of cleanups.reverse()) {
    await cleanup().catch((error) => log(`cleanup: ${error.message}`));
  }
}
process.exit(exit);
