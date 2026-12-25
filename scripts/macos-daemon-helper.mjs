/**
 * Packaging-time assembly of the macOS daemon helper bundle.
 *
 * The daemon must not run from the GUI's own executable inside the app install
 * (replacing or moving the app would change the running daemon's binary). The
 * release therefore ships a complete, signed helper bundle at
 *   <App>.app/Contents/Helpers/Ferryx Daemon.app
 * whose executable is a copy of the app's own binary. At runtime the daemon
 * runtime stager copies this bundle byte-for-byte into a generation-keyed
 * directory and verifies its signature; nothing at runtime builds or edits a
 * bundle.
 *
 * Signing order is inside-out: assembleDaemonHelper signs the helper bundle,
 * then finalizeMacosBundle (scripts/lib/release-platforms.mjs) re-signs loose
 * Mach-O files, every nested bundle under Contents/Helpers, and finally the
 * outer app, passing the outer app's recorded entitlements to both bundle
 * signatures so the outer app keeps exactly the entitlements it was built with.
 */
import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

export const HELPER_BUNDLE_NAME = "Ferryx Daemon.app";
export const HELPER_BUNDLE_ID = "com.ferryx.app.daemon";
export const HELPER_EXECUTABLE = "ferryx";

export const REQUIRED_APP_ENTITLEMENT_KEYS = Object.freeze([
  "com.apple.security.device.camera",
  "com.apple.security.device.audio-input",
  "com.apple.security.personal-information.calendars",
]);

export const REQUIRED_DAEMON_ENTITLEMENT_KEYS = Object.freeze([
  "com.apple.security.personal-information.calendars",
  "com.apple.security.device.audio-input",
  "com.apple.security.automation.apple-events",
]);

/**
 * Runs a command and returns captured stdio; throws on a nonzero exit unless
 * `allowFailure` is set. Same contract as release-platforms macExec.
 */
export function helperExec(command, args, { allowFailure = false } = {}) {
  const res = spawnSync(command, args, { encoding: "utf8" });
  if (res.error) throw res.error;
  const stdout = res.stdout || "";
  const stderr = res.stderr || "";
  if (res.status !== 0 && !allowFailure) {
    throw new Error(
      `Command failed (exit ${res.status}): ${command} ${args.join(" ")}\n${(stderr || stdout).trim()}`,
    );
  }
  return { status: res.status ?? 0, stdout, stderr };
}

export function helperBundlePath(appPath) {
  return join(appPath, "Contents", "Helpers", HELPER_BUNDLE_NAME);
}

/**
 * Codesign arguments shared by every signature this pipeline makes. The ad-hoc
 * identity "-" (debug/QA) gets no secure timestamp: there is no Developer ID
 * signature for a timestamp to attest.
 */
export function codesignArgs(identity, entitlementsPath = null) {
  const args = ["--force", "--options", "runtime"];
  if (identity !== "-") args.push("--timestamp");
  args.push("--sign", identity);
  if (entitlementsPath) args.push("--entitlements", entitlementsPath);
  return args;
}

/**
 * Reads the entitlements embedded in a code signature as XML, or "" when the
 * signature carries none. An unsigned target also has none; any other failure
 * is an error, never silently treated as "no entitlements".
 */
export function readEntitlementsXml(target, exec = helperExec) {
  const res = exec("codesign", ["-d", "--entitlements", "-", "--xml", target], { allowFailure: true });
  if (res.status !== 0) {
    if (`${res.stdout}\n${res.stderr}`.includes("not signed at all")) return "";
    throw new Error(`codesign could not read the entitlements of ${target}: ${(res.stderr || res.stdout).trim()}`);
  }
  return res.stdout.trim();
}

/**
 * Verifies every required entitlement key is embedded in `target`'s code signature.
 * Fails closed so a release cannot ship Hardened Runtime with dropped entitlements.
 */
export function assertEmbeddedEntitlements(target, requiredKeys, exec = helperExec) {
  if (!requiredKeys || requiredKeys.length === 0) return "";
  const xml = readEntitlementsXml(target, exec);
  const missing = requiredKeys.filter((key) => !xml.includes(`<key>${key}</key>`));
  if (missing.length > 0) {
    throw new Error(
      `Missing required Hardened Runtime entitlements on ${target}: ${missing.join(", ")}`,
    );
  }
  return xml;
}

