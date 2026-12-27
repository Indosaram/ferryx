// Pure transforms applied to the `tauri ios init` output (gen/apple is gitignored).
// Each throws when its anchor is missing so template drift fails loudly.

export const LAUNCH_BACKGROUND = { red: 10 / 255, green: 10 / 255, blue: 10 / 255 }; // #0a0a0a
export const APP_GROUP_ID = "group.com.ferryx.mobile";
export const KEYCHAIN_ACCESS_GROUP = "$(AppIdentifierPrefix)com.ferryx.mobile";
export const PUSH_SEAL_KEYCHAIN_ACCESS_GROUP = "$(AppIdentifierPrefix)com.ferryx.mobile.push-seal";
export const INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY = "FerryxAppIdentifierPrefix";
export const DEFAULT_MARKETING_VERSION = "1.4.0";
export const URL_SCHEME = "ferryx";
export const BACKGROUND_MODES = ["remote-notification", "fetch", "audio"];
// The periodic mail sync (`REFRESH_TASK_ID` in src-tauri/src/push/mod.rs).
export const REFRESH_TASK_ID = "com.ferryx.mobile.refresh";
export const IOS_EXTENSION_TARGETS = [
  {
    name: "FerryxNotify",
    bundleId: "com.ferryx.mobile.notify",
    sources: ["extensions/shared", "extensions/notify"],
    infoPlist: "extensions/notify/Info.plist",
    entitlements: "extensions/notify/FerryxNotify.entitlements",
  },
  {
    name: "FerryxShare",
    bundleId: "com.ferryx.mobile.share",
    sources: ["extensions/shared", "extensions/share"],
    infoPlist: "extensions/share/Info.plist",
    entitlements: "extensions/share/FerryxShare.entitlements",
  },
  {
    name: "FerryxActivity",
    bundleId: "com.ferryx.mobile.activity",
    sources: ["extensions/shared", "extensions/activity"],
    infoPlist: "extensions/activity/Info.plist",
    entitlements: "extensions/activity/FerryxActivity.entitlements",
  },
];

function replaceRequired(source, pattern, replacement, label) {
  if (!pattern.test(source)) throw new Error(`ios patch anchor missing: ${label}`);
  return source.replace(pattern, replacement);
}

/**
 * project.yml (XcodeGen spec): universal iPhone+iPad device family ("1,2",
 * required by App Store Connect ITMS-90101 continuity with shipped com.ferryx.mobile
 * versions 1.0–1.3), optional development team, export compliance key, and the
 * privacy manifest as an explicit resource.
 * `team` is APPLE_DEVELOPMENT_TEAM (undefined leaves signing to Xcode/owner).
 */
export function patchProjectYml(source, team, profileName, identity) {
  // Idempotent: strip the lines this patch owns so re-running it (with a different team, or after a
  // project was generated earlier) rewrites them instead of appending duplicates. DEVELOPMENT_TEAM is
  // only stripped when a team is being written, so an init without one cannot drop a template value.
  let owned = source
    .replace(/^ *TARGETED_DEVICE_FAMILY: "(?:1|1,2)"\n/gm, "")
    .replace(/^ *ITSAppUsesNonExemptEncryption: false\n/gm, "")
    .replace(/^ *NSMicrophoneUsageDescription: .*\n/gm, "")
    .replace(/^ *NSCameraUsageDescription: .*\n/gm, "")
    .replace(/^ *CODE_SIGN_STYLE: Manual\n/gm, "")
    .replace(/^ *PROVISIONING_PROFILE_SPECIFIER: .*\n/gm, "")
    .replace(/^ *CODE_SIGN_IDENTITY: .*\n/gm, "");
  if (team) owned = owned.replace(/^ *DEVELOPMENT_TEAM: [A-Z0-9]+\n/gm, "");
  owned = owned.replace(/^ *- path: MailStrings\n/gm, "");
  // Re-running would otherwise append a second privacy-manifest source entry.
  owned = owned.replace(/^ *- path: PrivacyInfo\.xcprivacy\n *buildPhase: resources\n/gm, "");
  let s = replaceRequired(
    owned,
    /(\n    settings:\n      base:\n)/,
    `$1        TARGETED_DEVICE_FAMILY: "1,2"\n${team ? `        DEVELOPMENT_TEAM: ${team}\n` : ""}${
      // A box VM has no Xcode account, so an automatic-signing build cannot resolve a profile.
      // Naming the profile pins the archive to the one Apple issued for this capability.
      profileName
        ? `        CODE_SIGN_STYLE: Manual\n        PROVISIONING_PROFILE_SPECIFIER: ${profileName}\n` +
          // The identity has to match the profile's certificates: an App Store profile holds
          // the distribution identity, a development profile the development one. Pinning the
          // wrong one fails with "profile does not include signing certificate".
          `        CODE_SIGN_IDENTITY: "${identity ?? "Apple Distribution"}"\n`
        : ""
    }`,
    "app target settings.base",
  );
  s = replaceRequired(
    s,
    /(\n        LSRequiresIPhoneOS: true\n)/,
    "$1        ITSAppUsesNonExemptEncryption: false\n        NSMicrophoneUsageDescription: Talk to the supervisor by voice.\n        NSCameraUsageDescription: Scan the recovery code of mail sync.\n",
    "Info.plist properties",
  );
  return replaceRequired(s, /(\n      - path: LaunchScreen\.storyboard\n)/, "$1      - path: PrivacyInfo.xcprivacy\n        buildPhase: resources\n      - path: MailStrings\n", "target sources");
}

