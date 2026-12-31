#!/usr/bin/env bun
// Stops a signed build before Xcode starts when a provisioning profile lacks an entitlement.
//
//   bun native-app/scripts/sign/check-profiles.mjs [--carplay] <profile.mobileprovision | directory>...
//
// A directory is one build's set, so it must hold a profile of one kind for every bundle id.
// Exit 1 names each missing entitlement, 2 is bad usage. macOS only (`security`, `plutil`).
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readdirSync, statSync } from "node:fs";
import path from "node:path";
import { APP_GROUP, CARPLAY_ENTITLEMENT, SIGN_TARGETS, TEAM_ID } from "./targets.mjs";

/** The fields of a .mobileprovision that signing depends on. */
export function readProfile(file) {
  const plist = execFileSync("/usr/bin/security", ["cms", "-D", "-i", file], { stdio: ["ignore", "pipe", "pipe"] });
  const extract = (key, format) =>
    execFileSync("/usr/bin/plutil", ["-extract", key, format, "-o", "-", "-"], { input: plist, encoding: "utf8" }).trim();
  const devices = plist.includes("<key>ProvisionedDevices</key>") ? JSON.parse(extract("ProvisionedDevices", "json")) : [];
  // plutil cannot write data values as JSON, so the certificates are read one by one.
  const certificates = Array.from({ length: Number(extract("DeveloperCertificates", "raw")) }, (_, index) =>
    createHash("sha1").update(Buffer.from(extract(`DeveloperCertificates.${index}`, "raw"), "base64")).digest("hex").toUpperCase(),
  );
  return {
    certificates,
    name: extract("Name", "raw"),
    uuid: extract("UUID", "raw"),
    expires: extract("ExpirationDate", "raw"),
    entitlements: JSON.parse(extract("Entitlements", "json")),
    deviceCount: devices.length,
  };
}

export function bundleIdOf(profile) {
  const id = profile.entitlements["application-identifier"] ?? "";
  return id.slice(id.indexOf(".") + 1);
}

export function profileKind(profile) {
  if (profile.entitlements["get-task-allow"]) return "development";
  return profile.deviceCount > 0 ? "adhoc" : "store";
}

const covers = (granted, wanted) => (granted.endsWith("*") ? wanted.startsWith(granted.slice(0, -1)) : granted === wanted);

/** Every reason this profile cannot sign its target; empty when it can. */
export function profileProblems(profile, { carplay = false, now = new Date() } = {}) {
  const { entitlements } = profile;
  const target = SIGN_TARGETS.find(({ bundleId }) => entitlements["application-identifier"] === `${TEAM_ID}.${bundleId}`);
  if (!target) return [`application-identifier ${entitlements["application-identifier"]} is not a Ferryx mobile target`];

  const problems = [];
  if (!entitlements["com.apple.security.application-groups"]?.includes(APP_GROUP)) {
    problems.push(
      `missing entitlement com.apple.security.application-groups (${APP_GROUP}): register the App Group, assign it to ${target.bundleId} and recreate the profile with create-profiles.mjs`,
    );
  }
  if (target.push) {
    const wanted = profileKind(profile) === "development" ? "development" : "production";
    const actual = entitlements["aps-environment"];
    if (!actual) problems.push(`missing entitlement aps-environment (${wanted})`);
    else if (actual !== wanted) problems.push(`entitlement aps-environment is ${actual}, expected ${wanted}`);
  }
  for (const group of target.keychainGroups) {
    if (!entitlements["keychain-access-groups"]?.some(granted => covers(granted, group))) {
      problems.push(`missing entitlement keychain-access-groups (${group})`);
    }
  }
  if (carplay && target.bundleId === "com.ferryx.mobile" && !entitlements[CARPLAY_ENTITLEMENT]) {
    problems.push(`missing entitlement ${CARPLAY_ENTITLEMENT}`);
  }
  if (new Date(profile.expires) <= now) problems.push(`expired on ${profile.expires}`);
  return problems;
}

/** Problems of a whole set: a target without a profile, or profiles of different kinds. */
export function setProblems(profiles) {
  const problems = SIGN_TARGETS.filter(({ bundleId }) => !profiles.some(profile => bundleIdOf(profile) === bundleId)).map(
    ({ bundleId }) => `no profile for ${bundleId}`,
  );
  const kinds = [...new Set(profiles.map(profileKind))];
  if (kinds.length > 1) problems.push(`mixes ${kinds.join(" and ")} profiles`);
  return problems;
}

/** Prints one block per profile and returns whether every one can sign. */
export function checkPaths(paths, options) {
  let ok = true;
  const report = (subject, problems) => {
    for (const problem of problems) console.error(`FAIL ${subject}: ${problem}`);
    if (problems.length) ok = false;
  };
  for (const input of paths) {
    const isSet = statSync(input).isDirectory();
    const files = isSet
      ? readdirSync(input).filter(file => file.endsWith(".mobileprovision")).sort().map(file => path.join(input, file))
      : [input];
    const profiles = files.map(readProfile);
    for (const profile of profiles) {
      const problems = profileProblems(profile, options);
      console.log(
        `${problems.length ? "BAD " : "OK  "} ${bundleIdOf(profile)} [${profileKind(profile)}] "${profile.name}" ${profile.uuid} devices=${profile.deviceCount} expires=${profile.expires}`,
      );
      report(profile.name, problems);
    }
    if (isSet) report(input, setProblems(profiles));
  }
  return ok;
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const paths = args.filter(arg => arg !== "--carplay");
  if (!paths.length || paths.some(arg => arg.startsWith("-"))) {
    console.error("usage: check-profiles.mjs [--carplay] <profile.mobileprovision | directory>...");
    process.exit(2);
  }
  process.exit(checkPaths(paths, { carplay: args.includes("--carplay") }) ? 0 : 1);
}
