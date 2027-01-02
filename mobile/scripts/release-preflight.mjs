// Non-destructive store release preflight checker for Ferryx Mobile (iOS + Android).
// Validates committed store assets, privacy manifest, Android network security policy,
// icons (including pure-JS alpha-free 1024x1024 PNG verification), signing config,
// and Mail/OAuth release environment variables across macOS, Windows, and Linux.
//
// Usage:
//   bun mobile/scripts/release-preflight.mjs [--platform all|ios|android] [--json] [--strict]
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { NDK_VERSION } from "./android-patches.mjs";
import { SECRET_PREFIX } from "./check-release-secrets.mjs";

export const EXPECTED_BUNDLE_ID = "com.ferryx.mobile";
export const EXPECTED_PRODUCT_NAME = "Ferryx";
export const REQUIRED_NDK_VERSION = NDK_VERSION;

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

const REQUIRED_IOS_ICONS = [
  "AppIcon-512@2x.png",
  "AppIcon-60x60@2x.png",
  "AppIcon-60x60@3x.png",
  "AppIcon-76x76@2x.png",
  "AppIcon-83.5x83.5@2x.png",
];

const REQUIRED_ANDROID_ICON_DIRS = [
  "mipmap-mdpi",
  "mipmap-hdpi",
  "mipmap-xhdpi",
  "mipmap-xxhdpi",
  "mipmap-xxxhdpi",
  "mipmap-anydpi-v26",
  "values",
];

const REQUIRED_ANDROID_PINNED_DOMAINS = [
  "ferryx.dev",
  "accounts.google.com",
  "googleapis.com",
  "graph.microsoft.com",
  "login.microsoftonline.com",
];

const REQUIRED_PRIVACY_REASONS = [
  "NSPrivacyAccessedAPICategoryUserDefaults",
  "CA92.1",
  "1C8F.1",
  "NSPrivacyAccessedAPICategoryFileTimestamp",
  "C617.1",
];

/**
 * Pure-JS PNG header and transparency chunk inspector (portable across macOS/Windows/Linux).
 * Returns dimensions and whether the image carries an alpha channel or tRNS transparency chunk.
 */
export function inspectPngHeader(buffer) {
  const bytes = Buffer.isBuffer(buffer) ? buffer : Buffer.from(buffer);
  if (bytes.length < 33 || !bytes.subarray(0, 8).equals(PNG_SIGNATURE)) {
    return { valid: false, reason: "Invalid PNG signature or truncated file" };
  }
  const ihdrType = bytes.subarray(12, 16).toString("ascii");
  if (ihdrType !== "IHDR") {
    return { valid: false, reason: `Expected IHDR chunk first, found '${ihdrType}'` };
  }
  const width = bytes.readUInt32BE(16);
  const height = bytes.readUInt32BE(20);
  const bitDepth = bytes[24];
  const colorType = bytes[25];

  // Scan PNG chunk headers for a tRNS chunk (which adds transparency to indexed/RGB/gray PNGs).
  let hasTrns = false;
  let offset = 8;
  while (offset + 12 <= bytes.length) {
    const chunkLen = bytes.readUInt32BE(offset);
    const chunkType = bytes.subarray(offset + 4, offset + 8).toString("ascii");
    if (chunkType === "tRNS") {
      hasTrns = true;
      break;
    }
    if (chunkType === "IDAT" || chunkType === "IEND") {
      break;
    }
    const nextOffset = offset + 12 + chunkLen;
    if (nextOffset <= offset || nextOffset > bytes.length) break;
    offset = nextOffset;
  }

  // Color types 4 (grayscale+alpha) and 6 (RGBA) carry an alpha channel.
  const hasAlpha = colorType === 4 || colorType === 6 || hasTrns;
  return { valid: true, width, height, bitDepth, colorType, hasTrns, hasAlpha };
}

function includesPlatform(targetPlatform, checkPlatform) {
  return targetPlatform === "all" || checkPlatform === "all" || targetPlatform === checkPlatform;
}

function readTextIfExists(filePath) {
  if (!existsSync(filePath)) return null;
  return readFileSync(filePath, "utf8");
}