/**
 * Info.plist: export compliance (HTTPS/WSS only uses exempt OS-provided encryption),
 * Live Activities support, `UIBackgroundModes` (`remote-notification` for silent pushes, `fetch`
 * for the periodic refresh, `audio` for full-duplex CarPlay Live Voice), the permitted background task identifier, and the `ferryx://` custom URL scheme.
 */
export function patchInfoPlist(source) {
  let s = source;
  if (s.includes("<key>ITSAppUsesNonExemptEncryption</key>")) {
    s = s.replace(/(<key>ITSAppUsesNonExemptEncryption<\/key>\s*)<(true|false)\/>/, "$1<false/>");
  } else {
    s = replaceRequired(s, /<\/dict>\s*<\/plist>\s*$/, "\t<key>ITSAppUsesNonExemptEncryption</key>\n\t<false/>\n</dict>\n</plist>\n", "Info.plist root dict");
  }
  if (s.includes("<key>NSSupportsLiveActivities</key>")) {
    s = s.replace(/(<key>NSSupportsLiveActivities<\/key>\s*)<(true|false)\/>/, "$1<true/>");
  } else {
    s = replaceRequired(s, /<\/dict>\s*<\/plist>\s*$/, "\t<key>NSSupportsLiveActivities</key>\n\t<true/>\n</dict>\n</plist>\n", "Info.plist root dict");
  }
  for (const mode of BACKGROUND_MODES) s = addPlistArrayString(s, "UIBackgroundModes", mode);
  s = addPlistArrayString(s, "BGTaskSchedulerPermittedIdentifiers", REFRESH_TASK_ID);
  if (!s.includes(`<string>${URL_SCHEME}</string>`)) {
    const urlTypes = [
      "\t<key>CFBundleURLTypes</key>",
      "\t<array>",
      "\t\t<dict>",
      "\t\t\t<key>CFBundleURLName</key>",
      "\t\t\t<string>com.ferryx.mobile</string>",
      "\t\t\t<key>CFBundleURLSchemes</key>",
      "\t\t\t<array>",
      `\t\t\t\t<string>${URL_SCHEME}</string>`,
      "\t\t\t</array>",
      "\t\t</dict>",
      "\t</array>",
    ].join("\n");
    s = replaceRequired(s, /<\/dict>\s*<\/plist>\s*$/, `${urlTypes}\n</dict>\n</plist>\n`, "Info.plist root dict");
  }
  if (s.includes(`<key>${INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY}</key>`)) {
    s = s.replace(
      new RegExp(`(<key>${INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY}</key>\\s*)<string>[^<]*</string>`),
      "$1<string>$(AppIdentifierPrefix)</string>",
    );
  } else {
    const prefixEntry = `\t<key>${INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY}</key>\n\t<string>$(AppIdentifierPrefix)</string>`;
    s = replaceRequired(s, /<\/dict>\s*<\/plist>\s*$/, `${prefixEntry}\n</dict>\n</plist>\n`, "Info.plist root dict");
  }
  if (!s.includes("<string>mailto</string>")) {
    s = replaceRequired(s, /<key>CFBundleURLSchemes<\/key>\s*<array>/, match => `${match}\n\t\t\t\t<string>mailto</string>`, "Info.plist CFBundleURLSchemes array");
  }
  return s;
}

