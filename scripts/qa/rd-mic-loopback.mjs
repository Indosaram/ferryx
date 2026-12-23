#!/usr/bin/env bun
// Microphone loopback harness: a real viewer session (`ferryx rd-probe --mic`) on this Linux
// machine talks into a paired host, and the harness measures what arrives.
//
//   bun scripts/qa/rd-mic-loopback.mjs --host <paired-host-id> --json out.json
//     [--ferryx <ferryx binary>] [--cli <ferryx-cli binary>]
//     [--same-graph]        the host is a test instance on this PipeWire graph: measure its
//                           "Ferryx Microphone" directly on the recorder's clock. Without it
//                           the ends share no clock: the uplink is only an upper bound (round
//                           trip less the reported downlink and, on Linux, the host loopback) and
//                           the run fails because stats_latency_agree cannot be checked. A real
//                           host is measured to 10 ms only with both ends on one recorder, e.g.
//                           the host's line out cabled into a second input of the viewer machine
//     [--netem-dev <dev>]   run the impaired pass with tc netem on this interface of this
//                           machine, the one that carries traffic to the host. Needs tc and root
//                           or passwordless sudo here, and nothing extra on the host. An
//                           interface that already has a root qdisc of its own is refused
//
// The harness never grants the microphone and never changes a default device. It exits 2 with
// {"error":"not_granted"} when the host owner has not allowed microphones.
import { createInterface } from "node:readline";
import { spawn } from "node:child_process";
import { copyFile, mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { watch } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

import { babble, chirpHoles, chirpSnrDb, chirpTrain, db, delaysMs, envelopeMatch, chirpStarts, impairedAudio, percentile, readFloats, readWav, rms, roundTripUplinkMs, sentFault, verdict, wav } from "./rd-mic-signal.mjs";
import { netem } from "./rd-mic-netem.mjs";
import { clockOffset, oneWay } from "./rd-mic-clock.mjs";
import { CLOCK_ECHO, LINUX_HOST_RECORD, LINUX_WAIT_MIC, STAMPER, clockWindows } from "./rd-mic-host.mjs";

const { values: args } = parseArgs({
  options: {
    host: { type: "string" },
    json: { type: "string" },
    ferryx: { type: "string", default: "ferryx" },
    cli: { type: "string", default: "ferryx-cli" },
    "same-graph": { type: "boolean", default: false },
    "netem-dev": { type: "string" },
    chirps: { type: "string", default: "60" },
  },
});
if (!args.host || !args.json) {
  console.error("usage: rd-mic-loopback.mjs --host <id> --json <file> [--ferryx <bin>] [--cli <bin>] [--same-graph] [--netem-dev <dev>]");
  process.exit(64);
}

// One per second. A minute of them shows whether the latency grows over the run.
const CHIRPS = Number(args.chirps);
const IMPAIRED_CHIRPS = 30;
const STEP_TIMEOUT_MS = 30_000;
const SPEECH = "The quick brown fox jumps over the lazy dog. Please confirm that you can hear me clearly. One, two, three, four, five.";
const NETEM = ["loss", "5%", "delay", "15ms", "30ms"];
const SPIKE = ["delay", "200ms", "100ms"];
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
    // Standalone: including alsa.conf would load the system's own default after this one.
    `pcm.!default {\n  type pipewire\n  playback_node "rdmic_out"\n  capture_node "rdmic_mic"\n}\nctl.!default {\n  type pipewire\n}\n`,
  );
  return { ...process.env, ALSA_CONFIG_PATH: alsa };
}

