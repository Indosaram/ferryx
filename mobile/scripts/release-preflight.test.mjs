import { describe, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  formatPreflightChecklist,
  inspectPngHeader,
  REQUIRED_NDK_VERSION,
  runMobileReleasePreflight,
} from "./release-preflight.mjs";

const MOBILE_DIR = fileURLToPath(new URL("..", import.meta.url));
const REPO_ROOT = path.resolve(MOBILE_DIR, "..");

function makeMinimalPng(width, height, colorType, extraChunks = Buffer.alloc(0)) {
  const sig = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  const ihdrLen = Buffer.alloc(4);
  ihdrLen.writeUInt32BE(13, 0);
  const ihdrType = Buffer.from("IHDR", "ascii");
  const ihdrData = Buffer.alloc(13);
  ihdrData.writeUInt32BE(width, 0);
  ihdrData.writeUInt32BE(height, 4);
  ihdrData[8] = 8; // bit depth
  ihdrData[9] = colorType;
  const crc = Buffer.alloc(4);
  const iend = Buffer.from([0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0, 0, 0, 0]);
  return Buffer.concat([sig, ihdrLen, ihdrType, ihdrData, crc, extraChunks, iend]);
}

function makeTempMobileCopy() {
  const root = mkdtempSync(path.join(tmpdir(), "ferryx-mobile-preflight-"));
  const mobile = path.join(root, "mobile");
  const copyFile = (src, dest) => {
    mkdirSync(path.dirname(dest), { recursive: true });
    cpSync(src, dest);
  };
  copyFile(path.join(MOBILE_DIR, "src-tauri", "tauri.conf.json"), path.join(mobile, "src-tauri", "tauri.conf.json"));
  copyFile(
    path.join(MOBILE_DIR, "src-tauri", "capabilities", "mobile.json"),
    path.join(mobile, "src-tauri", "capabilities", "mobile.json"),
  );
  copyFile(
    path.join(MOBILE_DIR, "ios-templates", "PrivacyInfo.xcprivacy"),
    path.join(mobile, "ios-templates", "PrivacyInfo.xcprivacy"),
  );
  copyFile(
    path.join(MOBILE_DIR, "ios-templates", "Info-local-networking.plist"),
    path.join(mobile, "ios-templates", "Info-local-networking.plist"),
  );
  copyFile(
    path.join(MOBILE_DIR, "android-templates", "network_security_config.xml"),
    path.join(mobile, "android-templates", "network_security_config.xml"),
  );
  copyFile(path.join(REPO_ROOT, "docs", "mail", "store-disclosures.md"), path.join(root, "docs", "mail", "store-disclosures.md"));
  copyFile(path.join(REPO_ROOT, "docs", "mail", "privacy-policy.md"), path.join(root, "docs", "mail", "privacy-policy.md"));

  // Synthesize minimal valid PNG icons to avoid copying megabytes of binaries in unit tests.
  const validPng1024 = makeMinimalPng(1024, 1024, 2);
  const validPngSmall = makeMinimalPng(120, 120, 2);
  const iosIconsDir = path.join(mobile, "src-tauri", "icons", "ios");
  mkdirSync(iosIconsDir, { recursive: true });
  writeFileSync(path.join(mobile, "src-tauri", "icons", "icon.png"), validPng1024);
  writeFileSync(path.join(iosIconsDir, "AppIcon-512@2x.png"), validPng1024);
  for (const name of ["AppIcon-60x60@2x.png", "AppIcon-60x60@3x.png", "AppIcon-76x76@2x.png", "AppIcon-83.5x83.5@2x.png"]) {
    writeFileSync(path.join(iosIconsDir, name), validPngSmall);
  }
  for (const dir of ["mipmap-mdpi", "mipmap-hdpi", "mipmap-xhdpi", "mipmap-xxhdpi", "mipmap-xxxhdpi", "mipmap-anydpi-v26", "values"]) {
    const targetDir = path.join(mobile, "src-tauri", "icons", "android", dir);
    mkdirSync(targetDir, { recursive: true });
    writeFileSync(path.join(targetDir, "ic_launcher.png"), validPngSmall);
  }
  return { root, mobile };
}

