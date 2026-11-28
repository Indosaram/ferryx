import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";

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

const result = spawnSync(process.execPath, [cli, ...process.argv.slice(2)], {
  cwd: fileURLToPath(new URL("..", import.meta.url)),
  stdio: "inherit",
});
if (result.error) throw result.error;
process.exit(result.status ?? 1);