/**
 * Canonical semantic equality of two entitlements dumps.
 * Apple `codesign -d --entitlements - --xml` upgrades the DTD URL (`http://` -> `https://`)
 * and alphabetically sorts `<dict>` keys, so compare sorted key/value entries when both inputs
 * are XML plists and fall back to whitespace-insensitive string equality otherwise.
 */
export function sameEntitlements(a, b) {
  const squash = (xml) => xml.replace(/\s+/g, "");
  if (squash(a) === squash(b)) return true;
  const parseDictEntries = (xml) => {
    const dictMatch = xml.match(/<dict>([\s\S]*?)<\/dict>/);
    if (!dictMatch) return null;
    const body = dictMatch[1].trim();
    if (!body) return [];
    const entries = [];
    const re = /<key>([^<]+)<\/key>\s*(<true\s*\/>|<false\s*\/>|<string>[\s\S]*?<\/string>|<array>[\s\S]*?<\/array>|<integer>[\s\S]*?<\/integer>)/g;
    let match;
    let consumed = "";
    while ((match = re.exec(body)) !== null) {
      consumed += match[0];
      entries.push(`${match[1]}=${squash(match[2])}`);
    }
    if (squash(consumed) !== squash(body)) return null;
    return entries.sort();
  };
  const left = parseDictEntries(a);
  const right = parseDictEntries(b);
  if (!left || !right) return false;
  return left.length === right.length && left.every((entry, idx) => entry === right[idx]);
}

