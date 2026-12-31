#!/usr/bin/env bun
// Signs a built iOS app, inside out, with one provisioning profile per bundle id, then verifies
// every nested bundle. Nothing is changed unless every bundle can be signed. macOS only.
//
//   bun native-app/scripts/sign/sign.mjs --profiles <directory> --identity <certificate SHA-1>
//     [--keychain <file>] [--tauri] <App.app | Archive.xcarchive>
//
// The app is signed in place. --tauri signs the current Tauri app build, which also needs the
// CarPlay entitlement (its release and device builds set FERRYX_CARPLAY=1). Identity "-" signs ad
// hoc, which checks the steps without a certificate; no phone installs the result.
// Exit 0 signed and verified, 1 refused or failed, 2 bad usage.
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { bundleIdOf, profileKind, profileProblems, readProfile } from "./check-profiles.mjs";
import { APP_GROUP, CARPLAY_ENTITLEMENT, SIGN_TARGETS, TEAM_ID } from "./targets.mjs";

const APP_ID = SIGN_TARGETS[0].bundleId;
const FILTERING_ENTITLEMENT = "com.apple.developer.usernotifications.filtering";

/** What the signature of one target carries. Values that depend on the profile kind come from it. */
export function entitlementsFor(target, profile, { carplay = false, filtering = false } = {}) {
  const granted = profile.entitlements;
  return {
    "application-identifier": `${TEAM_ID}.${target.bundleId}`,
    "com.apple.developer.team-identifier": TEAM_ID,
    "get-task-allow": Boolean(granted["get-task-allow"]),
    "com.apple.security.application-groups": [APP_GROUP],
    // The first group is where new keychain items go, so the order is part of the contract.
    "keychain-access-groups": target.keychainGroups,
    ...(target.push && { "aps-environment": granted["aps-environment"] }),
    ...("beta-reports-active" in granted && { "beta-reports-active": granted["beta-reports-active"] }),
    ...(carplay && target.bundleId === APP_ID && { [CARPLAY_ENTITLEMENT]: true }),
    ...(filtering && target.bundleId === `${APP_ID}.notify` && { [FILTERING_ENTITLEMENT]: true }),
  };
}

/**
 * Matches every bundle of the app (the app first) with its profile. Returns the signing jobs and
 * every reason the app cannot be signed.
 */
export function planSigning(bundles, profiles, { identity, tauri = false, now } = {}) {
  const problems = [];
  const [app] = bundles;
  if (app.bundleId !== APP_ID) problems.push(`the app has bundle id ${app.bundleId}, expected ${APP_ID}`);
  if (app.carplayScene && !tauri) problems.push("the app declares a CarPlay scene: pass --tauri to sign it with CarPlay");

  const jobs = [];
  for (const target of SIGN_TARGETS) {
    const found = bundles.filter(bundle => bundle.bundleId === target.bundleId);
    if (found.length !== 1) {
      problems.push(`expected one bundle ${target.bundleId}, found ${found.length}`);
      continue;
    }
    const matching = profiles.filter(profile => bundleIdOf(profile) === target.bundleId);
    if (matching.length !== 1) {
      problems.push(`expected one profile for ${target.bundleId}, found ${matching.length}`);
      continue;
    }
    const [profile] = matching;
    const filtering = Boolean(found[0].mailFiltering);
    for (const problem of profileProblems(profile, { carplay: tauri, now })) problems.push(`${profile.name}: ${problem}`);
    if (filtering && !profile.entitlements[FILTERING_ENTITLEMENT]) {
      problems.push(`${profile.name}: missing entitlement ${FILTERING_ENTITLEMENT}`);
    }
    if (identity !== "-" && !profile.certificates.includes(identity.toUpperCase())) {
      problems.push(`${profile.name}: the profile does not include the certificate ${identity}`);
    }
    jobs.push({ bundle: found[0], profile, entitlements: entitlementsFor(target, profile, { carplay: tauri, filtering }) });
  }
  for (const { bundleId, path: bundlePath } of bundles) {
    if (bundleId !== app.bundleId && !SIGN_TARGETS.some(target => target.bundleId === bundleId)) {
      problems.push(`${path.basename(bundlePath)} has the unknown bundle id ${bundleId}`);
    }
  }
  const kinds = [...new Set(jobs.map(job => profileKind(job.profile)))];
  if (kinds.length > 1) problems.push(`mixes ${kinds.join(" and ")} profiles`);
  return { jobs, problems };
}

const plist = file =>
  JSON.parse(execFileSync("/usr/bin/plutil", ["-convert", "json", "-o", "-", file], { encoding: "utf8" }));

