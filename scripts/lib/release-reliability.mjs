// Copies a release run's survival, footprint and throughput results into the site's data dir
// (site/src/data/reliability/), where site/src/content/docs/docs/reliability.mdx renders them.
//
// Written files:
//   release.json         manifest: the release, and for each result its file, version, commit and date
//   survival.json        scenario x platform table from the survival gate (when any summary exists)
//   survival-report.md   the gate's report, verbatim (when present)
//   footprint.json       bench/footprint output, validated (when present)
//   throughput.json      bench/throughput output, validated (when present)
// A result the run did not produce is recorded as null in release.json and its old file is removed,
// so the site never shows a previous release's numbers under a newer release's header.
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { validateFootprint } from "../../bench/footprint/run.mjs";
import { validateThroughput } from "../../bench/throughput/run.mjs";
import { SURVIVAL_PLATFORMS, SURVIVAL_REPORT_NAME, SURVIVAL_SCENARIOS, evaluateSurvivalGate } from "./release-survival.mjs";

export const RELIABILITY_SITE_SCHEMA = "ferryx-reliability-site/v1";
export const RELIABILITY_FILES = Object.freeze(["release.json", "survival.json", SURVIVAL_REPORT_NAME, "footprint.json", "throughput.json"]);

export class ReliabilityExportError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.name = "ReliabilityExportError";
    this.code = code;
  }
}

function readJson(path, code) {
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch (error) {
    throw new ReliabilityExportError(code, `${path} is not JSON (${error.message})`);
  }
}

function requireRelease(release) {
  for (const key of ["version", "tag", "commit", "date"]) {
    if (typeof release?.[key] !== "string" || !release[key]) {
      throw new ReliabilityExportError("RELIABILITY_RELEASE_INVALID", `release.${key} must be a non-empty string`);
    }
  }
  if (Number.isNaN(Date.parse(release.date))) throw new ReliabilityExportError("RELIABILITY_RELEASE_INVALID", "release.date must be an ISO date");
}

/**
 * The version a result is shown with. A result measured at the release commit is that release; any
 * other commit is labelled as such instead of borrowing the release's version.
 */
export function versionAt(commit, release) {
  return commit === release.commit ? release.version : `unreleased build at commit ${String(commit).slice(0, 12)}`;
}

/**
 * Exports `<releaseDir>/survival/*` for `release` ({ version, tag, commit, date }) into `outDir`.
 * Returns the manifest written to release.json.
 */
export function exportReliabilityData({ releaseDir, release, outDir }) {
  requireRelease(release);
  const survivalDir = join(releaseDir, "survival");
  const manifest = { schema: RELIABILITY_SITE_SCHEMA, release: { ...release }, survival: null, footprint: null, throughput: null };
  const writes = [];

  const gate = evaluateSurvivalGate({ releaseDir, commitSha: release.commit });
  if (Object.values(gate.platforms).some((p) => p.state === "present")) {
    const platforms = Object.fromEntries(
      SURVIVAL_PLATFORMS.map((p) => {
        const info = gate.platforms[p];
        return [p, { state: info.state, host: info.host ?? null, runId: info.runId ?? null, commit: info.commit ?? null }];
      }),
    );
    const survival = {
      scenarios: SURVIVAL_SCENARIOS,
      platforms,
      rows: gate.rows,
      waiver: gate.waiver,
      problems: gate.problems.map(({ code, detail }) => ({ code, detail })),
    };
    writes.push(["survival.json", `${JSON.stringify(survival, null, 2)}\n`]);
    manifest.survival = { file: "survival.json", version: release.version, commit: release.commit, date: release.date };
    const reportPath = join(survivalDir, SURVIVAL_REPORT_NAME);
    if (existsSync(reportPath)) {
      writes.push([SURVIVAL_REPORT_NAME, readFileSync(reportPath, "utf8")]);
      manifest.survival.report = SURVIVAL_REPORT_NAME;
    }
  }

  const footprintPath = join(survivalDir, "footprint.json");
  if (existsSync(footprintPath)) {
    let doc;
    try {
      doc = validateFootprint(readJson(footprintPath, "RELIABILITY_FOOTPRINT_INVALID"));
    } catch (error) {
      if (error instanceof ReliabilityExportError) throw error;
      throw new ReliabilityExportError("RELIABILITY_FOOTPRINT_INVALID", `${footprintPath}: ${error.message}`);
    }
    writes.push(["footprint.json", `${JSON.stringify(doc, null, 2)}\n`]);
    manifest.footprint = { file: "footprint.json", version: versionAt(doc.commit, release), commit: doc.commit, date: doc.timestamp };
  }

  const throughputPath = join(survivalDir, "throughput.json");
  if (existsSync(throughputPath)) {
    let doc;
    try {
      doc = validateThroughput(readJson(throughputPath, "RELIABILITY_THROUGHPUT_INVALID"));
    } catch (error) {
      if (error instanceof ReliabilityExportError) throw error;
      throw new ReliabilityExportError("RELIABILITY_THROUGHPUT_INVALID", `${throughputPath}: ${error.message}`);
    }
    writes.push(["throughput.json", `${JSON.stringify(doc, null, 2)}\n`]);
    // throughput.json records its own version and build labels; they are shown as measured.
    manifest.throughput = { file: "throughput.json", version: doc.version, commit: doc.commit, date: doc.date };
  }

  mkdirSync(outDir, { recursive: true });
  for (const name of RELIABILITY_FILES) rmSync(join(outDir, name), { force: true });
  for (const [name, content] of writes) writeFileSync(join(outDir, name), content);
  // The manifest goes last: a crash mid-export leaves no release.json, and the site build refuses.
  writeFileSync(join(outDir, "release.json"), `${JSON.stringify(manifest, null, 2)}\n`);
  return manifest;
}