function xmlEscape(value) {
  return value.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

export function renderHelperInfoPlist({ version }) {
  const v = xmlEscape(version);
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>${HELPER_EXECUTABLE}</string>
  <key>CFBundleIdentifier</key>
  <string>${HELPER_BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Ferryx Daemon</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${v}</string>
  <key>CFBundleVersion</key>
  <string>${v}</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSCalendarsFullAccessUsageDescription</key>
  <string>Ferryx Daemon reads your calendars for supervisor briefings and schedule questions, and adds an event only after you approve it.</string>
  <key>NSCalendarsUsageDescription</key>
  <string>Ferryx Daemon reads your calendars for supervisor briefings and schedule questions, and adds an event only after you approve it.</string>
  <key>NSMicrophoneUsageDescription</key>
  <string>Terminal tools and remote audio sessions running inside Ferryx Daemon may use the microphone when you initiate them.</string>
  <key>NSAudioCaptureUsageDescription</key>
  <string>Ferryx Daemon captures system audio during Remote Desktop sessions that you authorize.</string>
  <key>NSLocalNetworkUsageDescription</key>
  <string>Ferryx Daemon discovers paired computers and serves local Remote Desktop and terminal connections on your network.</string>
  <key>NSBonjourServices</key>
  <array>
    <string>_maho-rd._tcp</string>
  </array>
  <key>NSAppleEventsUsageDescription</key>
  <string>Commands and coding agents running in Ferryx terminal sessions may automate other apps using AppleScript when you run them.</string>
  <key>NSDesktopFolderUsageDescription</key>
  <string>Ferryx Daemon accesses project folders on your Desktop when you open terminals or worktrees there.</string>
  <key>NSDocumentsFolderUsageDescription</key>
  <string>Ferryx Daemon accesses project folders in your Documents folder when you open terminals or worktrees there.</string>
  <key>NSDownloadsFolderUsageDescription</key>
  <string>Ferryx Daemon accesses project folders in your Downloads folder when you open terminals or worktrees there.</string>
</dict>
</plist>
`;
}

/**
 * Builds and signs a standalone `Ferryx Daemon.app` bundle from an executable binary.
 *
 * Used both by `assembleDaemonHelper` (for `<App>.app/Contents/Helpers/Ferryx Daemon.app`)
 * and by `packageMacosCliBundle` (for bare-CLI darwin `.tar.gz` bundles) so desktop and CLI
 * installs share one bundle layout and one macOS TCC bundle identifier (`com.ferryx.app.daemon`).
 */
export function assembleDaemonBundleFromBinary({
  executablePath,
  bundlePath,
  version,
  identity,
  entitlementsPath = null,
  exec = helperExec,
}) {
  if (!identity) throw new Error("assembleDaemonBundleFromBinary requires a codesign identity (\"-\" for ad-hoc)");
  if (!executablePath || !existsSync(executablePath)) {
    throw new Error(`daemon helper source executable not found at ${executablePath}`);
  }
  if (!bundlePath) throw new Error("assembleDaemonBundleFromBinary requires a destination bundlePath");
  if (!version || typeof version !== "string" || !version.trim()) {
    throw new Error("assembleDaemonBundleFromBinary requires a non-empty version");
  }

  rmSync(bundlePath, { recursive: true, force: true });
  const helperMacos = join(bundlePath, "Contents", "MacOS");
  mkdirSync(helperMacos, { recursive: true });
  const helperExecutable = join(helperMacos, HELPER_EXECUTABLE);
  copyFileSync(executablePath, helperExecutable);
  chmodSync(helperExecutable, 0o755);
  writeFileSync(join(bundlePath, "Contents", "Info.plist"), renderHelperInfoPlist({ version }));

  exec("codesign", [...codesignArgs(identity, entitlementsPath), bundlePath]);

  return { helperPath: bundlePath, executablePath: helperExecutable, version, bundleId: HELPER_BUNDLE_ID };
}

/**
 * Builds and signs <App>.app/Contents/Helpers/Ferryx Daemon.app on a finished app.
 *
 * - entitlements: where the outer app's recorded entitlements are written
 *   (conventionally <runDir>/outer-entitlements.plist). The file is always
 *   written; an empty file means the outer app has none.
 * - identity: codesign identity; "-" signs ad-hoc for debug/QA bundles.
 *
 * Returns { helperPath, version, entitlementsPath } where entitlementsPath is
 * null when the outer app carries no entitlements. Pass it to
 * finalizeMacosBundle({ entitlements }) so the outer app keeps them.
 */
export function assembleDaemonHelper({
  appPath,
  identity,
  entitlements,
  sourceEntitlements = null,
  daemonEntitlements = null,
  exec = helperExec,
}) {
  if (!identity) throw new Error("assembleDaemonHelper requires a codesign identity (\"-\" for ad-hoc)");
  if (!entitlements) throw new Error("assembleDaemonHelper requires the path to record the outer entitlements");
  const appExecutable = join(appPath, "Contents", "MacOS", HELPER_EXECUTABLE);
  const appInfoPlist = join(appPath, "Contents", "Info.plist");
  if (!existsSync(appExecutable)) throw new Error(`app executable not found at ${appExecutable}`);
  if (!existsSync(appInfoPlist)) throw new Error(`Info.plist not found at ${appInfoPlist}`);

  // 1. Record the outer app's entitlements before anything inside it changes.
  // When an explicit sourceEntitlements manifest (src-tauri/Entitlements.plist) is given, read it
  // directly so unsigned/stripped prebuilt bundles never lose Hardened Runtime entitlements.
  if (sourceEntitlements && !existsSync(sourceEntitlements)) {
    throw new Error(`outer entitlements file not found at ${sourceEntitlements}`);
  }
  if (daemonEntitlements && !existsSync(daemonEntitlements)) {
    throw new Error(`daemon entitlements file not found at ${daemonEntitlements}`);
  }
  const outerEntitlements = sourceEntitlements
    ? readFileSync(sourceEntitlements, "utf8").trim()
    : readEntitlementsXml(appPath, exec);
  mkdirSync(dirname(entitlements), { recursive: true });
  writeFileSync(entitlements, outerEntitlements === "" ? "" : `${outerEntitlements}\n`);
  const entitlementsPath = outerEntitlements === "" ? null : entitlements;
  const helperEntitlementsPath = daemonEntitlements ?? entitlementsPath;

  const version = exec("plutil", ["-extract", "CFBundleShortVersionString", "raw", "-o", "-", appInfoPlist])
    .stdout.trim();
  if (!version) throw new Error(`CFBundleShortVersionString missing from ${appInfoPlist}`);

  // 2. Assemble and sign the helper bundle from scratch (a rerun replaces a previous assembly).
  const { helperPath } = assembleDaemonBundleFromBinary({
    executablePath: appExecutable,
    bundlePath: helperBundlePath(appPath),
    version,
    identity,
    entitlementsPath: helperEntitlementsPath,
    exec,
  });

  return { helperPath, version, entitlementsPath, daemonEntitlementsPath: helperEntitlementsPath };
}