/** Records the named output ports side by side on one clock until `stop()`. */
async function record(work, name, sources) {
  // Raw samples: pw-record cannot write a WAV file with the three channels recorded here.
  const file = path.join(work, `${name}.f32`);
  const node = `rdmic_rec_${name}`;
  // pw-record writes through the stamper, which ties the samples to this machine's clock.
  const child = spawn(
    "sh",
    ["-c", ': > "$2" && mkfifo "$2.fifo" && { python3 -u -c "$1" "$3" "$2" < "$2.fifo" & shift 3; exec pw-record "$@" - > "$0"; }', `${file}.fifo`, STAMPER, file, String(sources.length),
      "--raw", "--target", "0", "--rate", "48000", "--channels", String(sources.length), "--format", "f32",
      "-P", `{ node.name=${node} }`],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  let clock = "";
  child.stdout.on("data", (chunk) => (clock += chunk));
  const exited = new Promise((resolve) => child.on("close", resolve));
  cleanups.push(async () => child.kill("SIGINT"));
  let complaint = "";
  child.stderr.on("data", (chunk) => (complaint += chunk));
  let inputs = [];
  await graphReaches(`recorder ${name}'s ports`, async () => {
    inputs = (await ports("-i")).filter((port) => port.startsWith(`${node}:`));
    return inputs.length === sources.length;
  }).catch(async (error) => {
    const graph = await run("pw-dump", [], { allowFailure: true });
    const seen = (await ports("-i")).filter(Boolean).join(", ");
    log(`graph at failure: ${graph}`);
    throw new Error(`${error.message}; pw-record exit=${child.exitCode} said "${complaint.trim()}"; input ports: ${seen}`);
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
  const frames = async () => Math.floor((await stat(file)).size / (4 * sources.length));
  const stop = async () => {
    child.kill("SIGINT");
    await bounded(exited, `recorder ${name} to stop`);
    await rm(`${file}.fifo`, { force: true });
    stop.clock = clockWindows(clock);
    // The recordings stay beside the report: a pass is judged from them.
    await copyFile(file, path.join(path.dirname(args.json), `${name}.f32`));
    return readFloats(await readFile(file), sources.length);
  };
  /** Resolves with the recording's position, in samples, once it has reached `seconds`. */
  stop.reaches = async (seconds) => {
    let watcher;
    try {
      return await bounded(
        new Promise((resolve, reject) => {
          const check = () => frames().then((at) => at >= seconds * 48_000 && resolve(at), reject);
          watcher = watch(file, check);
          check();
        }),
        `recorder ${name} to reach ${seconds} s`,
        (seconds + 30) * 1000,
      );
    } finally {
      watcher?.close();
    }
  };
  stop.position = frames;
  return stop;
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
    const uname = (await exec(["uname", "-s"], { allowFailure: !args["same-graph"] })).trim();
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
    /**
     * Records on the host until `stop()`: the Ferryx microphone and, on Linux, the output it is
     * looped back to, side by side on the host's clock. Resolves once samples are on disk.
     */
    const recordOnHost = async (name) => {
      const file = `rdmic-${name}-${process.pid}.${os === "linux" ? "raw" : "wav"}`;
      let said = "";
      const argv = os === "linux" ? ["sh", "-c", LINUX_HOST_RECORD, "sh", file, STAMPER] : [...commands.record(file), "-progress", "pipe:1"];
      const child = spawn(args.cli, ["exec", "--host", args.host, "-n", "--", ...argv], { stdio: ["ignore", "pipe", "inherit"] });
      const exited = new Promise((resolve) => child.on("close", resolve));
      const halt = async () => {
        if (child.exitCode === null) child.kill("SIGINT");
        await bounded(exited, `the host recorder ${name} to stop`);
      };
      cleanups.push(halt);
      await bounded(
        new Promise((resolve, reject) => {
          child.stdout.on("data", (chunk) => {
            said += chunk;
            if (/RD_HOST_RECORDING|out_time/.test(said)) resolve();
          });
          exited.then((code) => reject(new Error(`the host recorder ${name} exited ${code}: ${/RD_HOST_ERROR (.*)/.exec(said)?.[1] ?? "no reason given"}`)));
        }),
        `the host recorder ${name}'s first samples`,
      );
      return async () => {
        await halt();
        const bytes = await fetch(file);
        await writeFile(path.join(path.dirname(args.json), `host-${name}${path.extname(file)}`), bytes);
        if (os !== "linux") return { microphone: readWav(bytes)[0], looped: null };
        const [microphone, looped] = readFloats(bytes, 2);
        return { microphone, looped, clock: clockWindows(said) };
      };
    };
    /** Many timestamp exchanges with the host; null where it cannot answer them. */
    const clock = async () => {
      if (os !== "linux") return null;
      const child = spawn(args.cli, ["exec", "--host", args.host, "--", "python3", "-u", "-c", CLOCK_ECHO], { stdio: ["pipe", "pipe", "inherit"] });
      cleanups.push(async () => child.kill());
      const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
      const exchanges = [];
      for (let i = 0; i < 300; i += 1) {
        const sent = Number(process.hrtime.bigint());
        child.stdin.write("\n");
        const { value, done } = await bounded(lines.next(), "the host's clock to answer");
        if (done) return null;
        exchanges.push({ sent, theirs: Number(value), received: Number(process.hrtime.bigint()) });
      }
      child.stdin.end();
      return clockOffset(exchanges);
    };
    return { os, commands, start, fetch, exec, recordOnHost, clock };
  };
}

/** The viewer: a probe with the microphone on, stopped by closing its stdin. */
function startViewer(env) {
  const child = spawn(args.ferryx, ["rd-probe", args.host, "--mic", "--stop-on-eof", "--seconds", String(600 + CHIRPS)], {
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

async function main() {
  const work = await mkdtemp(path.join(process.env.TMPDIR ?? tmpdir(), "rdmic-"));
  cleanups.push(() => rm(work, { recursive: true, force: true }));
  const viewerEnv = await setUpViewerAudio(work);
  const viewer = startViewer(viewerEnv);
  await viewer.live;
  await graphReaches("the probe to record the viewer's virtual microphone", async () =>
    /^rdmic_mic:capture_\w+\n(?:  \|-> .*\n)*?  \|-> alsa_capture\./m.test(await run("pw-link", ["-l"])));
  const host = await hostShell()();
  log(`viewer microphone live; host is ${host.os}`);

  const micPort = /^ferryx_mic:/;
  if (args["same-graph"]) {
    await graphReaches("Ferryx Microphone", async () => (await ports("-o")).some((port) => micPort.test(port)));
  }
  const viewerPorts = [/^rdmic_mic:capture_/, /^rdmic_out:monitor_FL/];
  // The testbed's host loopback plays into this sink: its delay is read off the same recording.
  const hostSink = args["same-graph"] ? (await host.exec(["pactl", "get-default-sink"])).trim() : null;
  // The testbed's own share: the same input through one plain PipeWire virtual source, no Ferryx.
  if (args["same-graph"]) {
    const bypass = spawn("pw-loopback", ["--capture-props={ node.name=rdmic_bypass_in node.target=rdmic_mic node.dont-fallback=true }",
      "--playback-props={ node.name=rdmic_bypass media.class=Audio/Source }"], { stdio: "ignore" });
    cleanups.push(async () => bypass.kill("SIGINT"));
    await graphReaches("the bypass source", async () => (await ports("-o")).some((port) => /^rdmic_bypass:/.test(port)));
  }
  const sources = args["same-graph"] ? [...viewerPorts, micPort, /^rdmic_bypass:/, new RegExp(`^${hostSink}:monitor_FL`)] : viewerPorts;

  // A later pass that fails must not cost the measurements before it.
  const failures = [];
  const checks = [];
  let speechLevels = null;
  const pass = async (name, body) => {
    try {
      return await body();
    } catch (error) {
      failures.push(`${name}: ${error.message}`);
      log(failures.at(-1));
      return null;
    }
  };

  // Latency pass: chirps go in, come back through the host, and are timed on one clock.
  const chirpPass = async (name, count) => {
    // On the testbed both methods run in the latency pass, so that one checks the other.
    const stopHost = args["same-graph"] && name !== "latency" ? null : await host.recordOnHost(name);
    const before = stopHost ? await host.clock() : null;
    const stop = await record(work, name, sources);
    if (name === "latency") {
      log(`links:\n${await run("pw-link", ["-l"])}`);
      log(`graph:\n${await run("pw-top", ["-b", "-n", "2"], { allowFailure: true })}`);
    }
    const from = Date.now();
    await play(work, `${name}-chirps`, chirpTrain(count));
    const until = Date.now();
    const channels = await stop();
    log(`${name} levels dB: ${channels.map((samples) => db(rms(samples)).toFixed(1)).join(" ")}`);
    const [sent, returned, direct, bypass, looped] = channels;
    const after = before ? await host.clock() : null;
    const hostSide = stopHost ? await stopHost() : null;
    const onHost = hostSide && !args["same-graph"] ? hostSide : { microphone: direct, looped };
    const clocks = hostSide?.clock && before && after
      ? oneWay({ said: chirpStarts(sent, count), heard: chirpStarts(hostSide.microphone, count), viewer: stop.clock, host: hostSide.clock, before, after })
      : null;
    return { name, count, from, until, sent, returned, direct, bypass, onHost, clocks };
  };
  const startLoopback = async () => {
    if (host.os === "linux") await host.exec(["sh", "-c", LINUX_WAIT_MIC]);
    return host.start(host.commands.loopback);
  };
  const stopLoopback = await startLoopback();
  if (args["same-graph"]) {
    await graphReaches("the host loopback", async () => (await run("pw-link", ["-l"])).includes("ferryx_mic:"));
  }
  const clean = await chirpPass("latency", CHIRPS);
  await stopLoopback();

  // Speech pass: nothing plays on the host, so what arrives is the microphone as it was sent
  // through the product's own voice processing, which may treat speech unlike a test tone.
  const speech = await pass("speech", async () => {
    const file = path.join(work, "speech-source.wav");
    await run("espeak-ng", ["-w", file, "-s", "150", SPEECH]);
    const stop = await record(work, "speech", sources);
    await run("pw-play", ["--target", "rdmic_in", file]);
    const [sent, , received] = await stop();
    if (!received) return null;
    const match = envelopeMatch(sent, received);
    const sentDb = db(rms(sent));
    const receivedDb = db(rms(received));
    speechLevels = { sentDb, receivedDb };
    return {
      sent_db: round(sentDb),
      received_db: round(receivedDb),
      envelope_correlation: match && Math.round(match.correlation * 100) / 100,
      envelope_lag_ms: match && match.lagMs,
    };
  });

  // ERL pass: the host talks, the viewer stays silent; what reaches the microphone is echo.
  const erlDb = await pass("echo", async () => {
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
    return db(coupledLevel / Math.max(rms(residual, skip), 1e-6));
  });

  /** Plays `stimulus` into the microphone and returns what was sent and what the host got. */
  const hear = async (name, stimulus, during) => {
    const stopHost = args["same-graph"] ? null : await host.recordOnHost(name);
    const stop = await record(work, name, sources);
    const playing = play(work, name, stimulus);
    const marks = during ? await during(stop) : null;
    await playing;
    // The listener's tail: silence after the last word, so what arrives late is still recorded.
    await play(work, `${name}-tail`, new Float32Array(2 * 48_000));
    const channels = await stop();
    const onHost = stopHost ? await stopHost() : { microphone: channels[2] };
    return { stimulus, sent: channels[0], received: onHost.microphone, marks };
  };
  const hostLoopback = args["netem-dev"] ? await startLoopback() : null;
  const lossy = !args["netem-dev"] ? null : await pass("impaired", async () => {
    const link = netem(args["netem-dev"]);
    cleanups.push(link.clear);
    await link.apply(NETEM);
    const chirps = await chirpPass("impaired", IMPAIRED_CHIRPS);
    const loss = await hear("impaired-gaps", babble(20));
    // A one second jitter spike four seconds into the audio; recovery is timed from its end.
    const spike = await hear("impaired-spike", babble(14), async (recorder) => {
      await recorder.reaches(5);
      const spikeStart = await recorder.position();
      await link.apply(SPIKE);
      await recorder.reaches(spikeStart / 48_000 + 1);
      await link.apply(NETEM);
      return { spikeStart, spikeEnd: await recorder.position(), at: Date.now() };
    });
    await link.clear();
    return { chirps, loss, spike };
  });
  if (hostLoopback) await hostLoopback();

  const report = await viewer.finish();
  /** What one chirp pass measured, next to what the host reported meanwhile. */
  const measure = ({ name, count, from, until, sent, returned, direct, bypass, onHost, clocks }) => {
    const during = (samples) => samples.filter(([at]) => at >= from && at <= until);
    const median = (values) => percentile(values, 0.5);
    const stats = during(report.mic.latency);
    const statsMs = median(stats.map(([, us]) => us / 1000));
    const jitterMs = median(stats.map(([, , buffered]) => buffered));
    const captureMs = report.mic.captureLatencyUs / 1000;
    const roundTrip = delaysMs(sent, returned, count);
    const downstreamMs = (median(during(report.mic.downlink).map(([, us]) => us)) ?? Number.NaN) / 1000;
    // The harness's own loopback on the host: not part of anything a user hears.
    const loopbackMs = onHost.looped ? median(delaysMs(onHost.microphone, onHost.looped, count)) : null;
    const derived = roundTripUplinkMs(roundTrip, downstreamMs, loopbackMs);
    // Without a shared clock the two-clock figure stands only if its uncertainty is small enough.
    const verified = !args["same-graph"] && clocks?.verified === true;
    const uplink = args["same-graph"] ? delaysMs(sent, direct, count) : verified ? clocks.values : derived;
    const uncertaintyMs = verified ? round(clocks.uncertainty_ms) : 0;
    const p50 = median(uplink);
    const agreement = statsMs === null || p50 === null ? null : statsMs - p50;
    // On the host's own recording the chirps are located from the sent ones only on a shared clock.
    const holes = args["same-graph"] ? chirpHoles(sent, direct, count) : null;
    // The round trip less the reported downlink is only an upper bound: that report leaves out
    // 15 to 18 ms of the way back, so it cannot confirm the overlay to 10 ms.
    const agrees = !args["same-graph"] && !verified ? null : agreement !== null && Math.abs(agreement) + uncertaintyMs <= 10;
    checks.push({ name, count, arrived: uplink.length, fault: sentFault(sent, count), holes, agrees, uncertaintyMs });
    const edge = Math.min(10, Math.floor(uplink.length / 2));
    return {
      chirps_sent: count,
      chirps: uplink.length,
      silent_holes: holes,
      uplink_latency_ms: { p50: round(p50), p95: round(percentile(uplink, 0.95)), max: round(percentile(uplink, 1)) },
      stats_samples: stats.length,
      stats_latency_ms: round(statsMs),
      stats_latency_delta_ms: round(agreement),
      stats_latency_agree: agrees,
      latency_verified: agrees !== null,
      latency_uncertainty_ms: uncertaintyMs,
      two_clock: clocks && {
        p50: round(clocks.p50), p95: round(clocks.p95), uncertainty_ms: round(clocks.uncertainty_ms), clock_ms: round(clocks.clock_ms),
        viewer_recorder_ms: round(clocks.viewer_recorder_ms), host_recorder_ms: round(clocks.host_recorder_ms), drift_ppm: round(clocks.drift_ppm),
        // Where the recording on one clock is the truth: how far the two methods are apart.
        minus_direct_ms: args["same-graph"] ? round(clocks.p50 - p50) : null,
      },
      // Medians: device to callback; framing, voice processing, codec and network; the host's
      // jitter buffer; and what only the recording sees (the sink's and recorder's own delay).
      stages_ms: {
        capture: round(captureMs),
        encode_and_transit: statsMs === null ? null : round(statsMs - captureMs - jitterMs),
        jitter_buffer: round(jitterMs),
        beyond_stats: agreement === null ? null : round(-agreement),
      },
      latency_drift_ms: edge ? round(median(uplink.slice(-edge)) - median(uplink.slice(0, edge))) : null,
      uplink_series_ms: uplink.map(round),
      testbed_bypass_ms: bypass ? round(median(delaysMs(sent, bypass, count))) : null,
      round_trip: { chirps: roundTrip.length, p50: round(median(roundTrip)), p95: round(percentile(roundTrip, 0.95)) },
      downstream_ms: round(downstreamMs),
      derived_uplink_ms: round(median(derived)),
      host_loopback_ms: round(loopbackMs),
      // Round trip against the overlay: what the harness can check where no clock is shared.
      round_trip_delta_ms: statsMs === null || !derived.length ? null : round(statsMs - median(derived)),
      snr_db: round(chirpSnrDb(args["same-graph"] ? direct : returned, count)),
    };
  };
  let impaired = null;
  if (args["netem-dev"]) {
    impaired = { gap_ms_max: null, recovery_ms: null };
    if (lossy) {
      const { loss, spike } = lossy;
      const buffered = report.mic.latency.filter(([at]) => at < spike.marks.at - 1000).map(([, , ms]) => ms).slice(-5);
      impaired = {
        ...measure(lossy.chirps),
        ...impairedAudio(loss, { ...spike, ...spike.marks, bufferedMs: percentile(buffered, 0.5) }),
      };
    }
  }
  const measured = measure(clean);
  const { p50, p95 } = measured.uplink_latency_ms;
  const judged = verdict({ passes: checks, speech: speechLevels, directPath: report.directPath, p50, p95, impaired });
  const { target } = judged;
  failures.push(...judged.failures);
  log(`latency target: ${target ? (target.met ? "MET" : "MISSED") : "not applied to this path"} (p50 ${p50}, p95 ${p95})`);
  // One row per host report: milliseconds since the pass began, stats latency, jitter buffer depth.
  const statsSeries = report.mic.latency
    .filter(([at]) => at >= clean.from && at <= clean.until)
    .map(([at, us, buffered]) => [at - clean.from, round(us / 1000), buffered]);
  return {
    host_os: host.os,
    method: args["same-graph"] ? "direct-recording" : measured.latency_verified ? "two-clock" : "round-trip-upper-bound",
    // Signalling and the TCP stream stay on `signalling_route`; microphone datagrams leave it
    // once the media has moved to a direct UDP path.
    signalling_route: report.route,
    mic_path: report.directPath ? "direct-udp" : report.transportFinal,
    ...measured,
    target,
    stats_series: statsSeries,
    speech,
    erl_db: round(erlDb),
    loss_permille: report.mic.lossPermille,
    fec_frames: report.mic.fecFrames,
    plc_frames: report.mic.plcFrames,
    impaired,
    failures,
  };
}

let exit = 0;
try {
  const result = await main();
  await writeFile(args.json, `${JSON.stringify(result, null, 2)}\n`);
  console.log(JSON.stringify(result));
  if (result.failures.length > 0) exit = 1;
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