/** Info.plist: `value` in the string array `key`, keeping what is there. Idempotent. */
function addPlistArrayString(source, key, value) {
  const entry = `\t\t<string>${value}</string>`;
  const pattern = new RegExp(`(<key>${key}</key>\\s*)(<array\\s*/>|<array>([\\s\\S]*?)</array>)`);
  if (pattern.test(source)) {
    return source.replace(pattern, (match, keyPart, _array, inner) => {
      if (inner === undefined) return `${keyPart}<array>\n${entry}\n\t</array>`;
      if (inner.split("</string>").some(item => item.trim() === `<string>${value}`)) return match;
      const kept = inner.replace(/[ \t]*$/, "");
      return `${keyPart}<array>${kept}${kept.endsWith("\n") ? "" : "\n"}${entry}\n\t</array>`;
    });
  }
  if (source.includes(`<key>${key}</key>`)) throw new Error(`ios patch anchor missing: ${key} array`);
  return replaceRequired(source, /<\/dict>\s*<\/plist>\s*$/, `\t<key>${key}</key>\n\t<array>\n${entry}\n\t</array>\n</dict>\n</plist>\n`, "Info.plist root dict");
}

/** project.yml: link BackgroundTasks.framework, which the Rust static library cannot do. Idempotent. */
export function patchBackgroundTasksFramework(source) {
  if (/^ *- sdk: BackgroundTasks\.framework\n/m.test(source)) return source;
  return replaceRequired(
    source,
    /(\n      - sdk: CoreGraphics\.framework\n)/,
    "$1      - sdk: BackgroundTasks.framework\n",
    "target framework dependencies for BackgroundTasks",
  );
}

/** LaunchScreen.storyboard: shell background instead of the white system background. */
export function patchLaunchScreen(source) {
  const { red, green, blue } = LAUNCH_BACKGROUND;
  const color = `<color key="backgroundColor" red="${red.toFixed(4)}" green="${green.toFixed(4)}" blue="${blue.toFixed(4)}" alpha="1" colorSpace="custom" customColorSpace="sRGB"/>`;
  return replaceRequired(source, /<color key="backgroundColor"[^>]*\/>/, color, "launch view backgroundColor");
}

/**
 * The app target's entitlements file: `aps-environment` is what lets iOS hand the app an APNs
 * device token. Without it `registerForRemoteNotifications` fails at runtime, so `gen/apple`
 * being regenerated must not silently drop the capability. `development` is correct for builds
 * signed with a development profile; App Store and TestFlight builds are re-signed by Apple
 * with `production` entitlements.
 *
 * `tauri ios init` may write this file empty (0 bytes), so an empty or whitespace-only source is
 * a legitimate template, not drift: it gets a whole plist. Anything else without a root dict is
 * still a loud failure.
 */
export function patchEntitlements(source) {
  let s = source;
  const key = "<key>aps-environment</key>";
  if (s.includes(key)) {
    s = s.replace(/(<key>aps-environment<\/key>\s*)<string>[^<]*<\/string>/, "$1<string>development</string>");
  } else if (!s.trim()) {
    s = emptyEntitlements();
  } else if (/<dict\s*\/>/.test(s)) {
    s = s.replace(/<dict\s*\/>/, `<dict>\n\t<key>aps-environment</key>\n\t<string>development</string>\n</dict>`);
  } else {
    s = replaceRequired(s, /<dict>\s*/, "<dict>\n\t<key>aps-environment</key>\n\t<string>development</string>\n", "entitlements root dict");
  }
  if (!s.includes(`<string>${APP_GROUP_ID}</string>`)) {
    const appGroup = [
      "\t<key>com.apple.security.application-groups</key>",
      "\t<array>",
      `\t\t<string>${APP_GROUP_ID}</string>`,
      "\t</array>",
    ].join("\n");
    s = replaceRequired(s, /<\/dict>\s*<\/plist>\s*$/, `${appGroup}\n</dict>\n</plist>\n`, "entitlements root dict");
  }
  const keychainPattern = /(<key>keychain-access-groups<\/key>\s*)(<array\s*\/>|<array>([\s\S]*?)<\/array>)/;
  if (keychainPattern.test(s)) {
    s = s.replace(keychainPattern, (match, keyPart, _arrayPart, inner) => {
      const hasPrimary = inner !== undefined && inner.includes(`<string>${KEYCHAIN_ACCESS_GROUP}</string>`);
      const hasPushSeal = inner !== undefined && inner.includes(`<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>`);
      if (hasPrimary && hasPushSeal) return match;
      if (inner === undefined) {
        return `${keyPart}<array>\n\t\t<string>${KEYCHAIN_ACCESS_GROUP}</string>\n\t\t<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>\n\t</array>`;
      }
      let updated = inner.replace(/[ \t]*$/, "");
      if (!hasPrimary) {
        const leadSep = updated.startsWith("\n") ? "" : "\n";
        updated = `\n\t\t<string>${KEYCHAIN_ACCESS_GROUP}</string>${leadSep}${updated}`;
      }
      if (!hasPushSeal) {
        const tailSep = updated.endsWith("\n") ? "" : "\n";
        updated = `${updated}${tailSep}\t\t<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>\n`;
      }
      return `${keyPart}<array>${updated}\t</array>`;
    });
  } else if (s.includes("<key>keychain-access-groups</key>")) {
    throw new Error("ios patch anchor missing: keychain-access-groups array");
  } else {
    const keychainGroup = [
      "\t<key>keychain-access-groups</key>",
      "\t<array>",
      `\t\t<string>${KEYCHAIN_ACCESS_GROUP}</string>`,
      `\t\t<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>`,
      "\t</array>",
    ].join("\n");
    s = replaceRequired(s, /<\/dict>\s*<\/plist>\s*$/, `${keychainGroup}\n</dict>\n</plist>\n`, "entitlements root dict");
  }
  return s;
}