function makeCheck(id, category, platform, status, title, detail, action) {
  return action
    ? { id, category, platform, status, title, detail, action }
    : { id, category, platform, status, title, detail };
}

/**
 * Runs non-destructive preflight checks against `mobileDir` and `env`.
 * Never mutates files and never leaks secret values into the report.
 */
export function runMobileReleasePreflight(options = {}) {
  const defaultMobileDir = fileURLToPath(new URL("..", import.meta.url));
  const mobileDir = path.resolve(options.mobileDir ?? defaultMobileDir);
  const repoRoot = options.repoRoot ? path.resolve(options.repoRoot) : path.resolve(mobileDir, "..");
  const env = options.env ?? process.env;
  const targetPlatform = options.platform ?? "all";
  if (!["all", "ios", "android"].includes(targetPlatform)) {
    throw new Error(`Invalid platform '${targetPlatform}'; expected all, ios, or android`);
  }

  const checks = [];
  const push = (check) => {
    if (includesPlatform(targetPlatform, check.platform)) checks.push(check);
  };

  // 1. Tauri mobile config (bundle id, display name, semver version, CSP, min SDKs)
  const tauriConfPath = path.join(mobileDir, "src-tauri", "tauri.conf.json");
  const tauriConfRaw = readTextIfExists(tauriConfPath);
  if (tauriConfRaw === null) {
    push(makeCheck(
      "config.tauri",
      "config",
      "all",
      "fail",
      "Mobile Tauri config",
      `Missing ${path.relative(mobileDir, tauriConfPath)}`,
      "Restore mobile/src-tauri/tauri.conf.json before releasing.",
    ));
  } else {
    try {
      const conf = JSON.parse(tauriConfRaw);
      const problems = [];
      if (conf.identifier !== EXPECTED_BUNDLE_ID) {
        problems.push(`identifier is '${conf.identifier}' (expected '${EXPECTED_BUNDLE_ID}')`);
      }
      if (conf.productName !== EXPECTED_PRODUCT_NAME) {
        problems.push(`productName is '${conf.productName}' (expected '${EXPECTED_PRODUCT_NAME}')`);
      }
      if (typeof conf.version !== "string" || !/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(conf.version)) {
        problems.push(`version '${conf.version}' is not plain semver`);
      }
      if (!conf.bundle?.android?.minSdkVersion) {
        problems.push("bundle.android.minSdkVersion is unset");
      }
      if (!conf.bundle?.iOS?.minimumSystemVersion) {
        problems.push("bundle.iOS.minimumSystemVersion is unset");
      }
      if (typeof conf.app?.security?.csp !== "string" || conf.app.security.csp.trim().length === 0) {
        problems.push("app.security.csp is missing");
      }
      if (problems.length > 0) {
        push(makeCheck(
          "config.tauri",
          "config",
          "all",
          "fail",
          "Mobile Tauri config",
          problems.join("; "),
          "Fix mobile/src-tauri/tauri.conf.json store metadata and security settings.",
        ));
      } else {
        push(makeCheck(
          "config.tauri",
          "config",
          "all",
          "pass",
          "Mobile Tauri config",
          `${conf.productName} ${conf.version} (${conf.identifier}), Android API >= ${conf.bundle.android.minSdkVersion}, iOS >= ${conf.bundle.iOS.minimumSystemVersion}`,
        ));
      }
    } catch (error) {
      push(makeCheck(
        "config.tauri",
        "config",
        "all",
        "fail",
        "Mobile Tauri config",
        `Invalid JSON in tauri.conf.json: ${error instanceof Error ? error.message : String(error)}`,
        "Fix JSON syntax in mobile/src-tauri/tauri.conf.json.",
      ));
    }
  }

  // 2. Mobile capabilities scope
  const capabilitiesPath = path.join(mobileDir, "src-tauri", "capabilities", "mobile.json");
  const capabilitiesRaw = readTextIfExists(capabilitiesPath);
  if (capabilitiesRaw === null) {
    push(makeCheck(
      "config.capabilities",
      "config",
      "all",
      "fail",
      "Mobile capability manifest",
      "Missing src-tauri/capabilities/mobile.json",
      "Restore mobile/src-tauri/capabilities/mobile.json.",
    ));
  } else {
    try {
      const cap = JSON.parse(capabilitiesRaw);
      const opener = Array.isArray(cap.permissions)
        ? cap.permissions.find((p) => typeof p === "object" && p !== null && p.identifier === "opener:allow-open-url")
        : null;
      const urls = Array.isArray(opener?.allow) ? opener.allow.map((entry) => entry?.url) : [];
      const hasHttps = urls.includes("https://*");
      const hasUnsafeWildcard = urls.some((u) => u === "*" || u === "http://*");
      if (!hasHttps || hasUnsafeWildcard) {
        push(makeCheck(
          "config.capabilities",
          "config",
          "all",
          "fail",
          "Mobile capability manifest",
          `Unexpected opener URL allowlist: ${JSON.stringify(urls)}`,
          "Scope opener:allow-open-url in src-tauri/capabilities/mobile.json to https://* and mailto:* only.",
        ));
      } else {
        push(makeCheck(
          "config.capabilities",
          "config",
          "all",
          "pass",
          "Mobile capability manifest",
          `Opener scoped to ${urls.join(", ")}`,
        ));
      }
    } catch (error) {
      push(makeCheck(
        "config.capabilities",
        "config",
        "all",
        "fail",
        "Mobile capability manifest",
        `Invalid JSON: ${error instanceof Error ? error.message : String(error)}`,
        "Fix JSON syntax in mobile/src-tauri/capabilities/mobile.json.",
      ));
    }
  }

  // 3. iOS Privacy Manifest (PrivacyInfo.xcprivacy)
  const privacyPath = path.join(mobileDir, "ios-templates", "PrivacyInfo.xcprivacy");
  const privacyXml = readTextIfExists(privacyPath);
  if (privacyXml === null) {
    push(makeCheck(
      "ios.privacy-manifest",
      "privacy",
      "ios",
      "fail",
      "iOS PrivacyInfo.xcprivacy",
      "Missing ios-templates/PrivacyInfo.xcprivacy",
      "Add mobile/ios-templates/PrivacyInfo.xcprivacy before archiving for App Store Connect.",
    ));
  } else {
    const missingTokens = [];
    if (!/<key>NSPrivacyTracking<\/key>\s*<false\s*\/>/.test(privacyXml)) {
      missingTokens.push("NSPrivacyTracking=false");
    }
    if (!privacyXml.includes("<key>NSPrivacyCollectedDataTypes</key>")) {
      missingTokens.push("NSPrivacyCollectedDataTypes");
    }
    for (const token of REQUIRED_PRIVACY_REASONS) {
      if (!privacyXml.includes(token)) missingTokens.push(token);
    }
    if (missingTokens.length > 0) {
      push(makeCheck(
        "ios.privacy-manifest",
        "privacy",
        "ios",
        "fail",
        "iOS PrivacyInfo.xcprivacy",
        `Missing required privacy declarations: ${missingTokens.join(", ")}`,
        "Update mobile/ios-templates/PrivacyInfo.xcprivacy to declare tracking=false, collected data types, and required-reason APIs.",
      ));
    } else {
      push(makeCheck(
        "ios.privacy-manifest",
        "privacy",
        "ios",
        "pass",
        "iOS PrivacyInfo.xcprivacy",
        "Valid plist declaring NSPrivacyTracking=false, collected data types, and UserDefaults/FileTimestamp API reasons",
      ));
    }
  }

  // 4. iOS App Transport Security local networking plist
  const atsPath = path.join(mobileDir, "ios-templates", "Info-local-networking.plist");
  const atsXml = readTextIfExists(atsPath);
  if (atsXml === null) {
    push(makeCheck(
      "ios.ats-local-networking",
      "security",
      "ios",
      "fail",
      "iOS App Transport Security plist",
      "Missing ios-templates/Info-local-networking.plist",
      "Restore mobile/ios-templates/Info-local-networking.plist.",
    ));
  } else if (/<key>NSAllowsArbitraryLoads<\/key>\s*<true\s*\/>/.test(atsXml)) {
    push(makeCheck(
      "ios.ats-local-networking",
      "security",
      "ios",
      "fail",
      "iOS App Transport Security plist",
      "NSAllowsArbitraryLoads is enabled; App Store review rejects blanket cleartext",
      "Remove NSAllowsArbitraryLoads=true and keep NSAllowsLocalNetworking=true only.",
    ));
  } else if (!/<key>NSAllowsLocalNetworking<\/key>\s*<true\s*\/>/.test(atsXml)) {
    push(makeCheck(
      "ios.ats-local-networking",
      "security",
      "ios",
      "fail",
      "iOS App Transport Security plist",
      "Missing NSAllowsLocalNetworking=true for loopback preview proxy",
      "Ensure NSAllowsLocalNetworking is enabled in ios-templates/Info-local-networking.plist.",
    ));
  } else {
    push(makeCheck(
      "ios.ats-local-networking",
      "security",
      "ios",
      "pass",
      "iOS App Transport Security plist",
      "HTTPS-only outside NSAllowsLocalNetworking (no NSAllowsArbitraryLoads)",
    ));
  }

  // 5. Android Network Security Config
  const nscPath = path.join(mobileDir, "android-templates", "network_security_config.xml");
  const nscXml = readTextIfExists(nscPath);
  if (nscXml === null) {
    push(makeCheck(
      "android.network-security",
      "security",
      "android",
      "fail",
      "Android network_security_config.xml",
      "Missing android-templates/network_security_config.xml",
      "Restore mobile/android-templates/network_security_config.xml.",
    ));
  } else {
    const problems = [];
    if (!/<base-config[^>]*cleartextTrafficPermitted="false"/.test(nscXml)) {
      problems.push('base-config must set cleartextTrafficPermitted="false"');
    }
    const cleartextDomains = [...nscXml.matchAll(/<domain-config[^>]*cleartextTrafficPermitted="true"[^>]*>([\s\S]*?)<\/domain-config>/g)]
      .flatMap((m) => [...m[1].matchAll(/<domain[^>]*>([^<]+)<\/domain>/g)].map((d) => d[1].trim()));
    if (cleartextDomains.length === 0 || cleartextDomains.some((d) => d !== "127.0.0.1")) {
      problems.push(`cleartext domains must be loopback 127.0.0.1 only (found: ${cleartextDomains.join(", ") || "none"})`);
    }
    for (const domain of REQUIRED_ANDROID_PINNED_DOMAINS) {
      if (!nscXml.includes(`>${domain}<`)) {
        problems.push(`missing system-CA domain rule for ${domain}`);
      }
    }
    if (problems.length > 0) {
      push(makeCheck(
        "android.network-security",
        "security",
        "android",
        "fail",
        "Android network_security_config.xml",
        problems.join("; "),
        "Keep cleartext disabled globally, allow loopback 127.0.0.1 only, and pin system CAs for Ferryx/Google/Microsoft hosts.",
      ));
    } else {
      push(makeCheck(
        "android.network-security",
        "security",
        "android",
        "pass",
        "Android network_security_config.xml",
        "Global cleartext disabled, loopback 127.0.0.1 scoped, system-CA rules present for auth/relay domains",
      ));
    }
  }

  // 6. iOS AppIcon set + alpha-free 1024x1024 marketing icon check
  const iosIconsDir = path.join(mobileDir, "src-tauri", "icons", "ios");
  const missingIosIcons = REQUIRED_IOS_ICONS.filter((name) => !existsSync(path.join(iosIconsDir, name)));
  if (missingIosIcons.length > 0) {
    push(makeCheck(
      "ios.icons",
      "assets",
      "ios",
      "fail",
      "iOS AppIcon assets",
      `Missing iOS icons: ${missingIosIcons.join(", ")}`,
      "Run `cd mobile && bun run icons` to regenerate the flattened iOS AppIcon set.",
    ));
  } else {
    const marketingPath = path.join(iosIconsDir, "AppIcon-512@2x.png");
    const header = inspectPngHeader(readFileSync(marketingPath));
    if (!header.valid) {
      push(makeCheck(
        "ios.icons",
        "assets",
        "ios",
        "fail",
        "iOS AppIcon assets",
        `AppIcon-512@2x.png is unreadable: ${header.reason}`,
        "Regenerate icons with `cd mobile && bun run icons`.",
      ));
    } else if (header.width !== 1024 || header.height !== 1024) {
      push(makeCheck(
        "ios.icons",
        "assets",
        "ios",
        "fail",
        "iOS AppIcon assets",
        `AppIcon-512@2x.png is ${header.width}x${header.height} (App Store Connect requires 1024x1024)`,
        "Regenerate icons with `cd mobile && bun run icons`.",
      ));
    } else if (header.hasAlpha) {
      push(makeCheck(
        "ios.icons",
        "assets",
        "ios",
        "fail",
        "iOS AppIcon assets",
        `AppIcon-512@2x.png carries an alpha channel (colorType=${header.colorType}, tRNS=${header.hasTrns}); App Store Connect rejects transparent icons`,
        "Flatten iOS icons onto #0a0a0a with `cd mobile && bun run icons`.",
      ));
    } else {
      push(makeCheck(
        "ios.icons",
        "assets",
        "ios",
        "pass",
        "iOS AppIcon assets",
        `All ${REQUIRED_IOS_ICONS.length} required sizes present; AppIcon-512@2x.png is 1024x1024 alpha-free (colorType=${header.colorType})`,
      ));
    }
  }

  // 7. Android launcher & adaptive icons
  const androidIconsDir = path.join(mobileDir, "src-tauri", "icons", "android");
  const rootIconPath = path.join(mobileDir, "src-tauri", "icons", "icon.png");
  const missingAndroidDirs = REQUIRED_ANDROID_ICON_DIRS.filter((dir) => {
    const full = path.join(androidIconsDir, dir);
    return !existsSync(full) || readdirSync(full).length === 0;
  });
  const rootIconValid = existsSync(rootIconPath) && inspectPngHeader(readFileSync(rootIconPath)).valid;
  if (missingAndroidDirs.length > 0 || !rootIconValid) {
    const issues = [];
    if (!rootIconValid) issues.push("src-tauri/icons/icon.png missing or invalid PNG");
    if (missingAndroidDirs.length > 0) issues.push(`missing/empty Android resource dirs: ${missingAndroidDirs.join(", ")}`);
    push(makeCheck(
      "android.icons",
      "assets",
      "android",
      "fail",
      "Android launcher icons",
      issues.join("; "),
      "Regenerate launcher and adaptive icons with `cd mobile && bun run icons`.",
    ));
  } else {
    push(makeCheck(
      "android.icons",
      "assets",
      "android",
      "pass",
      "Android launcher icons",
      `Store icon.png and all ${REQUIRED_ANDROID_ICON_DIRS.length} Android mipmap/adaptive resource directories present`,
    ));
  }

  // 8. Store disclosure & privacy policy docs
  const disclosuresPath = path.join(repoRoot, "docs", "mail", "store-disclosures.md");
  const privacyDocPath = path.join(repoRoot, "docs", "mail", "privacy-policy.md");
  const missingDocs = [disclosuresPath, privacyDocPath].filter((p) => !existsSync(p));
  if (missingDocs.length === 0) {
    push(makeCheck(
      "store.disclosures",
      "docs",
      "all",
      "pass",
      "Store privacy & data safety disclosures",
      "docs/mail/store-disclosures.md and docs/mail/privacy-policy.md present",
    ));
  } else {
    push(makeCheck(
      "store.disclosures",
      "docs",
      "all",
      "warn",
      "Store privacy & data safety disclosures",
      `Missing ${missingDocs.map((p) => path.relative(repoRoot, p)).join(", ")}`,
      "Run preflight from the monorepo checkout or confirm disclosures before submitting store forms.",
    ));
  }

  // 9. Signing & build environment checks (non-destructive; warn when owner-local vars are unset)
  const appleTeam = env.APPLE_DEVELOPMENT_TEAM?.trim() ?? "";
  if (appleTeam.length === 0) {
    push(makeCheck(
      "ios.signing.team",
      "signing",
      "ios",
      "warn",
      "APPLE_DEVELOPMENT_TEAM",
      "Not set in current environment",
      "Export APPLE_DEVELOPMENT_TEAM=<10-char team ID> before running `bun run ios:init` and `bun run ios:build`.",
    ));
  } else if (!/^[A-Z0-9]{10}$/.test(appleTeam)) {
    push(makeCheck(
      "ios.signing.team",
      "signing",
      "ios",
      "fail",
      "APPLE_DEVELOPMENT_TEAM",
      "Configured value does not match Apple's 10-character alphanumeric team ID format",
      "Set APPLE_DEVELOPMENT_TEAM to your 10-character Apple Developer Team ID.",
    ));
  } else {
    push(makeCheck(
      "ios.signing.team",
      "signing",
      "ios",
      "pass",
      "APPLE_DEVELOPMENT_TEAM",
      "Set (10-character Apple Team ID)",
    ));
  }

  const explicitKeystore = env.FERRYX_ANDROID_KEYSTORE_PROPERTIES?.trim() ?? "";
  const defaultKeystore = path.join(mobileDir, "keystore.properties");
  if (explicitKeystore.length > 0) {
    if (existsSync(explicitKeystore)) {
      push(makeCheck(
        "android.signing.keystore",
        "signing",
        "android",
        "pass",
        "Android upload keystore properties",
        "FERRYX_ANDROID_KEYSTORE_PROPERTIES points to an existing file",
      ));
    } else {
      push(makeCheck(
        "android.signing.keystore",
        "signing",
        "android",
        "fail",
        "Android upload keystore properties",
        `FERRYX_ANDROID_KEYSTORE_PROPERTIES file not found: ${explicitKeystore}`,
        "Point FERRYX_ANDROID_KEYSTORE_PROPERTIES to your upload keystore.properties file.",
      ));
    }
  } else if (existsSync(defaultKeystore)) {
    push(makeCheck(
      "android.signing.keystore",
      "signing",
      "android",
      "pass",
      "Android upload keystore properties",
      "mobile/keystore.properties present (gitignored)",
    ));
  } else {
    push(makeCheck(
      "android.signing.keystore",
      "signing",
      "android",
      "warn",
      "Android upload keystore properties",
      "Neither mobile/keystore.properties nor FERRYX_ANDROID_KEYSTORE_PROPERTIES is configured; Gradle will produce unsigned builds",
      "Create mobile/keystore.properties (or export FERRYX_ANDROID_KEYSTORE_PROPERTIES) per mobile/README.md.",
    ));
  }

  const versionCode = env.FERRYX_ANDROID_VERSION_CODE?.trim() ?? "";
  if (versionCode.length === 0) {
    push(makeCheck(
      "android.version-code",
      "signing",
      "android",
      "warn",
      "FERRYX_ANDROID_VERSION_CODE",
      "Not set; build will fall back to Tauri's version-derived code",
      "Export a strictly increasing integer FERRYX_ANDROID_VERSION_CODE before uploading to Google Play.",
    ));
  } else if (!/^[1-9]\d*$/.test(versionCode)) {
    push(makeCheck(
      "android.version-code",
      "signing",
      "android",
      "fail",
      "FERRYX_ANDROID_VERSION_CODE",
      `Invalid value '${versionCode}'; Play Console requires a positive integer`,
      "Export FERRYX_ANDROID_VERSION_CODE as a positive integer (e.g. 1004001).",
    ));
  } else {
    push(makeCheck(
      "android.version-code",
      "signing",
      "android",
      "pass",
      "FERRYX_ANDROID_VERSION_CODE",
      `Set to ${versionCode}`,
    ));
  }

  const ndkHome = env.NDK_HOME?.trim() ?? "";
  if (ndkHome.includes(REQUIRED_NDK_VERSION)) {
    push(makeCheck(
      "android.ndk",
      "toolchain",
      "android",
      "pass",
      `Android NDK ${REQUIRED_NDK_VERSION}`,
      "NDK_HOME targets the 16 KB page-alignment NDK release",
    ));
  } else {
    push(makeCheck(
      "android.ndk",
      "toolchain",
      "android",
      "warn",
      `Android NDK ${REQUIRED_NDK_VERSION}`,
      ndkHome ? `NDK_HOME does not match ${REQUIRED_NDK_VERSION}` : "NDK_HOME is unset",
      `Export NDK_HOME="$ANDROID_HOME/ndk/${REQUIRED_NDK_VERSION}" for 16 KB ELF page alignment.`,
    ));
  }

  // 10. Mail & OAuth build-time environment variables (never print values; block GOCSPX- secret leaks)
  const mailVars = [
    {
      name: "FERRYX_GOOGLE_IOS_CLIENT_ID",
      platform: "ios",
      without: "Gmail sign-in is disabled in the iOS build",
      secretGuard: true,
    },
    {
      name: "FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH",
      platform: "android",
      without: "Microsoft sign-in is disabled in the Android build",
      secretGuard: false,
    },
    {
      name: "FERRYX_GOOGLE_SERVER_CLIENT_ID",
      platform: "android",
      without: "instant Gmail alerts cannot be enabled on Android",
      secretGuard: true,
    },
    {
      name: "FERRYX_MAIL_GMAIL_TOPIC",
      platform: "all",
      without: "instant Gmail alerts cannot be enabled",
      secretGuard: false,
      pattern: /^projects\/[^/\s]+\/topics\/[^/\s]+$/,
      patternHint: "projects/<project>/topics/<topic>",
    },
  ];

  for (const spec of mailVars) {
    const value = env[spec.name]?.trim() ?? "";
    if (value.length === 0) {
      push(makeCheck(
        `env.${spec.name}`,
        "env",
        spec.platform,
        "warn",
        spec.name,
        `Not set (${spec.without})`,
        `Export ${spec.name} before release build (see mobile/README.md, "Mail settings").`,
      ));
    } else if (spec.secretGuard && value.includes(SECRET_PREFIX)) {
      push(makeCheck(
        `env.${spec.name}`,
        "env",
        spec.platform,
        "fail",
        spec.name,
        `Value contains desktop client secret prefix '${SECRET_PREFIX}'; mobile OAuth clients must be public client IDs only`,
        `Replace ${spec.name} with the public OAuth client ID, never a client secret.`,
      ));
    } else if (spec.pattern && !spec.pattern.test(value)) {
      push(makeCheck(
        `env.${spec.name}`,
        "env",
        spec.platform,
        "fail",
        spec.name,
        `Value does not match expected format ${spec.patternHint}`,
        `Set ${spec.name} to ${spec.patternHint}.`,
      ));
    } else {
      push(makeCheck(
        `env.${spec.name}`,
        "env",
        spec.platform,
        "pass",
        spec.name,
        "Configured in environment",
      ));
    }
  }

  const pass = checks.filter((c) => c.status === "pass").length;
  const warn = checks.filter((c) => c.status === "warn").length;
  const fail = checks.filter((c) => c.status === "fail").length;

  return {
    schemaVersion: 1,
    platform: targetPlatform,
    mobileDir,
    summary: {
      pass,
      warn,
      fail,
      readyForRepoAssets: fail === 0,
      readyForOwnerRelease: fail === 0 && warn === 0,
    },
    checks,
  };
}

