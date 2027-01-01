#!/usr/bin/env bun
// Fails when two clean prebuilds of one platform do not produce the same native project.
//
//   bun scripts/release/config-check.mjs <android | ios>
//
// The environment (FERRYX_APP_VARIANT, build numbers) is the same for both runs. Exit 0 identical.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { lstatSync, readdirSync, readFileSync, readlinkSync } from "node:fs";
import path from "node:path";

/**
 * An Xcode project names its objects with 24 hex digits, which @bacons/apple-targets draws at random
 * for the extension targets. Number them in order of appearance, so that only the project is compared.
 */
const stableObjectIds = text => {
  const seen = new Map();
  return text.replace(/\b[0-9A-F]{24}\b/g, id => {
    if (!seen.has(id)) seen.set(id, `id${seen.size}`);
    return seen.get(id);
  });
};

export function fingerprint(root) {
  const files = new Map();
  const walk = directory => {
    for (const name of readdirSync(directory).sort()) {
      const file = path.join(directory, name);
      const info = lstatSync(file);
      if (info.isDirectory()) walk(file);
      else {
        let content = info.isSymbolicLink() ? readlinkSync(file) : readFileSync(file);
        if (name === "project.pbxproj") content = stableObjectIds(content.toString());
        files.set(path.relative(root, file), createHash("sha256").update(content).digest("hex"));
      }
    }
  };
  walk(root);
  return files;
}

export function differences(first, second) {
  return [...new Set([...first.keys(), ...second.keys()])].sort().filter(name => first.get(name) !== second.get(name));
}

if (import.meta.main) {
  const platform = process.argv[2];
  if (platform !== "android" && platform !== "ios") {
    console.error("usage: config-check.mjs <android | ios>");
    process.exit(2);
  }
  const project = path.join(import.meta.dir, "../..");
  const prebuild = () => {
    execFileSync("bun", ["--bun", "expo", "prebuild", "--platform", platform, "--clean", "--no-install"], {
      cwd: project,
      stdio: ["ignore", "ignore", "inherit"],
    });
    return fingerprint(path.join(project, platform));
  };
  const first = prebuild();
  const second = prebuild();
  const changed = differences(first, second);
  for (const name of changed) console.error(`FAIL ${platform}/${name} differs between two clean prebuilds`);
  if (changed.length) process.exit(1);
  const digest = createHash("sha256").update(JSON.stringify([...first])).digest("hex");
  console.log(`config-check: two clean ${platform} prebuilds agree on ${first.size} files, sha256 ${digest}`);
}
