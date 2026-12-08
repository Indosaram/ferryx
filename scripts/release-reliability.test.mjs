// Release-time export of survival, footprint and throughput results into the site's data dir
// (scripts/lib/release-reliability.mjs), the site loader that renders them
// (site/src/lib/reliability.mjs), and the throughput table in survival-report.md.
import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { writeSurvivalFixture } from "./fixtures/survival-fixture.mjs";
import { ReliabilityExportError, exportReliabilityData, versionAt } from "./lib/release-reliability.mjs";
import { assertSurvivalGate, evaluateSurvivalGate, renderThroughputTable } from "./lib/release-survival.mjs";
import { ReliabilityDataError, loadReliabilityData } from "../site/src/lib/reliability.mjs";

const COMMIT = "5d5499806a1b207849778f488b4e3e7b821a751b";
const RELEASE = { version: "2026.1209.1", tag: "v2026.1209.1", commit: COMMIT, date: "2026-12-09T10:00:00.000Z" };
const MIB = 1024 * 1024;
const THROUGHPUT = JSON.parse(readFileSync(new URL("./fixtures/throughput-sample.json", import.meta.url), "utf8"));
const FOOTPRINT = {
  schema: "ferryx-footprint/v1", commit: COMMIT, platform: "linux", mode: "isolated-daemon",
  timestamp: "2026-12-09T09:00:00.000Z", payloadBytes: 50 * MIB, fdLimit: 4096,
  samples: [
    { sessions: 10, guiRssBytes: 210 * MIB, daemonRssBytes: 44 * MIB, fdCount: 81, daemonRuntimeBytes: 41 * MIB },
    { sessions: 1, guiRssBytes: 180 * MIB, daemonRssBytes: 20 * MIB, fdCount: 31, daemonRuntimeBytes: 41 * MIB },
  ],
};

