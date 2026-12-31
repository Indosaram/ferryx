/**
 * Measures an installed app on a connected phone from the outside, so the current app and this one
 * get the same treatment.
 *
 *   bun native-app/qa/baseline/measure.ts --platform android --device <serial> --app com.ferryx.mobile --out <dir>
 *   bun native-app/qa/baseline/measure.ts --platform ios --device <udid> --app com.ferryx.mobile --out <dir>
 *
 * Options: --runs 10 (cold starts), --seconds 15 (recorded per start), --pause 60 (seconds between
 * starts), --swipes 20 (Android scrolling).
 *
 * Cold start is read from a screen recording: from the launch animation to the last visible change.
 * It therefore covers what the app loads after its first frame, which the system's own launch time
 * does not. A start that ends on an error or a loading screen settles too, so look at every
 * end-<n>.png before using the numbers. The pause is there because hosts refuse a phone that
 * reconnects too often and the app then shows errors instead of its list. Scrolling and memory need adb; an iPhone gets cold starts only.
 *
 * It stops and starts the app and swipes on its screen. The phone must be unlocked and idle, and the
 * app signed in with a list longer than the screen. Needs ffmpeg, and adb or Xcode 27.
 */
import { spawn } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";

import { parseFrames, parseFrameStats, parseMemory, percentile, settleTime } from "./analyze";

const { values: options } = parseArgs({
  options: {
    platform: { type: "string" },
    device: { type: "string" },
    app: { type: "string" },
    out: { type: "string" },
    runs: { type: "string", default: "10" },
    seconds: { type: "string", default: "15" },
    pause: { type: "string", default: "60" },
    swipes: { type: "string", default: "20" },
  },
});
const { platform, device, app, out } = options;
if ((platform !== "android" && platform !== "ios") || !device || !app || !out) {
  throw new Error("usage: measure.ts --platform android|ios --device <id> --app <id> --out <dir> [--runs 10] [--seconds 15] [--pause 60] [--swipes 20]");
}
const runs = Number(options.runs), seconds = Number(options.seconds), pause = Number(options.pause), swipes = Number(options.swipes);
mkdirSync(out, { recursive: true });

type Running = { done: Promise<string>; saw: (text: string) => Promise<void> };

/** Starts a command. done has its whole output; saw resolves once the output holds the text. */
function start(command: string, args: string[]): Running {
  const child = spawn(command, args, { stdio: ["ignore", "pipe", "pipe"] });
  let output = "";
  const waiting = new Set<() => void>();
  const collect = (chunk: Buffer) => {
    output += chunk.toString();
    for (const check of waiting) check();
  };
  child.stdout.on("data", collect);
  child.stderr.on("data", collect);
  const done = new Promise<string>((resolve, reject) => {
    child.on("error", reject);
    child.on("close", code => (code === 0 ? resolve(output) : reject(new Error(`${command} ${args.join(" ")} exited with ${code}:\n${output}`))));
  });
  const saw = (text: string) =>
    Promise.race([
      new Promise<void>(resolve => {
        const check = () => {
          if (!output.includes(text)) return;
          waiting.delete(check);
          resolve();
        };
        waiting.add(check);
        check();
      }),
      done.then(() => {
        if (!output.includes(text)) throw new Error(`${command} ended without printing ${text}:\n${output}`);
      }),
    ]);
  return { done, saw };
}
const run = (command: string, ...args: string[]) => start(command, args).done;
const shell = (command: string) => run("adb", "-s", device, "shell", command);
const devicectl = (...args: string[]) => run("xcrun", "devicectl", "device", ...args);

/** Milliseconds the launch in this recording took; undefined when it never settled. */
async function launchTime(recording: string): Promise<number | undefined> {
  const output = await run("ffmpeg", "-hide_banner", "-nostats", "-i", recording, "-vf", "scale=360:-2,select='gte(scene,0)',metadata=print:file=-", "-f", "null", "-");
  return settleTime(parseFrames(output), seconds);
}