function readBundle(bundlePath) {
  const info = plist(path.join(bundlePath, "Info.plist"));
  return {
    path: bundlePath,
    bundleId: info.CFBundleIdentifier,
    carplayScene: Boolean(
      info.UIApplicationSceneManifest?.UISceneConfigurations?.CPTemplateApplicationSceneSessionRoleApplication,
    ),
    mailFiltering: Boolean(info.FerryxMailFiltering),
  };
}

const entries = (directory, filter) =>
  existsSync(directory) ? readdirSync(directory).filter(filter).sort().map(name => path.join(directory, name)) : [];

function findApp(input) {
  if (input.endsWith(".app")) return input;
  if (input.endsWith(".xcarchive")) {
    const apps = entries(path.join(input, "Products/Applications"), name => name.endsWith(".app"));
    if (apps.length === 1) return apps[0];
  }
  throw new Error(`${input} is not an .app or an .xcarchive holding one app`);
}

/** Code that carries no entitlements of its own but must be signed before its bundle. */
const nestedCode = bundlePath => [
  ...entries(path.join(bundlePath, "Frameworks"), name => name.endsWith(".framework") || name.endsWith(".dylib")),
  ...entries(bundlePath, name => name.endsWith(".dylib")),
];

function codesign(args) {
  return execFileSync("/usr/bin/codesign", args, { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
}

function signedEntitlements(bundlePath, scratch) {
  const file = path.join(scratch, "signed.plist");
  writeFileSync(file, codesign(["--display", "--entitlements", "-", "--xml", bundlePath]));
  return plist(file);
}

export function sign(input, { profilesDirectory, identity, keychain, tauri }) {
  const app = findApp(input);
  const bundles = [app, ...entries(path.join(app, "PlugIns"), name => name.endsWith(".appex"))].map(readBundle);
  const files = entries(profilesDirectory, name => name.endsWith(".mobileprovision"));
  const sources = new Map();
  const profiles = files.map(file => {
    const profile = readProfile(file);
    sources.set(profile, file);
    return profile;
  });
  const { jobs, problems } = planSigning(bundles, profiles, { identity, tauri });
  if (problems.length) {
    for (const problem of problems) console.error(`FAIL ${problem}`);
    console.error(`${app} was not changed.`);
    return false;
  }

  const options = ["--force", "--sign", identity, "--timestamp=none", ...(keychain ? ["--keychain", keychain] : [])];
  const scratch = mkdtempSync(path.join(tmpdir(), "ferryx-sign-"));
  try {
    // Extensions before the app, whose signature seals them.
    for (const { bundle, profile, entitlements } of [...jobs].reverse()) {
      for (const code of nestedCode(bundle.path)) codesign([...options, code]);
      copyFileSync(sources.get(profile), path.join(bundle.path, "embedded.mobileprovision"));
      const file = path.join(scratch, `${bundle.bundleId}.entitlements`);
      writeFileSync(file, JSON.stringify(entitlements));
      execFileSync("/usr/bin/plutil", ["-convert", "xml1", file]);
      codesign([...options, "--generate-entitlement-der", "--entitlements", file, bundle.path]);
    }

    for (const { bundle, profile, entitlements } of jobs) {
      for (const code of [...nestedCode(bundle.path), bundle.path]) codesign(["--verify", "--strict", code]);
      if (!isDeepStrictEqual(signedEntitlements(bundle.path, scratch), entitlements)) {
        throw new Error(`${bundle.bundleId}: the signature does not carry the expected entitlements`);
      }
      const embedded = readProfile(path.join(bundle.path, "embedded.mobileprovision"));
      if (embedded.uuid !== profile.uuid) throw new Error(`${bundle.bundleId}: embeds another profile`);
      console.log(`OK   ${bundle.bundleId} "${profile.name}" ${Object.keys(entitlements).sort().join(" ")}`);
    }
    codesign(["--verify", "--deep", "--strict", app]);
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
  console.log(`signed and verified ${app}`);
  return true;
}

if (import.meta.main) {
  const usage = "usage: sign.mjs --profiles <directory> --identity <sha1> [--keychain <file>] [--tauri] <app | xcarchive>";
  let parsed;
  try {
    parsed = parseArgs({
      allowPositionals: true,
      options: { profiles: { type: "string" }, identity: { type: "string" }, keychain: { type: "string" }, tauri: { type: "boolean" } },
    });
  } catch (error) {
    console.error(`${error.message}\n${usage}`);
    process.exit(2);
  }
  const { values, positionals } = parsed;
  if (!values.profiles || !values.identity || positionals.length !== 1) {
    console.error(usage);
    process.exit(2);
  }
  const ok = sign(positionals[0], {
    profilesDirectory: values.profiles,
    identity: values.identity,
    keychain: values.keychain,
    tauri: values.tauri,
  });
  process.exit(ok ? 0 : 1);
}
