#!/usr/bin/env bun
// The features src-tauri's default build (its dev-dependencies included) enables, from cargo
// metadata, so that a crate tested on its own compiles the same code and the same tests.
//   bun scripts/lib/crate-features.mjs CRATE_MANIFEST          prints `--features a,b`, or nothing
//   bun scripts/lib/crate-features.mjs --batch [MANIFEST...]   one `cargo metadata` call; reads
//                                                              manifests from args or stdin and prints
//                                                              `<manifest> <features>` per line
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

function capture(cmd) {
  const p = Bun.spawnSync(cmd, { stdout: "pipe", stderr: "inherit", maxBuffer: 1 << 28 });
  if (p.exitCode) throw new Error(`${cmd.join(" ")} exited ${p.exitCode}`);
  return p.stdout.toString();
}

export function metadata() {
  const host = capture(["rustc", "-vV"]).match(/^host: (\S+)/m)[1];
  return JSON.parse(capture(["cargo", "metadata", "--format-version", "1", "--locked", "--manifest-path", "src-tauri/Cargo.toml", "--filter-platform", host]));
}

export function packageOf(meta, manifest) {
  const pkg = meta.packages.find(p => resolve(p.manifest_path) === resolve(manifest));
  const features = meta.resolve.nodes.find(n => n.id === pkg?.id)?.features ?? [];
  return { pkg, features };
}

export function featureFlag(meta, manifest) {
  const on = packageOf(meta, manifest).features.filter(f => f !== "default").sort();
  return on.length ? `--features ${on.join(",")}` : "";
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  if (args[0] === "--batch") {
    const manifests = args.length > 1
      ? args.slice(1)
      : readFileSync(0, "utf8").split(/\r?\n/).map(s => s.trim()).filter(Boolean);
    if (manifests.length) {
      const meta = metadata();
      for (const m of manifests) {
        const flag = featureFlag(meta, m);
        console.log(flag ? `${m} ${flag}` : m);
      }
    }
  } else {
    console.log(featureFlag(metadata(), args[0]));
  }
}