/**
 * project.yml (XcodeGen spec): idempotently add FerryxNotify, FerryxShare, and FerryxActivity
 * app-extension targets and embed them as dependencies of the main iOS app target.
 *
 * `options` may be omitted (reads `DEVELOPMENT_TEAM`, `CFBundleShortVersionString`, and
 * `CFBundleVersion` from `source`), a team string, or
 * `{ team, marketingVersion, currentProjectVersion }`.
 */
export function patchExtensionsProjectYml(source, options = {}) {
  const opts = typeof options === "string" ? { team: options } : (options ?? {});
  let s = source;
  // Strip any previously emitted extension blocks so re-running after `patchProjectYml`
  // (or with an updated team/version) re-emits them cleanly and idempotently.
  for (const ext of IOS_EXTENSION_TARGETS) {
    const existingBlock = new RegExp(`^  ${ext.name}:\\n(?: {4}.*\\n)*`, "gm");
    s = s.replace(existingBlock, "");
  }
  const detectedTeam = s.match(/^ *DEVELOPMENT_TEAM:\s*([A-Z0-9]+)\s*$/m)?.[1];
  const team = opts.team ?? detectedTeam;
  const detectedMarketing = s
    .match(/^ *CFBundleShortVersionString:\s*"?([^"\n{}]+)"?\s*$/m)?.[1]
    ?.trim();
  const marketingVersion = opts.marketingVersion ?? detectedMarketing ?? DEFAULT_MARKETING_VERSION;
  const detectedBuild = s
    .match(/^ *CFBundleVersion:\s*"?([^"\n{}]+)"?\s*$/m)?.[1]
    ?.trim();
  const currentProjectVersion = opts.currentProjectVersion ?? detectedBuild ?? marketingVersion;

  // Inject dependencies into the main app target idempotently.
  for (const ext of IOS_EXTENSION_TARGETS) {
    const depLine = `      - target: ${ext.name}`;
    if (!s.includes(depLine)) {
      s = replaceRequired(
        s,
        /(\n    dependencies:\n)/,
        `$1${depLine}\n`,
        `app target dependencies for ${ext.name}`,
      );
    }
  }
  // Append extension target definitions at the end of `targets:`.
  for (const ext of IOS_EXTENSION_TARGETS) {
    const sourcesYaml = ext.sources.map(src => `      - path: ${src}`).join("\n");
    const baseSettings = [
      `        PRODUCT_NAME: ${ext.name}`,
      `        PRODUCT_BUNDLE_IDENTIFIER: ${ext.bundleId}`,
      ...(team ? [`        DEVELOPMENT_TEAM: ${team}`] : []),
      `        MARKETING_VERSION: "${marketingVersion}"`,
      `        CURRENT_PROJECT_VERSION: "${currentProjectVersion}"`,
      "        SKIP_INSTALL: true",
    ];
    const block = [
      `  ${ext.name}:`,
      "    type: app-extension",
      "    platform: iOS",
      "    sources:",
      sourcesYaml,
      "    info:",
      `      path: ${ext.infoPlist}`,
      "    entitlements:",
      `      path: ${ext.entitlements}`,
      "    settings:",
      "      base:",
      ...baseSettings,
      "      groups: [app]",
      "",
    ].join("\n");
    s = s.replace(/\s*$/, "\n") + block;
  }
  return s;
}