async function recordAndroid(file: string, activity: string): Promise<{ systemMs: number }> {
  await shell(`am force-stop ${app}; input keyevent HOME`);
  const remote = "/data/local/tmp/ferryx-baseline.mp4";
  const recorder = start("adb", ["-s", device!, "shell", `echo recording; screenrecord --time-limit ${seconds} ${remote}`]);
  // screenrecord prints nothing when it starts; its file exists once the encoder runs.
  await recorder.saw("recording");
  await shell(`until [ -s ${remote} ]; do :; done`);
  const launch = await shell(`am start -W -n ${activity}`);
  await recorder.done;
  await run("adb", "-s", device!, "pull", remote, file);
  await shell(`rm -f ${remote}`);
  const total = launch.match(/TotalTime: (\d+)/);
  if (!total) throw new Error(`am start gave no launch time:\n${launch}`);
  return { systemMs: Number(total[1]) };
}

async function recordIos(file: string): Promise<void> {
  const recorder = start("xcrun", ["devicectl", "device", "capture", "screenrecording", "--device", device!, "--duration", String(seconds), "--destination", file]);
  await recorder.saw("Recording");
  await devicectl("process", "launch", "--device", device!, "--terminate-existing", app!);
  await recorder.done;
}

let activity = "";
const report: Record<string, unknown> = { app, platform, device, date: new Date().toISOString() };
if (platform === "android") {
  const launcher = await shell(`cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER ${app}`);
  activity = launcher.trim().split("\n").at(-1)!;
  if (!activity.startsWith(`${app}/`)) throw new Error(`${app} has no launcher activity:\n${launcher}`);
  report.model = (await shell("getprop ro.product.model")).trim();
  report.system = (await shell("getprop ro.build.version.release")).trim();
  report.appVersion = (await shell(`dumpsys package ${app}`)).match(/versionName=(\S+)/)?.[1];
}

const settled: (number | undefined)[] = [], system: number[] = [];
for (let i = 0; i < runs; i++) {
  if (i) await sleep(pause * 1000);
  const file = join(out, `start-${i}.mp4`);
  if (platform === "android") system.push((await recordAndroid(file, activity)).systemMs);
  else await recordIos(file);
  settled.push(await launchTime(file));
  await run("ffmpeg", "-y", "-loglevel", "error", "-i", file, "-vf", "scale=360:-2", "-fps_mode", "passthrough", "-update", "1", join(out, `end-${i}.png`));
  console.log(`start ${i + 1}/${runs}: settled ${settled.at(-1) ?? "never"} ms${system.length ? `, first frame ${system.at(-1)} ms` : ""}`);
}
const usable = settled.filter(ms => ms !== undefined);
report.coldStart = {
  settledMs: settled,
  p50: percentile(usable, 50),
  p95: percentile(usable, 95),
  ...(platform === "android" && { firstFrameMs: system, firstFrameP50: percentile(system, 50), firstFrameP95: percentile(system, 95) }),
};

if (platform === "android") {
  const size = (await shell("wm size")).match(/(\d+)x(\d+)\s*$/);
  if (!size) throw new Error("wm size gave no screen size");
  const x = Math.round(Number(size[1]) / 2), low = Math.round(Number(size[2]) * 0.7), high = Math.round(Number(size[2]) * 0.35);
  const before = parseMemory(await shell(`dumpsys meminfo --package ${app}`));
  await shell(`dumpsys gfxinfo ${app} reset >/dev/null`);
  await shell(`i=0; while [ $i -lt ${swipes} ]; do input swipe ${x} ${low} ${x} ${high} 200; input swipe ${x} ${high} ${x} ${low} 200; i=$((i+1)); done`);
  const raw = await shell(`dumpsys gfxinfo ${app}`);
  writeFileSync(join(out, "gfxinfo.txt"), raw);
  report.scroll = parseFrameStats(raw);
  report.memoryKb = { before, after: parseMemory(await shell(`dumpsys meminfo --package ${app}`)) };
}

writeFileSync(join(out, "report.json"), `${JSON.stringify(report, null, 2)}\n`);
console.log(JSON.stringify(report, null, 2));
