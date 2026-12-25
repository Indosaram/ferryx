#!/usr/bin/env bun

import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, delimiter, dirname, extname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
export const CACHE_DIR = join(REPO_ROOT, ".cache", "tlaplus");
export const SPECS_DIR = join(REPO_ROOT, "specs");
export const MIN_JAVA_MAJOR = 17;

export const TLA_ARTIFACTS = {
  tla2tools: {
    fileName: "tla2tools.jar",
    version: "v1.8.0",
    // Upstream rebuilds this file under the same tag, so our copy of the pinned bytes comes first.
    urls: [
      "https://github.com/Indosaram/ferryx/releases/download/tla2tools-1.8.0-20261224/tla2tools.jar",
      "https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar",
    ],
    sha256: "9b36e67cd0e1200c7c9cb7cb33ee3b23ace9df55d15e90a9a939f04a5a771ea1",
  },
  communityModules: {
    fileName: "CommunityModules-deps.jar",
    version: "202612160103",
    urls: ["https://github.com/tlaplus/CommunityModules/releases/download/202612160103/CommunityModules-deps.jar"],
    sha256: "60d010f11a2711cd9848d52add7cee0493e235e6b67f00b078c594626cf48eb8",
  },
};

export function parseJavaMajor(versionOutput) {
  const match = versionOutput.match(/version\s+"(\d+)(?:\.(\d+))?/);
  if (!match) return null;
  const first = Number.parseInt(match[1], 10);
  if (first === 1 && match[2]) {
    return Number.parseInt(match[2], 10);
  }
  return first;
}

export function assertJava17Plus() {
  const probe = Bun.spawnSync(["java", "-version"], { stdout: "pipe", stderr: "pipe" });
  const combined = `${probe.stdout.toString()}\n${probe.stderr.toString()}`.trim();
  if (!probe.success) {
    throw new Error(
      `Java ${MIN_JAVA_MAJOR}+ is required to run TLC, but 'java -version' failed${combined ? `: ${combined}` : " (is Java installed?)"}`,
    );
  }
  const major = parseJavaMajor(combined);
  if (major === null || major < MIN_JAVA_MAJOR) {
    throw new Error(
      `Java ${MIN_JAVA_MAJOR}+ is required to run TLC, found version: ${combined.split("\n")[0] || "unknown"}`,
    );
  }
  return { major, versionLine: combined.split("\n")[0] };
}

export function computeSha256(filePath) {
  const hash = createHash("sha256");
  hash.update(readFileSync(filePath));
  return hash.digest("hex");
}

async function downloadToTempFile(url, destDir, fileName, fetchImpl) {
  const response = await fetchImpl(url, { redirect: "follow" });
  if (!response.ok) {
    throw new Error(`failed to download ${fileName} from ${url}: HTTP ${response.status} ${response.statusText}`);
  }
  const bytes = new Uint8Array(await response.arrayBuffer());
  const tempPath = join(destDir, `.${fileName}.${process.pid}.${Date.now()}.tmp`);
  writeFileSync(tempPath, bytes);
  return tempPath;
}

export async function ensureArtifact(
  artifact,
  { cacheDir = CACHE_DIR, fetchImpl = fetch, allowRefetch = true } = {},
) {
  mkdirSync(cacheDir, { recursive: true });
  const targetPath = join(cacheDir, artifact.fileName);

  if (existsSync(targetPath)) {
    const actual = computeSha256(targetPath);
    if (actual === artifact.sha256) {
      return { path: targetPath, sha256: actual, status: "cached", artifact };
    }
    if (!allowRefetch) {
      throw new Error(
        `SHA-256 mismatch for cached ${artifact.fileName}: expected ${artifact.sha256}, got ${actual}`,
      );
    }
    console.warn(
      `warning: SHA-256 mismatch for cached ${artifact.fileName} (expected ${artifact.sha256}, got ${actual}); re-fetching`,
    );
    rmSync(targetPath, { force: true });
  }

  const failures = [];
  for (const url of artifact.urls) {
    let tempPath;
    try {
      tempPath = await downloadToTempFile(url, cacheDir, artifact.fileName, fetchImpl);
      const downloadedSha = computeSha256(tempPath);
      if (downloadedSha !== artifact.sha256) {
        throw new Error(
          `SHA-256 mismatch for ${artifact.fileName} from ${url}: expected ${artifact.sha256}, got ${downloadedSha}`,
        );
      }
      renameSync(tempPath, targetPath);
      if (failures.length > 0) {
        console.warn(`[run-tlc] ${artifact.fileName} came from ${url} because an earlier source failed: ${failures.join("; ")}`);
      }
      return { path: targetPath, sha256: downloadedSha, status: "downloaded", artifact };
    } catch (error) {
      if (tempPath) rmSync(tempPath, { force: true });
      failures.push(error.message.includes(url) ? error.message : `${url}: ${error.message}`);
    }
  }
  throw new Error(failures.join("; "));
}

export async function ensureTlcJars(options = {}) {
  const tla2tools = await ensureArtifact(TLA_ARTIFACTS.tla2tools, options);
  const communityModules = await ensureArtifact(TLA_ARTIFACTS.communityModules, options);
  const classpath = [tla2tools.path, communityModules.path].join(delimiter);
  return { tla2tools, communityModules, classpath };
}

export function resolveSpecPaths(specRef) {
  if (!specRef || specRef.trim() === "") {
    throw new Error("spec name or path must not be empty");
  }
  const candidates = [];
  if (specRef.endsWith(".tla")) {
    candidates.push(resolve(specRef));
  } else {
    candidates.push(resolve(specRef + ".tla"));
    candidates.push(join(SPECS_DIR, `${specRef}.tla`));
    candidates.push(join(SPECS_DIR, specRef, `${specRef}.tla`));
  }

  const tlaPath = candidates.find((candidate) => existsSync(candidate));
  if (!tlaPath) {
    throw new Error(`TLA+ spec not found for "${specRef}" (searched: ${candidates.join(", ")})`);
  }

  const configPath = join(dirname(tlaPath), `${basename(tlaPath, extname(tlaPath))}.cfg`);
  if (!existsSync(configPath)) {
    throw new Error(`TLC config file not found for "${tlaPath}" (expected: ${configPath})`);
  }

  return { tlaPath, configPath };
}

export function validateNdjsonFile(ndjsonPath) {
  const resolved = resolve(ndjsonPath);
  if (!existsSync(resolved)) {
    throw new Error(`trace NDJSON file not found: ${resolved}`);
  }
  const raw = readFileSync(resolved, "utf8");
  const lines = raw.split(/\r?\n/).filter((line) => line.trim() !== "");
  if (lines.length === 0) {
    throw new Error(`trace NDJSON file is empty: ${resolved}`);
  }
  for (let i = 0; i < lines.length; i += 1) {
    let parsed;
    try {
      parsed = JSON.parse(lines[i]);
    } catch (error) {
      throw new Error(`invalid JSON in trace file ${resolved} at line ${i + 1}: ${error.message}`);
    }
    if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error(`trace line ${i + 1} in ${resolved} must be a JSON object`);
    }
  }
  return { path: resolved, lineCount: lines.length };
}

