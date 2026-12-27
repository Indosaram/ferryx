import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import {
  patchBackgroundTasksFramework,
  patchCarPlayEntitlements,
  patchCarPlayFrameworks,
  patchCarPlayInfoPlist,
  patchCarPlayProjectYml,
  patchEntitlements,
  patchExtensionsProjectYml,
  patchInfoPlist,
  patchLaunchScreen,
  patchLocalNetworkingInfoPlist,
  patchMailFilteringEntitlements,
  patchMailFilteringInfoPlist,
  patchProjectYml,
} from "./ios-patches.mjs";

const mobile = fileURLToPath(new URL("..", import.meta.url));
// Resolve the Tauri CLI without assuming a repo-root node_modules: prefer the package's own
// install (mobile/node_modules), then fall back to the monorepo root. A mobile-only checkout
// (the `box` VM uploads mobile/ as the project root) has no parent node_modules at all.
const cli = [
  path.join(mobile, "node_modules/@tauri-apps/cli/tauri.js"),
  path.join(mobile, "../node_modules/@tauri-apps/cli/tauri.js"),
].find((p) => existsSync(p));
if (!cli) {
  console.error("tauri CLI not found; run `bun add -d @tauri-apps/cli` in mobile/");
  process.exit(1);
}
const apple = path.join(mobile, "src-tauri/gen/apple");
const team = process.env.APPLE_DEVELOPMENT_TEAM || undefined;
// A box VM has no Xcode account, so automatic signing cannot resolve a profile there. Setting
// this pins the archive to a named profile instead; an interactive Xcode build leaves it unset.
const profileName = process.env.APPLE_PROVISIONING_PROFILE || undefined;
// Must match the certificates inside that profile: "Apple Distribution" for an App Store
// profile, "Apple Development" for a development one.
const identity = process.env.APPLE_CODE_SIGN_IDENTITY || undefined;
// CarPlay is a managed capability: claiming the entitlement without Apple's grant makes signing
// fail, so every CarPlay transform is opt-in. A default init leaves a project Apple has not
// approved untouched, and FERRYX_CARPLAY=1 is the one switch that turns the surface on.
const carplay = process.env.FERRYX_CARPLAY === "1";
// Notification filtering is another managed capability; it lets a Gmail non-arrival show nothing.
const mailFiltering = process.env.FERRYX_MAIL_FILTERING === "1";

if (!team) console.warn("WARNING: APPLE_DEVELOPMENT_TEAM is unset; set it (or pick a team in Xcode) before archiving.");
// `ios init` only generates the Xcode project (XcodeGen); it does not compile the app.
if (!existsSync(path.join(apple, "project.yml"))) {
  execFileSync(process.execPath, [cli, "ios", "init", "--ci"], { cwd: mobile, stdio: "inherit" });
}

function patch(file, transform) {
  const target = path.join(apple, file);
  writeFileSync(target, transform(readFileSync(target, "utf8")));
}
const yml = readFileSync(path.join(apple, "project.yml"), "utf8");
// Re-patch when the spec does not yet reflect the requested team: a project generated earlier
// still carries the old signing settings, and skipping here left it without a DEVELOPMENT_TEAM
// forever (xcodebuild then refuses with "requires a development team").
const needsYmlPatch =
  !yml.includes("PrivacyInfo.xcprivacy") ||
  !yml.includes("path: MailStrings") ||
  !yml.includes('TARGETED_DEVICE_FAMILY: "1,2"') ||
  (team !== undefined && !yml.includes(`DEVELOPMENT_TEAM: ${team}`));
if (needsYmlPatch) patch("project.yml", s => patchProjectYml(s, team, profileName, identity));
if (existsSync(path.join(mobile, "ios-templates/extensions"))) {
  cpSync(path.join(mobile, "ios-templates/extensions"), path.join(apple, "extensions"), { recursive: true });
  patch("project.yml", patchExtensionsProjectYml);
}
if (carplay) {
  // The scene sources are copied in before xcodegen runs so the generated target lists them.
  cpSync(path.join(mobile, "ios-templates/CarPlay"), path.join(apple, "CarPlay"), { recursive: true });
  patch("project.yml", s => patchCarPlayFrameworks(patchCarPlayProjectYml(s)));
}
patch("project.yml", patchBackgroundTasksFramework);
patch("LaunchScreen.storyboard", patchLaunchScreen);
// The entitlements file is part of the generated target, so push APNs capability must be
// re-applied here or a regenerated project would ship without it.
// The app's localized names for alerts it posts itself (`mail/arrivals_ios.rs`).
cpSync(path.join(mobile, "ios-templates/MailStrings"), path.join(apple, "MailStrings"), { recursive: true });
const entitlements = path.join(apple, "ferryx-mobile_iOS/ferryx-mobile_iOS.entitlements");
copyFileSync(path.join(mobile, "ios-templates/PrivacyInfo.xcprivacy"), path.join(apple, "PrivacyInfo.xcprivacy"));
// Committed, alpha-free AppIcon set from `bun scripts/icons.mjs`.
cpSync(path.join(mobile, "src-tauri/icons/ios"), path.join(apple, "Assets.xcassets/AppIcon.appiconset"), { recursive: true });

// Regenerate the .xcodeproj from the patched spec, then patch the emitted Info.plist.
execFileSync("xcodegen", ["generate", "--spec", "project.yml"], { cwd: apple, stdio: "inherit" });
// Entitlements are emitted BY xcodegen, so this must come after it: patching earlier is silently
// undone, which shipped a project with no `aps-environment` and no compile error to show for it.
if (existsSync(entitlements)) patch("ferryx-mobile_iOS/ferryx-mobile_iOS.entitlements", patchEntitlements);
if (carplay && existsSync(entitlements)) patch("ferryx-mobile_iOS/ferryx-mobile_iOS.entitlements", patchCarPlayEntitlements);
const plistDir = readdirSync(apple).find(n => n.endsWith("_iOS") && existsSync(path.join(apple, n, "Info.plist")));
if (!plistDir) throw new Error("generated *_iOS/Info.plist not found");
patch(path.join(plistDir, "Info.plist"), patchInfoPlist);
// ATS stays HTTPS-only except for the companion's own loopback preview listener.
const localNetworking = readFileSync(path.join(mobile, "ios-templates/Info-local-networking.plist"), "utf8");
patch(path.join(plistDir, "Info.plist"), s => patchLocalNetworkingInfoPlist(s, localNetworking));
if (carplay) patch(path.join(plistDir, "Info.plist"), patchCarPlayInfoPlist);
// After xcodegen, which emits both files.
if (mailFiltering) {
  patch("extensions/notify/FerryxNotify.entitlements", patchMailFilteringEntitlements);
  patch("extensions/notify/Info.plist", patchMailFilteringInfoPlist);
}
console.log(`ios project patched: universal (iPhone+iPad), privacy manifest, export compliance, loopback-only local networking, dark launch screen, team ${team ?? "<unset>"}${carplay ? ", CarPlay voice surface" : ""}.`);