describe("mobile release preflight checker", () => {
  test("inspectPngHeader detects RGB vs RGBA, tRNS transparency, and invalid headers", () => {
    const rgb = inspectPngHeader(makeMinimalPng(1024, 1024, 2));
    expect(rgb).toMatchObject({ valid: true, width: 1024, height: 1024, colorType: 2, hasAlpha: false, hasTrns: false });

    const rgba = inspectPngHeader(makeMinimalPng(1024, 1024, 6));
    expect(rgba).toMatchObject({ valid: true, width: 1024, height: 1024, colorType: 6, hasAlpha: true });

    const trnsChunk = Buffer.concat([
      Buffer.from([0, 0, 0, 2]),
      Buffer.from("tRNS", "ascii"),
      Buffer.from([0, 0]),
      Buffer.alloc(4),
    ]);
    const indexedTrns = inspectPngHeader(makeMinimalPng(1024, 1024, 3, trnsChunk));
    expect(indexedTrns).toMatchObject({ valid: true, colorType: 3, hasTrns: true, hasAlpha: true });

    expect(inspectPngHeader(Buffer.from("not a png"))).toMatchObject({ valid: false });
  });

  test("validates the real mobile checkout assets with zero asset failures and actionable env warnings", () => {
    const report = runMobileReleasePreflight({ mobileDir: MOBILE_DIR, repoRoot: REPO_ROOT, env: {} });
    expect(report.summary.fail).toBe(0);
    expect(report.summary.readyForRepoAssets).toBe(true);
    expect(report.summary.readyForOwnerRelease).toBe(false);

    const byId = Object.fromEntries(report.checks.map((c) => [c.id, c]));
    expect(byId["config.tauri"].status).toBe("pass");
    expect(byId["config.capabilities"].status).toBe("pass");
    expect(byId["ios.privacy-manifest"].status).toBe("pass");
    expect(byId["ios.ats-local-networking"].status).toBe("pass");
    expect(byId["ios.icons"].status).toBe("pass");
    expect(byId["android.network-security"].status).toBe("pass");
    expect(byId["android.icons"].status).toBe("pass");
    expect(byId["store.disclosures"].status).toBe("pass");
    expect(byId["env.FERRYX_GOOGLE_IOS_CLIENT_ID"].status).toBe("warn");
    expect(byId["env.FERRYX_MAIL_GMAIL_TOPIC"].status).toBe("warn");

    const checklist = formatPreflightChecklist(report);
    expect(checklist).toContain("Ferryx Mobile Release Preflight");
    expect(checklist).toContain("[PASS]");
    expect(checklist).toContain("[WARN]");
    expect(checklist).toContain("FERRYX_GOOGLE_IOS_CLIENT_ID");
  });

  test("achieves readyForOwnerRelease when all signing and mail env vars are valid", () => {
    const { root, mobile } = makeTempMobileCopy();
    try {
      const keystoreProps = path.join(mobile, "keystore.properties");
      writeFileSync(keystoreProps, "storeFile=/tmp/fake.jks\n");
      const env = {
        APPLE_DEVELOPMENT_TEAM: "5DUM8WPB4C",
        FERRYX_ANDROID_VERSION_CODE: "1004001",
        NDK_HOME: `/sdk/ndk/${REQUIRED_NDK_VERSION}`,
        FERRYX_GOOGLE_IOS_CLIENT_ID: "12345-ios.apps.googleusercontent.com",
        FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH: "abc123signaturehash=",
        FERRYX_GOOGLE_SERVER_CLIENT_ID: "12345-web.apps.googleusercontent.com",
        FERRYX_MAIL_GMAIL_TOPIC: "projects/ferryx-prod/topics/mail-push",
      };
      const report = runMobileReleasePreflight({ mobileDir: mobile, repoRoot: root, env });
      expect(report.summary.fail).toBe(0);
      expect(report.summary.warn).toBe(0);
      expect(report.summary.readyForOwnerRelease).toBe(true);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("fails on alpha iOS marketing icon, missing PrivacyInfo, unsafe cleartext config, and leaked GOCSPX- secret", () => {
    const { root, mobile } = makeTempMobileCopy();
    try {
      // Inject RGBA alpha channel into iOS marketing icon.
      writeFileSync(path.join(mobile, "src-tauri", "icons", "ios", "AppIcon-512@2x.png"), makeMinimalPng(1024, 1024, 6));
      // Corrupt Android network security config with cleartext allowed globally.
      writeFileSync(
        path.join(mobile, "android-templates", "network_security_config.xml"),
        '<network-security-config><base-config cleartextTrafficPermitted="true" /></network-security-config>',
      );
      // Remove PrivacyInfo.xcprivacy.
      rmSync(path.join(mobile, "ios-templates", "PrivacyInfo.xcprivacy"));

      const report = runMobileReleasePreflight({
        mobileDir: mobile,
        repoRoot: root,
        env: {
          FERRYX_GOOGLE_IOS_CLIENT_ID: `${"GOCSPX"}-leaked-desktop-secret`,
          FERRYX_MAIL_GMAIL_TOPIC: "bad-topic-format",
          FERRYX_ANDROID_VERSION_CODE: "0",
        },
      });
      const byId = Object.fromEntries(report.checks.map((c) => [c.id, c]));
      expect(byId["ios.icons"].status).toBe("fail");
      expect(byId["ios.privacy-manifest"].status).toBe("fail");
      expect(byId["android.network-security"].status).toBe("fail");
      expect(byId["env.FERRYX_GOOGLE_IOS_CLIENT_ID"].status).toBe("fail");
      expect(byId["env.FERRYX_MAIL_GMAIL_TOPIC"].status).toBe("fail");
      expect(byId["android.version-code"].status).toBe("fail");
      expect(report.summary.readyForRepoAssets).toBe(false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("filters checks accurately by --platform ios or android", () => {
    const iosReport = runMobileReleasePreflight({ mobileDir: MOBILE_DIR, repoRoot: REPO_ROOT, platform: "ios", env: {} });
    expect(iosReport.checks.some((c) => c.platform === "android")).toBe(false);
    expect(iosReport.checks.some((c) => c.id === "ios.privacy-manifest")).toBe(true);

    const androidReport = runMobileReleasePreflight({ mobileDir: MOBILE_DIR, repoRoot: REPO_ROOT, platform: "android", env: {} });
    expect(androidReport.checks.some((c) => c.platform === "ios")).toBe(false);
    expect(androidReport.checks.some((c) => c.id === "android.network-security")).toBe(true);
  });
});