function withTmp(fn) {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-reliability-"));
  try {
    return fn(tmp);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

/** A release run with all-PASS summaries, a real footprint.json and the sample throughput.json. */
function fullRun(runDir) {
  const dir = writeSurvivalFixture(runDir, COMMIT);
  writeFileSync(join(dir, "footprint.json"), JSON.stringify(FOOTPRINT));
  writeFileSync(join(dir, "throughput.json"), JSON.stringify(THROUGHPUT));
  assertSurvivalGate({ releaseDir: runDir, commitSha: COMMIT });
  return dir;
}

test("export writes every result with its version and date, and the site loader reads them back", () => withTmp((tmp) => {
  const runDir = join(tmp, "run");
  const out = join(tmp, "site-data");
  fullRun(runDir);
  const manifest = exportReliabilityData({ releaseDir: runDir, release: RELEASE, outDir: out });
  assert.deepEqual(manifest.release, RELEASE);
  assert.deepEqual(manifest.survival, { file: "survival.json", version: RELEASE.version, commit: COMMIT, date: RELEASE.date, report: "survival-report.md" });
  assert.deepEqual(manifest.footprint, { file: "footprint.json", version: RELEASE.version, commit: COMMIT, date: FOOTPRINT.timestamp });
  // throughput.json keeps the version, commit and date it recorded itself, not the release's.
  assert.deepEqual(manifest.throughput, { file: "throughput.json", version: THROUGHPUT.version, commit: THROUGHPUT.commit, date: THROUGHPUT.date });
  assert.match(readFileSync(join(out, "survival-report.md"), "utf8"), /^## Session survival/);

  const site = loadReliabilityData(out);
  assert.equal(site.release.version, RELEASE.version);
  assert.equal(site.survival.data.rows.Q01.linux.status, "PASS");
  assert.equal(site.footprint.data.samples.length, 2);
  assert.equal(site.throughput.data.pty.build, THROUGHPUT.executables.daemon.label);
  assert.equal(site.throughput.data.coldStart.build, THROUGHPUT.executables.gui.label);
}));

test("a footprint measured at another commit is not labelled with the release version", () => {
  assert.equal(versionAt(COMMIT, RELEASE), RELEASE.version);
  assert.equal(versionAt("0".repeat(40), RELEASE), "unreleased build at commit 000000000000");
});

test("results the run did not produce are null and a previous release's files are removed", () => withTmp((tmp) => {
  const out = join(tmp, "site-data");
  const first = join(tmp, "first");
  fullRun(first);
  exportReliabilityData({ releaseDir: first, release: RELEASE, outDir: out });
  const second = join(tmp, "second");
  writeSurvivalFixture(second, COMMIT, { footprint: false });
  const manifest = exportReliabilityData({ releaseDir: second, release: { ...RELEASE, version: "2026.1210.1", tag: "v2026.1210.1" }, outDir: out });
  assert.equal(manifest.footprint, null);
  assert.equal(manifest.throughput, null);
  assert.ok(!existsSync(join(out, "footprint.json")) && !existsSync(join(out, "throughput.json")));
  const site = loadReliabilityData(out);
  assert.equal(site.release.version, "2026.1210.1");
  assert.equal(site.footprint, null);
  assert.equal(site.throughput, null);
}));

test("an invalid throughput.json or footprint.json is refused, and nothing is written", () => withTmp((tmp) => {
  const runDir = join(tmp, "run");
  const out = join(tmp, "site-data");
  const dir = writeSurvivalFixture(runDir, COMMIT, { footprint: false });
  writeFileSync(join(dir, "throughput.json"), JSON.stringify({ ...THROUGHPUT, pty: { ...THROUGHPUT.pty, medianMiBps: 999 } }));
  assert.throws(() => exportReliabilityData({ releaseDir: runDir, release: RELEASE, outDir: out }),
    (e) => e instanceof ReliabilityExportError && e.code === "RELIABILITY_THROUGHPUT_INVALID");
  rmSync(join(dir, "throughput.json"));
  writeFileSync(join(dir, "footprint.json"), JSON.stringify({ ...FOOTPRINT, samples: [{ ...FOOTPRINT.samples[0], fdCount: null }] }));
  assert.throws(() => exportReliabilityData({ releaseDir: runDir, release: RELEASE, outDir: out }),
    (e) => e instanceof ReliabilityExportError && e.code === "RELIABILITY_FOOTPRINT_INVALID");
  assert.ok(!existsSync(join(out, "release.json")));
  assert.throws(() => exportReliabilityData({ releaseDir: runDir, release: { ...RELEASE, date: "" }, outDir: out }),
    (e) => e.code === "RELIABILITY_RELEASE_INVALID");
}));

test("the site loader refuses a missing manifest, a missing named file and a result without a date", () => withTmp((tmp) => {
  assert.throws(() => loadReliabilityData(tmp), (e) => e instanceof ReliabilityDataError && e.code === "RELIABILITY_DATA_MISSING" && /reliability-data --run/.test(e.message));
  const runDir = join(tmp, "run");
  const out = join(tmp, "site-data");
  fullRun(runDir);
  exportReliabilityData({ releaseDir: runDir, release: RELEASE, outDir: out });
  rmSync(join(out, "throughput.json"));
  assert.throws(() => loadReliabilityData(out), (e) => e.code === "RELIABILITY_DATA_MISSING");
  const manifest = JSON.parse(readFileSync(join(out, "release.json"), "utf8"));
  writeFileSync(join(out, "release.json"), JSON.stringify({ ...manifest, throughput: null, footprint: { ...manifest.footprint, date: undefined } }));
  assert.throws(() => loadReliabilityData(out), (e) => e.code === "RELIABILITY_DATA_INVALID");
}));

test("survival-report.md tabulates throughput.json next to the footprint", () => withTmp((runDir) => {
  fullRun(runDir);
  const { report } = assertSurvivalGate({ releaseDir: runDir, commitSha: COMMIT });
  assert.match(report, /Throughput \(throughput\.json\): present\./);
  assert.ok(report.includes(`Throughput measured on macos, version 2026.1208.1, commit \`unknown\`, ${THROUGHPUT.date}.`), report);
  const table = renderThroughputTable(THROUGHPUT);
  assert.equal(table[2], `| PTY throughput, 256.0 MiB per run | median 12.33 MiB/s (p5 12.14, p95 14.34) | 5 | ${THROUGHPUT.executables.daemon.label} |`);
  assert.ok(table.some((l) => l.startsWith("| `ferryx-cli agents list --json`") && l.includes("p50 19.2 ms, p95 21.3 ms")));
  assert.ok(table.at(-1).includes(`median 1564.3 ms | 5 | ${THROUGHPUT.executables.gui.label}`));
  for (const line of table) assert.ok(report.includes(line));
  assert.deepEqual(renderThroughputTable(null), []);
  assert.match(renderThroughputTable({ ...THROUGHPUT, coldStart: null }).at(-1), /not measured/);
}));

test("throughput.json is optional for the gate, but an invalid one blocks it", () => withTmp((runDir) => {
  const dir = writeSurvivalFixture(runDir, COMMIT);
  assert.match(assertSurvivalGate({ releaseDir: runDir, commitSha: COMMIT }).report, /Throughput \(throughput\.json\): not measured\./);
  writeFileSync(join(dir, "throughput.json"), JSON.stringify({ ...THROUGHPUT, date: null }));
  const result = evaluateSurvivalGate({ releaseDir: runDir, commitSha: COMMIT, waiver: "unreachable host" });
  assert.equal(result.ok, false);
  assert.equal(result.blocking[0].code, "SURVIVAL_THROUGHPUT_INVALID");
}));