export async function runTlc({
  tlaPath,
  configPath,
  cwd,
  metadir,
  extraArgs = [],
  extraEnv = {},
  cacheDir = CACHE_DIR,
  fetchImpl = fetch,
  allowRefetch = true,
}) {
  const resolvedTla = resolve(tlaPath);
  if (!existsSync(resolvedTla)) {
    throw new Error(`TLA+ spec file not found: ${resolvedTla}`);
  }
  let resolvedCfg = null;
  if (configPath) {
    resolvedCfg = resolve(configPath);
    if (!existsSync(resolvedCfg)) {
      throw new Error(`TLC config file not found: ${resolvedCfg}`);
    }
  }

  assertJava17Plus();
  const jars = await ensureTlcJars({ cacheDir, fetchImpl, allowRefetch });

  const ownsMetaDir = !metadir;
  const effectiveMetaDir = metadir ?? mkdtempSync(join(tmpdir(), "ferryx-tlc-meta-"));
  const effectiveCwd = cwd ?? dirname(resolvedTla);

  const args = [
    "java",
    "-XX:+UseParallelGC",
    "-cp",
    jars.classpath,
    "tlc2.TLC",
    "-workers",
    "auto",
    "-cleanup",
    "-metadir",
    effectiveMetaDir,
  ];
  if (resolvedCfg) {
    args.push("-config", resolvedCfg);
  }
  args.push(...extraArgs, resolvedTla);

  try {
    const proc = Bun.spawnSync(args, {
      cwd: effectiveCwd,
      stdout: "pipe",
      stderr: "pipe",
      env: { ...process.env, ...extraEnv },
    });
    return {
      exitCode: proc.exitCode ?? 1,
      stdout: proc.stdout.toString(),
      stderr: proc.stderr.toString(),
      command: args,
      jars,
    };
  } finally {
    if (ownsMetaDir) {
      rmSync(effectiveMetaDir, { recursive: true, force: true });
    }
  }
}

