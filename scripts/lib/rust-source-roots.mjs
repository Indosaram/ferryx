// Every directory holding shipped Rust: the app and each crate split out of it, so a policy scan
// keeps covering code that moves into a new crate.
import { existsSync, readdirSync } from "node:fs";
import { join } from "node:path";

export function rustSourceRoots(repoRoot) {
  const crates = join(repoRoot, "crates");
  const subdirs = (dir) => readdirSync(dir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory() && entry.name !== "target")
    .map((entry) => join(dir, entry.name));
  const members = existsSync(crates) ? subdirs(crates).flatMap((dir) => [dir, ...subdirs(dir)]) : [];
  return [join(repoRoot, "src-tauri/src"), ...members.map((dir) => join(dir, "src")).filter(existsSync)].sort();
}