/**
 * Notification filtering is a capability Apple grants on request, so it is opt-in behind
 * `FERRYX_MAIL_FILTERING=1`. With it the extension may show nothing for a Gmail change that is no
 * arrival; the relay must then run with `FERRYX_MAIL_ALERT_GMAIL_FILTERING=1`.
 */
export const MAIL_FILTERING_ENTITLEMENT = "com.apple.developer.usernotifications.filtering";

/** FerryxNotify.entitlements: the filtering grant. Idempotent. */
export function patchMailFilteringEntitlements(source) {
  if (source.includes(`<key>${MAIL_FILTERING_ENTITLEMENT}</key>`)) return source;
  return replaceRequired(source, /<\/dict>\s*<\/plist>\s*$/, `\t<key>${MAIL_FILTERING_ENTITLEMENT}</key>\n\t<true/>\n</dict>\n</plist>\n`, "notify entitlements root dict");
}

/** The notify extension's Info.plist: tells `NotificationService` it may suppress. Idempotent. */
export function patchMailFilteringInfoPlist(source) {
  if (source.includes("<key>FerryxMailFiltering</key>")) return source;
  return replaceRequired(source, /<\/dict>\s*<\/plist>\s*$/, "\t<key>FerryxMailFiltering</key>\n\t<true/>\n</dict>\n</plist>\n", "notify Info.plist root dict");
}

/**
 * CarPlay is a managed capability: a build that claims the entitlement without Apple's grant
 * fails to sign, so every CarPlay transform is opt-in behind `FERRYX_CARPLAY=1`.
 *
 * `com.apple.developer.carplay-voice-based-conversation` (iOS 26.4+) is the category that fits a
 * supervisor the user talks to. It requires voice as the primary modality, no text or imagery in
 * response to a query, and at most three templates deep including the root.
 */
export const CARPLAY_ENTITLEMENT = "com.apple.developer.carplay-voice-based-conversation";

/** The scene delegate class the Info.plist manifest names, inside the app's module. */
export const CARPLAY_SCENE_CLASS = "FerryxCarPlaySceneDelegate";

/**
 * project.yml: compile the scene delegate. It lives in `CarPlay/`, which is copied into the
 * generated project next to `Sources/`, so the target must list it as a source directory.
 * Idempotent: a project already listing it is returned unchanged.
 */
export function patchCarPlayProjectYml(source) {
  if (/^ *- path: CarPlay\n/m.test(source)) return source;
  return replaceRequired(
    source,
    /(\n      - path: LaunchScreen\.storyboard\n)/,
    "$1      - path: CarPlay\n",
    "target sources for the CarPlay scene delegate",
  );
}

/**
 * project.yml: link CarPlay.framework. Importing CarPlay compiles without it, but the app fails
 * to link, so the dependency belongs next to the sources. Idempotent.
 */
export function patchCarPlayFrameworks(source) {
  if (/^ *- sdk: CarPlay\.framework\n/m.test(source)) return source;
  return replaceRequired(
    source,
    /(\n      - sdk: CoreGraphics\.framework\n)/,
    "$1      - sdk: CarPlay.framework\n",
    "target framework dependencies for CarPlay",
  );
}

/**
 * Info.plist: declare the CarPlay scene. Without `CPTemplateApplicationSceneSessionRoleApplication`
 * in the manifest, iOS never instantiates the delegate and the app simply has no car surface, with
 * no error to show for it.
 *
 * The car surface transcribes speech with `SFSpeechRecognizer`, and iOS terminates an app that asks
 * for speech-recognition authorization without `NSSpeechRecognitionUsageDescription`, so the purpose
 * string ships with the scene that needs it.
 */
