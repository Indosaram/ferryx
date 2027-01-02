#!/usr/bin/env bun
// Signs an unsigned development build (com.ferryx.mobile.next*) for one iPhone, installs and starts it.
//
//   bun scripts/sign/device.mjs --device <UDID> <App.app | Archive.xcarchive>
//
// macOS with the phone paired and unlocked. The profile is picked from this Mac: a development
// wildcard profile that lists the phone and holds a certificate of the keychain. Nothing is registered
// at Apple. The release app id is refused: it is signed by sign.mjs with its own profiles.
import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { readProfile } from "./check-profiles.mjs";
import { TEAM_ID } from "./targets.mjs";

const PREFIX = "com.ferryx.mobile.next";

export function chooseProfile(profiles, { device, identities, now = new Date() }) {
  const usable = profiles
    .filter(profile => profile.entitlements["application-identifier"] === `${TEAM_ID}.*` && profile.entitlements["get-task-allow"])
    .filter(profile => profile.devices.includes(device) && new Date(profile.expires) > now)
    .flatMap(profile => profile.certificates.filter(hash => identities.includes(hash)).map(identity => ({ profile, identity })))
    .sort((a, b) => new Date(b.profile.expires) - new Date(a.profile.expires));
  if (!usable.length) throw new Error(`no development wildcard profile of ${TEAM_ID} lists ${device} with a certificate of this keychain`);
  return usable[0];
}

const run = (program, args) => execFileSync(program, args, { stdio: ["ignore", "pipe", "inherit"], encoding: "utf8" });

function profiles() {
  return ["Library/Developer/Xcode/UserData/Provisioning Profiles", "Library/MobileDevice/Provisioning Profiles"]
    .map(directory => path.join(homedir(), directory))
    .filter(existsSync)
    .flatMap(directory => readdirSync(directory).filter(name => name.endsWith(".mobileprovision")).map(name => path.join(directory, name)))
    .map(file => {
      const plist = execFileSync("/usr/bin/security", ["cms", "-D", "-i", file], { stdio: ["ignore", "pipe", "pipe"] });
      const devices = plist.includes("<key>ProvisionedDevices</key>")
        ? JSON.parse(execFileSync("/usr/bin/plutil", ["-extract", "ProvisionedDevices", "json", "-o", "-", "-"], { input: plist, encoding: "utf8" }))
        : [];
      return { ...readProfile(file), devices, file };
    });
}

if (import.meta.main) {
  const { values, positionals } = parseArgs({ allowPositionals: true, options: { device: { type: "string" } } });
  const [input] = positionals;
  if (!values.device || !input) {
    console.error("usage: device.mjs --device <UDID> <App.app | Archive.xcarchive>");
    process.exit(2);
  }
  const apps = path.join(input, "Products/Applications");
  const source = input.endsWith(".xcarchive") ? path.join(apps, readdirSync(apps).find(name => name.endsWith(".app"))) : input;
  const scratch = mkdtempSync(path.join(tmpdir(), "ferryx-device-"));
  try {
    const app = path.join(scratch, path.basename(source));
    cpSync(source, app, { recursive: true, verbatimSymlinks: true });
    const id = run("/usr/libexec/PlistBuddy", ["-c", "Print CFBundleIdentifier", path.join(app, "Info.plist")]).trim();
    if (id !== PREFIX && !id.startsWith(`${PREFIX}.`)) throw new Error(`${id} is not a development build (${PREFIX}*)`);
    if (existsSync(path.join(app, "PlugIns"))) throw new Error("the app has extensions; build the development variant");
    const identities = [...run("/usr/bin/security", ["find-identity", "-v", "-p", "codesigning"]).matchAll(/\) ([0-9A-F]{40}) /g)].map(match => match[1]);
    const { profile, identity } = chooseProfile(profiles(), { device: values.device, identities });
    console.log(`device: ${id}, profile "${profile.name}" (expires ${profile.expires})`);

    copyFileSync(profile.file, path.join(app, "embedded.mobileprovision"));
    const entitlements = path.join(scratch, "app.entitlements");
    writeFileSync(entitlements, JSON.stringify({
      "application-identifier": `${TEAM_ID}.${id}`,
      "com.apple.developer.team-identifier": TEAM_ID,
      "get-task-allow": true,
      "keychain-access-groups": [`${TEAM_ID}.${id}`],
    }));
    run("/usr/bin/plutil", ["-convert", "xml1", entitlements]);
    const sign = ["--force", "--sign", identity, "--timestamp=none", "--generate-entitlement-der"];
    const frameworks = path.join(app, "Frameworks");
    for (const name of existsSync(frameworks) ? readdirSync(frameworks) : []) run("/usr/bin/codesign", [...sign, path.join(frameworks, name)]);
    run("/usr/bin/codesign", [...sign, "--entitlements", entitlements, app]);
    run("/usr/bin/codesign", ["--verify", "--deep", "--strict", app]);

    run("/usr/bin/xcrun", ["devicectl", "device", "install", "app", "--device", values.device, app]);
    console.log(`device: installed ${id}`);
    run("/usr/bin/xcrun", ["devicectl", "device", "process", "launch", "--terminate-existing", "--device", values.device, id]);
    console.log(`device: started ${id}`);
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}
