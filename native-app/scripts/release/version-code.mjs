#!/usr/bin/env bun
// The build number of the next release: Android versionCode and iOS CFBundleVersion. It is above
// every row of published.json and never below the value app.config.ts derives from the version.
//
//   bun scripts/release/version-code.mjs [requested number]
//
// Prints the number. A requested number that is not above every published build exits 1.
import { readFileSync } from "node:fs";
import path from "node:path";

const PLAY_MAXIMUM = 2100000000;
export const PUBLISHED = path.join(import.meta.dir, "published.json");

export const fromVersion = version => version.split(".").reduce((code, part) => code * 1000 + Number(part), 0);

export function buildNumber({ version, published, requested }) {
  const highest = Math.max(0, ...published.map(build => build.buildNumber));
  if (requested === undefined) return Math.max(fromVersion(version), highest + 1);
  if (!/^[1-9]\d*$/.test(requested)) throw new Error(`the build number ${requested} is not a positive integer`);
  const number = Number(requested);
  if (number <= highest) throw new Error(`the build number ${number} is not above the published build ${highest}`);
  if (number > PLAY_MAXIMUM) throw new Error(`the build number ${number} is above the Play maximum ${PLAY_MAXIMUM}`);
  return number;
}

if (import.meta.main) {
  const { version } = JSON.parse(readFileSync(path.join(import.meta.dir, "../../package.json"), "utf8"));
  const { builds } = JSON.parse(readFileSync(PUBLISHED, "utf8"));
  try {
    console.log(buildNumber({ version, published: builds, requested: process.argv[2] || undefined }));
  } catch (error) {
    console.error(`version-code: ${error.message}`);
    process.exit(1);
  }
}