export function patchCarPlayInfoPlist(source) {
  if (source.includes("CPTemplateApplicationSceneSessionRoleApplication")) return source;
  const manifest = [
    "\t<key>NSSpeechRecognitionUsageDescription</key>",
    "\t<string>Hear what you say to the supervisor from CarPlay.</string>",
    "\t<key>UIApplicationSceneManifest</key>",
    "\t<dict>",
    "\t\t<key>UIApplicationSupportsMultipleScenes</key>",
    "\t\t<true/>",
    "\t\t<key>UISceneConfigurations</key>",
    "\t\t<dict>",
    "\t\t\t<key>CPTemplateApplicationSceneSessionRoleApplication</key>",
    "\t\t\t<array>",
    "\t\t\t\t<dict>",
    "\t\t\t\t\t<key>UISceneConfigurationName</key>",
    "\t\t\t\t\t<string>Ferryx CarPlay</string>",
    "\t\t\t\t\t<key>UISceneDelegateClassName</key>",
    `\t\t\t\t\t<string>$(PRODUCT_MODULE_NAME).${CARPLAY_SCENE_CLASS}</string>`,
    "\t\t\t\t</dict>",
    "\t\t\t</array>",
    "\t\t</dict>",
    "\t</dict>",
  ].join("\n");
  return replaceRequired(source, /<\/dict>\s*<\/plist>\s*$/, `${manifest}\n</dict>\n</plist>\n`, "Info.plist root dict for the CarPlay scene manifest");
}

/** Entitlements: the CarPlay grant itself, alongside whatever APNs already put there. */
export function patchCarPlayEntitlements(source) {
  if (source.includes(`<key>${CARPLAY_ENTITLEMENT}</key>`)) return source;
  const entry = `<key>${CARPLAY_ENTITLEMENT}</key>\n\t<true/>`;
  if (!source.trim()) return emptyEntitlements().replace("</dict>", `\t${entry}\n</dict>`);
  if (/<dict\s*\/>/.test(source)) return source.replace(/<dict\s*\/>/, `<dict>\n\t${entry}\n</dict>`);
  // Consume only the newline, not the next line's indentation: matching `\s*` swallowed the tab
  // in front of `aps-environment` and left the plist misaligned.
  return replaceRequired(source, /<dict>[ \t]*\r?\n/, `<dict>\n\t${entry}\n`, "entitlements root dict for the CarPlay grant");
}

/**
 * Info.plist: merge `NSAppTransportSecurity.NSAllowsLocalNetworking = true` from the committed
 * `ios-templates/Info-local-networking.plist`, so the preview iframe may load the companion's own
 * `http://127.0.0.1:<port>` listener while every other host stays HTTPS-only. `template` is that
 * file's text; one that no longer grants exactly local networking fails loudly. Idempotent.
 */
export function patchLocalNetworkingInfoPlist(source, template) {
  if (
    !/<key>NSAppTransportSecurity<\/key>\s*<dict>\s*<key>NSAllowsLocalNetworking<\/key>\s*<true\/>\s*<\/dict>/.test(template)
    || /NSAllowsArbitraryLoads|NSExceptionDomains/.test(template)
  ) {
    throw new Error("ios patch anchor missing: Info-local-networking.plist template");
  }
  const entry = "\t\t<key>NSAllowsLocalNetworking</key>\n\t\t<true/>";
  if (/<key>NSAllowsLocalNetworking<\/key>/.test(source)) {
    return source.replace(/(<key>NSAllowsLocalNetworking<\/key>\s*)<(true|false)\/>/, "$1<true/>");
  }
  if (/<key>NSAppTransportSecurity<\/key>\s*<dict\s*\/>/.test(source)) {
    return source.replace(/<key>NSAppTransportSecurity<\/key>\s*<dict\s*\/>/, `<key>NSAppTransportSecurity</key>\n\t<dict>\n${entry}\n\t</dict>`);
  }
  if (/<key>NSAppTransportSecurity<\/key>\s*<dict>/.test(source)) {
    return source.replace(/(<key>NSAppTransportSecurity<\/key>\s*<dict>)/, `$1\n${entry}`);
  }
  return replaceRequired(
    source,
    /<\/dict>\s*<\/plist>\s*$/,
    `\t<key>NSAppTransportSecurity</key>\n\t<dict>\n${entry}\n\t</dict>\n</dict>\n</plist>\n`,
    "Info.plist root dict for local networking",
  );
}

/** A complete entitlements plist, for when `tauri ios init` leaves the file empty. */
function emptyEntitlements() {
  return `<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0">\n<dict>\n\t<key>aps-environment</key>\n\t<string>development</string>\n</dict>\n</plist>\n`;
}
