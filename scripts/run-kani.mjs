#!/usr/bin/env bun

import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const MANIFEST_PATH = join(REPO_ROOT, "crates", "ferryx-core", "Cargo.toml");

export const KANI_VERSION = "0.68.0";

function fail(message) {
  console.error(`error: ${message}`);
  process.exit(1);
}

function checkKaniVersion() {
  const probe = Bun.spawnSync(["cargo", "kani", "--version"], {
    stdout: "pipe",
    stderr: "pipe",
  });
  const combined = `${probe.stdout.toString()}\n${probe.stderr.toString()}`.trim();

  if (!probe.success) {
    fail(
      [
        `Kani ${KANI_VERSION} is required, but 'cargo kani --version' failed.`,
        combined ? `Output: ${combined}` : "cargo-kani is not installed or not on PATH.",
        `Install Kani ${KANI_VERSION}:`,
        `  cargo install --locked kani-verifier --version ${KANI_VERSION}`,
        `  cargo kani setup`,
      ].join("\n"),
    );
  }

  const match = combined.match(/Kani Rust Verifier\s+(\d+\.\d+\.\d+)/i);
  const found = match ? match[1] : null;
  if (found !== KANI_VERSION) {
    fail(
      [
        `Kani version mismatch: expected ${KANI_VERSION}, found ${found ?? "unknown"}.`,
        `Output: ${combined}`,
        `Install Kani ${KANI_VERSION}:`,
        `  cargo install --locked kani-verifier --version ${KANI_VERSION}`,
        `  cargo kani setup`,
      ].join("\n"),
    );
  }

  console.log(`Using Kani Rust Verifier ${found}`);
}

function runKani() {
  const extraArgs = process.argv.slice(2);
  const args = [
    "kani",
    "--manifest-path",
    MANIFEST_PATH,
    "--no-default-features",
    ...extraArgs,
  ];
  console.log(`Running: cargo ${args.join(" ")}`);
  const result = Bun.spawnSync(["cargo", ...args], {
    cwd: REPO_ROOT,
    stdout: "inherit",
    stderr: "inherit",
  });
  if (!result.success) {
    process.exit(result.exitCode ?? 1);
  }
}

checkKaniVersion();
runKani();