export function discoverSpecs(specsRoot = SPECS_DIR) {
  if (!existsSync(specsRoot)) return [];
  const discovered = [];
  const entries = readdirSync(specsRoot, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
  for (const entry of entries) {
    if (entry.name === "tests") continue;
    const fullPath = join(specsRoot, entry.name);
    // Trace validation specs (*Trace.tla) require TRACE_PATH/JSON via --trace and are not standalone model checks.
    if (entry.isFile() && entry.name.endsWith(".tla") && !entry.name.endsWith("Trace.tla")) {
      const cfgPath = join(specsRoot, `${basename(entry.name, ".tla")}.cfg`);
      if (existsSync(cfgPath)) {
        discovered.push({ tlaPath: fullPath, configPath: cfgPath });
      }
    } else if (entry.isDirectory()) {
      const nested = readdirSync(fullPath, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
      for (const child of nested) {
        if (child.isFile() && child.name.endsWith(".tla") && !child.name.endsWith("Trace.tla")) {
          const tlaPath = join(fullPath, child.name);
          const cfgPath = join(fullPath, `${basename(child.name, ".tla")}.cfg`);
          if (existsSync(cfgPath)) {
            discovered.push({ tlaPath, configPath: cfgPath });
          }
        }
      }
    }
  }
  return discovered;
}

async function runSelfCheck() {
  const javaInfo = assertJava17Plus();
  const jars = await ensureTlcJars();
  const tempDir = mkdtempSync(join(tmpdir(), "ferryx-tlc-self-check-"));
  const specPath = join(tempDir, "SelfCheck.tla");
  const cfgPath = join(tempDir, "SelfCheck.cfg");

  writeFileSync(
    specPath,
    `---- MODULE SelfCheck ----
EXTENDS Naturals, Json

VARIABLE x

Init == x = 0
Next == x' = IF x < 1 THEN x + 1 ELSE x
Spec == Init /\\ [][Next]_x
TypeOK == x \\in {0, 1}
JsonLoadable == ToJson(x) \\in {"0", "1"}
====
`,
  );
  writeFileSync(
    cfgPath,
    `SPECIFICATION Spec
INVARIANT TypeOK
INVARIANT JsonLoadable
`,
  );

  try {
    const result = await runTlc({ tlaPath: specPath, configPath: cfgPath, cwd: tempDir });
    if (result.exitCode !== 0) {
      console.error(result.stdout);
      console.error(result.stderr);
      throw new Error(`TLC self-check spec failed with exit code ${result.exitCode}`);
    }
    console.log(`java: ${javaInfo.versionLine}`);
    console.log(
      `tla2tools.jar (${jars.tla2tools.artifact.version}): sha256=${jars.tla2tools.sha256} [${jars.tla2tools.status}]`,
    );
    console.log(
      `CommunityModules-deps.jar (${jars.communityModules.artifact.version}): sha256=${jars.communityModules.sha256} [${jars.communityModules.status}]`,
    );
    console.log("TLC self-check: OK (CommunityModules Json loaded and model check passed)");
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
}

function printUsage() {
  console.error(`Usage:
  bun scripts/run-tlc.mjs --self-check
  bun scripts/run-tlc.mjs --spec <name>
  bun scripts/run-tlc.mjs --trace <spec> <ndjson>
  bun scripts/run-tlc.mjs --all`);
}

async function main(argv) {
  if (argv.length === 0) {
    printUsage();
    process.exit(2);
  }

  const mode = argv[0];
  if (mode === "--self-check") {
    if (argv.length !== 1) {
      printUsage();
      process.exit(2);
    }
    await runSelfCheck();
    return;
  }

  if (mode === "--spec") {
    if (argv.length !== 2) {
      printUsage();
      process.exit(2);
    }
    const { tlaPath, configPath } = resolveSpecPaths(argv[1]);
    const result = await runTlc({ tlaPath, configPath });
    process.stdout.write(result.stdout);
    process.stderr.write(result.stderr);
    if (result.exitCode !== 0) process.exit(result.exitCode);
    return;
  }

  if (mode === "--trace") {
    if (argv.length !== 3) {
      printUsage();
      process.exit(2);
    }
    const { tlaPath, configPath } = resolveSpecPaths(argv[1]);
    const trace = validateNdjsonFile(argv[2]);
    const result = await runTlc({
      tlaPath,
      configPath,
      extraEnv: {
        TRACE_PATH: trace.path,
        JSON: trace.path,
      },
    });
    process.stdout.write(result.stdout);
    process.stderr.write(result.stderr);
    if (result.exitCode !== 0) process.exit(result.exitCode);
    return;
  }

  if (mode === "--all") {
    if (argv.length !== 1) {
      printUsage();
      process.exit(2);
    }
    const specs = discoverSpecs();
    if (specs.length === 0) {
      console.log("run-tlc: no specs with matching .cfg found in specs/");
      return;
    }
    let failed = 0;
    for (const spec of specs) {
      console.log(`=== TLC checking ${spec.tlaPath} ===`);
      const result = await runTlc(spec);
      process.stdout.write(result.stdout);
      process.stderr.write(result.stderr);
      if (result.exitCode !== 0) {
        failed += 1;
      }
    }
    if (failed > 0) {
      console.error(`run-tlc: ${failed}/${specs.length} spec(s) failed`);
      process.exit(1);
    }
    console.log(`run-tlc: all ${specs.length} spec(s) passed`);
    return;
  }

  printUsage();
  process.exit(2);
}

if (import.meta.main) {
  try {
    await main(process.argv.slice(2));
  } catch (error) {
    console.error(`run-tlc: ${error.message}`);
    process.exit(1);
  }
}
