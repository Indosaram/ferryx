import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { NDK_VERSION } from "./android-patches.mjs";
import { scanBuildOutputs } from "./check-release-secrets.mjs";
import { mailSettingsWarning } from "./mail-settings.mjs";
import { nativeBuildEnv } from "./native-env.mjs";

// Resolve the Tauri CLI without assuming a repo-root node_modules: prefer the
// package's own install (mobile/node_modules), then fall back to the monorepo root.
const candidates = [
  new URL("../node_modules/@tauri-apps/cli/tauri.js", import.meta.url),
  new URL("../../node_modules/@tauri-apps/cli/tauri.js", import.meta.url),
].map((u) => fileURLToPath(u));

const cli = candidates.find((p) => existsSync(p));
if (!cli) {
  console.error("tauri CLI not found; run \`bun add -d @tauri-apps/cli\` in mobile/");
  process.exit(1);
}

const { bundle } = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
const env = nativeBuildEnv(process.env, process.argv[2], {
  host: process.platform,
  iosMinimum: bundle.iOS.minimumSystemVersion,
  androidApi: bundle.android.minSdkVersion,
  ndkVersion: NDK_VERSION,
  exists: existsSync,
});

const warning = mailSettingsWarning(process.argv.slice(2), env);
if (warning) console.warn(warning);

const result = spawnSync(process.execPath, [cli, ...process.argv.slice(2)], {
  env,
  cwd: fileURLToPath(new URL("..", import.meta.url)),
  stdio: "inherit",
});
if (result.error) throw result.error;
if (result.status === 0 && process.argv[2] === "android" && process.argv[3] === "build") {
  const outputs = fileURLToPath(new URL("../src-tauri/gen/android/app/build/outputs", import.meta.url));
  const scanned = scanBuildOutputs(outputs);
  const leaks = scanned.filter(({ hits }) => hits.length > 0);
  if (scanned.length === 0 || leaks.length > 0) {
    console.error(scanned.length === 0
      ? `release scan: the build left no APK or AAB under ${outputs}`
      : `a Google client secret is in the release: ${leaks.map(({ file, hits }) => `${file} (${hits.join(", ")})`).join("; ")}`);
    process.exit(1);
  }
  console.log(`release scan: no Google client secret in ${scanned.length} Android artifact(s)`);
}
// Again after the build output, where it is read.
if (warning) console.warn(warning);
process.exit(result.status ?? 1);