export function formatPreflightChecklist(report) {
  const lines = [
    `Ferryx Mobile Release Preflight (platform: ${report.platform})`,
    `Summary: ${report.summary.pass} pass, ${report.summary.warn} warn, ${report.summary.fail} fail`,
    "",
  ];
  const tag = { pass: "[PASS]", warn: "[WARN]", fail: "[FAIL]" };
  for (const check of report.checks) {
    lines.push(`${tag[check.status]} (${check.platform}) ${check.title}: ${check.detail}`);
    if (check.action) {
      lines.push(`       -> Action: ${check.action}`);
    }
  }
  return lines.join("\n");
}

function parseCliArgs(argv) {
  let platform = "all";
  let json = false;
  let strict = false;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--json") {
      json = true;
    } else if (arg === "--strict") {
      strict = true;
    } else if (arg === "--platform") {
      platform = argv[i + 1] ?? "";
      i += 1;
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  return { platform, json, strict };
}

if (import.meta.main) {
  try {
    const { platform, json, strict } = parseCliArgs(process.argv.slice(2));
    const report = runMobileReleasePreflight({ platform });
    if (json) {
      console.log(JSON.stringify(report, null, 2));
    } else {
      console.log(formatPreflightChecklist(report));
    }
    if (report.summary.fail > 0 || (strict && report.summary.warn > 0)) {
      process.exitCode = 1;
    }
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
