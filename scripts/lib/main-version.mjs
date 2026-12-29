// Every shipped build carries a version that is already on origin/main. Otherwise whatever is built
// from main next (the relay, a nightly, the next app) reports an older version than what is installed.
import { compareVersions } from "../install-macos-app.mjs";

/**
 * Why `version` may not ship, or null when origin/main already carries it (or a newer one).
 *
 * @param {{ version: string, exec: (cmd: string, args: string[]) => { exit: number, out: string } }} input
 */
export function mainVersionFailure({ version, exec }) {
  if (exec("git", ["fetch", "--quiet", "origin", "main"]).exit !== 0) {
    return "cannot fetch origin/main to compare its version";
  }
  const shown = exec("git", ["show", "FETCH_HEAD:src-tauri/tauri.conf.json"]);
  if (shown.exit !== 0) return "cannot read src-tauri/tauri.conf.json on origin/main";
  const mainVersion = JSON.parse(shown.out).version;
  const order = compareVersions(mainVersion, version);
  if (order === null) return `cannot compare version ${version} with ${mainVersion} on origin/main`;
  if (order >= 0) return null;
  return (
    `version ${version} is newer than ${mainVersion} on origin/main; push the bump to main first: ` +
    `bun scripts/sync-version.mjs --tag ${version}, commit, push`
  );
}
