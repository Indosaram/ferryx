import { describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  AGP_VERSION, ANDROID_AUTO_FILES, AUTOMOTIVE_APP_DESC_TARGET, BIOMETRIC_BRIDGE_PROGUARD, BIOMETRIC_BRIDGE_TARGET, BIOMETRIC_BRIDGE_TEMPLATE, BIOMETRIC_DEPENDENCY, CAR_APP_DEPENDENCY, CAR_APP_PROJECTED_DEPENDENCY, CAR_AUTO_PROGUARD, GRADLE_VERSION, MAIN_ACTIVITY,
  NDK_VERSION, NETWORK_SECURITY_ATTRIBUTE, NETWORK_SECURITY_DEBUG_TARGET, NETWORK_SECURITY_TARGET, NETWORK_SECURITY_TEMPLATE,
  NOTIFICATION_TAP_BRIDGE_PROGUARD, NOTIFICATION_TAP_BRIDGE_TARGET, NOTIFICATION_TAP_BRIDGE_TEMPLATE, TRANSCRIPT_EXPORT_BRIDGE_PROGUARD,
  TRANSCRIPT_EXPORT_BRIDGE_TARGET, TRANSCRIPT_EXPORT_BRIDGE_TEMPLATE, FCM_EXTENSION_FILE, GOOGLE_SERVICES_CLASSPATH, installAndroidAuto, installAndroidExtensions, installBiometricBridge,
  installNetworkSecurityConfig, installNotificationTapBridge, installTranscriptExportBridge, patchAgp, patchAppGradle, patchAppGradleAndroidAuto, patchGoogleServicesClasspath, patchGradleWrapper, patchKotlin, KOTLIN_VERSION,
  patchManifestAndroidAuto, patchManifestExtensions, patchManifestNetworkSecurity, installMailAuthBridge, MAIL_AUTH_BRIDGE_PROGUARD,
  patchTheme, installMailKeystoreBridge, MAIL_KEYSTORE_BRIDGE_PROGUARD, MAIL_KEYSTORE_BRIDGE_TARGET, MAIL_KEYSTORE_BRIDGE_TEMPLATE,
  installRustlsVerifierKeepRule, patchAppGradleRustlsVerifier, RUSTLS_VERIFIER_PROGUARD,
  installMailAttachmentBridge, MAIL_ATTACHMENT_BRIDGE_PROGUARD, MAIL_ATTACHMENT_BRIDGE_TARGET,
  installPushBridge, POST_NOTIFICATIONS_PERMISSION, PUSH_BRIDGE_PROGUARD, PUSH_BRIDGE_TARGET,
} from "./android-patches.mjs";
import { nativeBuildEnv } from "./native-env.mjs";
import { checkListing, compileCommands, discoverNativeTests, parseNativeTestList } from "./native-tests.mjs";
import {
  INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY,
  IOS_EXTENSION_TARGETS,
  KEYCHAIN_ACCESS_GROUP,
  PUSH_SEAL_KEYCHAIN_ACCESS_GROUP,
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
  patchProjectYml,
  REFRESH_TASK_ID,
} from "./ios-patches.mjs";

// Fixtures are the raw tauri-cli 2.11.4 mobile templates the init scripts patch.
const fixture = name => readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8");
// Lowered SDK levels prove the patch sets them, not that the template already had them.
const appGradle = fixture("app.build.gradle.kts").replace("compileSdk = 36", "compileSdk = 34").replace("targetSdk = 36", "targetSdk = 34");

describe("android patches", () => {
  test("app gradle targets and compiles against API 36 with NDK r28", () => {
    const out = patchAppGradle(appGradle);
    expect(out).toMatch(/compileSdk = 36\b/);
    expect(out).toMatch(/targetSdk = 36\b/);
    expect(out).toContain(`ndkVersion = "${NDK_VERSION}"`);
  });

  test("release build type uses the keystore signing config when present", () => {
    const out = patchAppGradle(appGradle);
    expect(out).toContain(`System.getenv("FERRYX_ANDROID_KEYSTORE_PROPERTIES")`);
    expect(out).toMatch(/signingConfigs \{[\s\S]*create\("release"\)[\s\S]*storeFile = file\(/);
    expect(out).toMatch(/getByName\("release"\) \{\n\s+signingConfigs\.findByName\("release"\)\?\.let \{ signingConfig = it \}/);
  });

  test("versionCode prefers FERRYX_ANDROID_VERSION_CODE over tauri.properties", () => {
    const out = patchAppGradle(appGradle);
    expect(out).toContain(`System.getenv("FERRYX_ANDROID_VERSION_CODE")`);
    expect(out).toMatch(/versionCode = ferryxVersionCode \?: tauriProperties/);
  });

  test("app gradle patch fails loudly when the template drifts", () => {
    expect(() => patchAppGradle("plugins {}\n")).toThrow(/compileSdk/);
  });

  test("AGP, Kotlin and the Gradle wrapper are pinned", () => {
    expect(patchKotlin(`classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:1.9.25")`)).toBe(`classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:${KOTLIN_VERSION}")`);
    expect(patchAgp(`classpath("com.android.tools.build:gradle:8.11.0")`)).toBe(`classpath("com.android.tools.build:gradle:${AGP_VERSION}")`);
    expect(patchGradleWrapper("distributionUrl=https\\://services.gradle.org/distributions/gradle-8.9-bin.zip"))
      .toContain(`gradle-${GRADLE_VERSION}-bin.zip`);
  });

  test("the Google Services plugin joins the root build script classpath beside AGP", () => {
    const agp = `        classpath("com.android.tools.build:gradle:${AGP_VERSION}")\n`;
    const kotlin = `        classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:1.9.25")\n`;
    const root = `buildscript {\n    dependencies {\n${agp}${kotlin}    }\n}\n`;
    const out = patchGoogleServicesClasspath(root);
    expect(out).toBe(root.replace(agp, `${agp}        classpath("${GOOGLE_SERVICES_CLASSPATH}")\n`));
    expect(patchGoogleServicesClasspath(out)).toBe(out);
    expect(() => patchGoogleServicesClasspath("buildscript {}\n")).toThrow(/AGP classpath/);
  });

  test("the certificate verifier's Kotlin component is added to Gradle once and kept by R8", () => {
    const once = patchAppGradleRustlsVerifier(patchAppGradle(appGradle));
    expect(once).toContain(`add("implementation", "org.rustls:rustls-platform-verifier")`);
    expect(once).toContain("android-release-support/maven/");
    expect(once).toContain(`layout.projectDirectory.file("../../../Cargo.lock")`);
    expect(once).toContain(`it.trim() == "name = \\"rustls-platform-verifier-android\\""`);
    expect(patchAppGradleRustlsVerifier(once)).toBe(once);
    const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-gen-"));
    try {
      const rule = installRustlsVerifierKeepRule(genRoot);
      expect(rule).toBe(path.join(genRoot, RUSTLS_VERIFIER_PROGUARD));
      expect(readFileSync(rule, "utf8")).toContain("-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }");
    } finally {
      rmSync(genRoot, { recursive: true, force: true });
    }
  });

  test("theme paints the window and splash with the shell colour", () => {
    const out = patchTheme(fixture("themes.xml"));
    expect(out).toContain(`<item name="android:windowBackground">@color/ferryx_shell</item>`);
    expect(out).toContain(`<item name="android:windowSplashScreenBackground" tools:targetApi="31">@color/ferryx_shell</item>`);
  });

  test("app gradle adds the androidx.biometric dependency the secret bridge needs", () => {
    const out = patchAppGradle(appGradle);
    expect(out).toMatch(new RegExp(`\\ndependencies \\{\\n    implementation\\("${BIOMETRIC_DEPENDENCY.replaceAll(".", "\\.")}"\\)\\n`));
    expect(out.split(BIOMETRIC_DEPENDENCY)).toHaveLength(2);
  });

  test("MainActivity registers the biometric secret bridge after the activity is created", () => {
    const created = MAIN_ACTIVITY.indexOf("super.onCreate(savedInstanceState)");
    const attached = MAIN_ACTIVITY.indexOf("BiometricSecretBridge.attach(this)");
    expect(created).toBeGreaterThan(0);
    expect(attached).toBeGreaterThan(created);
    expect(MAIN_ACTIVITY).toMatch(/^package com\.ferryx\.mobile$/m);
  });

  test("the committed bridge is copied into the generated Kotlin package beside MainActivity", () => {
    const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
    const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-gen-"));
    try {
      const target = installBiometricBridge(mobileRoot, genRoot);
      expect(target).toBe(path.join(genRoot, BIOMETRIC_BRIDGE_TARGET));
      expect(path.dirname(BIOMETRIC_BRIDGE_TARGET)).toBe("app/src/main/java/com/ferryx/mobile");
      const template = readFileSync(path.join(mobileRoot, BIOMETRIC_BRIDGE_TEMPLATE), "utf8");
      expect(readFileSync(target, "utf8")).toBe(template);
      expect(template).toMatch(/^package com\.ferryx\.mobile$/m);
      for (const method of ["attach", "listNames", "save", "delete", "readForSealing"]) {
        expect(template).toMatch(new RegExp(`@JvmStatic\\n\\s+fun ${method}\\(`));
      }
      expect(template).toContain("setUserAuthenticationRequired(true)");
      expect(template).toContain("setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG)");
      expect(template).toContain(".setAllowedAuthenticators(BIOMETRIC_STRONG)");
      // R8 must keep the JNI-only statics in release (isMinifyEnabled = true).
      expect(BIOMETRIC_BRIDGE_PROGUARD).toBe("app/proguard-biometric-bridge.pro");
      const keep = readFileSync(path.join(genRoot, BIOMETRIC_BRIDGE_PROGUARD), "utf8");
      expect(keep).toMatch(/-keep class com\.ferryx\.mobile\.BiometricSecretBridge \{\s*public static \*;\s*\}/);
      installBiometricBridge(mobileRoot, genRoot);
      expect(readFileSync(path.join(genRoot, BIOMETRIC_BRIDGE_PROGUARD), "utf8")).toBe(keep);
    } finally {
      rmSync(genRoot, { recursive: true, force: true });
    }
  });

  test("a bridge template that drifted out of the app package fails loudly", () => {
    const mobileRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-template-"));
    try {
      const templateDir = path.join(mobileRoot, path.dirname(BIOMETRIC_BRIDGE_TEMPLATE));
      mkdirSync(templateDir, { recursive: true });
      writeFileSync(path.join(mobileRoot, BIOMETRIC_BRIDGE_TEMPLATE), "package com.other\nobject BiometricSecretBridge\n");
      expect(() => installBiometricBridge(mobileRoot, mobileRoot)).toThrow(/BiometricSecretBridge template/);
    } finally {
      rmSync(mobileRoot, { recursive: true, force: true });
    }
  });

  test("MainActivity forwards cold-launch and warm-resume intents to the notification tap bridge", () => {
    const created = MAIN_ACTIVITY.indexOf("super.onCreate(savedInstanceState)");
    const coldLaunch = MAIN_ACTIVITY.indexOf("NotificationTapBridge.handleIntent(intent)");
    expect(coldLaunch).toBeGreaterThan(created);
    expect(MAIN_ACTIVITY.indexOf("BiometricSecretBridge.attach(this)")).toBeGreaterThan(created);
    expect(MAIN_ACTIVITY).toContain("import android.content.Intent\n");
    expect(MAIN_ACTIVITY).toMatch(
      /override fun onNewIntent\(intent: Intent\) \{\n\s+super\.onNewIntent\(intent\)\n\s+setIntent\(intent\)\n(\s+\/\/.*\n)?\s+NotificationTapBridge\.handleIntent\(intent\)\n/,
    );
    expect(MAIN_ACTIVITY.split("NotificationTapBridge.handleIntent(intent)")).toHaveLength(3);
  });

  test("the notification tap bridge and its R8 keep rule are copied beside MainActivity", () => {
    const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
    const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-gen-"));
    try {
      const target = installNotificationTapBridge(mobileRoot, genRoot);
      expect(target).toBe(path.join(genRoot, NOTIFICATION_TAP_BRIDGE_TARGET));
      expect(path.dirname(NOTIFICATION_TAP_BRIDGE_TARGET)).toBe("app/src/main/java/com/ferryx/mobile");
      const template = readFileSync(path.join(mobileRoot, NOTIFICATION_TAP_BRIDGE_TEMPLATE), "utf8");
      expect(readFileSync(target, "utf8")).toBe(template);
      expect(template).toMatch(/^package com\.ferryx\.mobile$/m);
      expect(template).toContain(`const val DEEP_LINK_EXTRA = "ferryx_deep_link"`);
      expect(template).toMatch(/@JvmStatic\n\s+fun handleIntent\(intent: Intent\?\)/);
      expect(template).toMatch(/@JvmStatic\n\s+external fun nativeOnTap\(url: String\)/);
      expect(NOTIFICATION_TAP_BRIDGE_PROGUARD).toBe("app/proguard-notification-tap-bridge.pro");
      const keep = readFileSync(path.join(genRoot, NOTIFICATION_TAP_BRIDGE_PROGUARD), "utf8");
      expect(keep).toMatch(/-keep class com\.ferryx\.mobile\.NotificationTapBridge \{\s*public static \*;\s*\}/);
      // The biometric bridge's rule is a separate file and survives next to this one.
      installBiometricBridge(mobileRoot, genRoot);
      installNotificationTapBridge(mobileRoot, genRoot);
      expect(readFileSync(path.join(genRoot, NOTIFICATION_TAP_BRIDGE_PROGUARD), "utf8")).toBe(keep);
      expect(readFileSync(path.join(genRoot, BIOMETRIC_BRIDGE_PROGUARD), "utf8")).toMatch(/BiometricSecretBridge/);
    } finally {
      rmSync(genRoot, { recursive: true, force: true });
    }
  });

  test("a notification tap bridge template without the JNI entry point fails loudly", () => {
    const mobileRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-template-"));
    try {
      mkdirSync(path.join(mobileRoot, path.dirname(NOTIFICATION_TAP_BRIDGE_TEMPLATE)), { recursive: true });
      writeFileSync(path.join(mobileRoot, NOTIFICATION_TAP_BRIDGE_TEMPLATE), "package com.ferryx.mobile\nobject NotificationTapBridge\n");
      expect(() => installNotificationTapBridge(mobileRoot, mobileRoot)).toThrow(/NotificationTapBridge template/);
    } finally {
      rmSync(mobileRoot, { recursive: true, force: true });
    }
  });

  test("MainActivity reports the sliding keyboard to the function the page defines", () => {
    const page = readFileSync(new URL("../../ui/src/lib/softKeyboard.ts", import.meta.url), "utf8");
    const called = MAIN_ACTIVITY.match(/window\.(\w+)&&window\.\1\(\$height,\$opening\)/)?.[1];
    expect(called).toBeDefined();
    expect(page).toContain(`window.${called} = (`);
  });

  test("MainActivity registers the transcript export save dialog before the activity starts", () => {
    const created = MAIN_ACTIVITY.indexOf("super.onCreate(savedInstanceState)");
    const attached = MAIN_ACTIVITY.indexOf("TranscriptExportBridge.attach(this)");
    const onCreateEnd = MAIN_ACTIVITY.indexOf("override fun onNewIntent");
    expect(attached).toBeGreaterThan(created);
    expect(attached).toBeLessThan(onCreateEnd);
    expect(MAIN_ACTIVITY.split("TranscriptExportBridge.attach(this)")).toHaveLength(2);
  });

  test("the transcript export bridge and its R8 keep rule are copied beside MainActivity", () => {
    const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
    const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-gen-"));
    try {
      const target = installTranscriptExportBridge(mobileRoot, genRoot);
      expect(target).toBe(path.join(genRoot, TRANSCRIPT_EXPORT_BRIDGE_TARGET));
      expect(path.dirname(TRANSCRIPT_EXPORT_BRIDGE_TARGET)).toBe("app/src/main/java/com/ferryx/mobile");
      const template = readFileSync(path.join(mobileRoot, TRANSCRIPT_EXPORT_BRIDGE_TEMPLATE), "utf8");
      expect(readFileSync(target, "utf8")).toBe(template);
      expect(template).toMatch(/^package com\.ferryx\.mobile$/m);
      expect(template).toContain(`const val MIME_TYPE = "text/plain"`);
      expect(template).toContain("ActivityResultContracts.CreateDocument(MIME_TYPE)");
      expect(template).toMatch(/@JvmStatic\n\s+fun saveText\(context: Context, fileName: String, text: String\): Boolean/);
      expect(TRANSCRIPT_EXPORT_BRIDGE_PROGUARD).toBe("app/proguard-transcript-export-bridge.pro");
      const keep = readFileSync(path.join(genRoot, TRANSCRIPT_EXPORT_BRIDGE_PROGUARD), "utf8");
      expect(keep).toMatch(/-keep class com\.ferryx\.mobile\.TranscriptExportBridge \{\s*public static \*;\s*\}/);
      installBiometricBridge(mobileRoot, genRoot);
      installNotificationTapBridge(mobileRoot, genRoot);
      installTranscriptExportBridge(mobileRoot, genRoot);
      expect(readFileSync(path.join(genRoot, TRANSCRIPT_EXPORT_BRIDGE_PROGUARD), "utf8")).toBe(keep);
      expect(readFileSync(path.join(genRoot, NOTIFICATION_TAP_BRIDGE_PROGUARD), "utf8")).toMatch(/NotificationTapBridge/);
      expect(readFileSync(path.join(genRoot, BIOMETRIC_BRIDGE_PROGUARD), "utf8")).toMatch(/BiometricSecretBridge/);
    } finally {
      rmSync(genRoot, { recursive: true, force: true });
    }
  });

  test("a transcript export bridge template without the JNI save entry point fails loudly", () => {
    const mobileRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-template-"));
    try {
      mkdirSync(path.join(mobileRoot, path.dirname(TRANSCRIPT_EXPORT_BRIDGE_TEMPLATE)), { recursive: true });
      writeFileSync(
        path.join(mobileRoot, TRANSCRIPT_EXPORT_BRIDGE_TEMPLATE),
        "package com.ferryx.mobile\nobject TranscriptExportBridge {\n  fun attach(activity: ComponentActivity) {}\n}\n",
      );
      expect(() => installTranscriptExportBridge(mobileRoot, mobileRoot)).toThrow(/TranscriptExportBridge template/);
    } finally {
      rmSync(mobileRoot, { recursive: true, force: true });
    }
  });

  test("release builds allow cleartext only to 127.0.0.1 while debug keeps the dev server", () => {
    const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
    const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-gen-"));
    try {
      const { release, debug } = installNetworkSecurityConfig(mobileRoot, genRoot);
      expect(release).toBe(path.join(genRoot, NETWORK_SECURITY_TARGET));
      expect(debug).toBe(path.join(genRoot, NETWORK_SECURITY_DEBUG_TARGET));
      const template = readFileSync(path.join(mobileRoot, NETWORK_SECURITY_TEMPLATE), "utf8");
      const shipped = readFileSync(release, "utf8");
      expect(shipped).toBe(template);
      expect(shipped).toMatch(/<base-config cleartextTrafficPermitted="false">\s*<trust-anchors>\s*<certificates src="system" \/>\s*<certificates src="user" \/>/);
      expect(shipped).toMatch(/<domain-config cleartextTrafficPermitted="true">\s*<domain includeSubdomains="false">127\.0\.0\.1<\/domain>\s*<\/domain-config>/);
      expect([...shipped.matchAll(/cleartextTrafficPermitted="true"/g)]).toHaveLength(1);
      const developed = readFileSync(debug, "utf8");
      expect(developed).toMatch(/<base-config cleartextTrafficPermitted="true">\s*<trust-anchors>/);
      // Tokens go to these hosts, so a user-installed CA must not be able to read the traffic.
      for (const policy of [shipped, developed]) {
        const pinned = policy.match(/<domain-config cleartextTrafficPermitted="false">[\s\S]*?<\/domain-config>/)[0];
        for (const host of ["ferryx.dev", "accounts.google.com", "googleapis.com", "graph.microsoft.com", "login.microsoftonline.com"]) {
          expect(pinned).toContain(`<domain includeSubdomains="true">${host}</domain>`);
        }
        expect([...pinned.matchAll(/<certificates src="(\w+)"/g)].map(match => match[1])).toEqual(["system"]);
      }
    } finally {
      rmSync(genRoot, { recursive: true, force: true });
    }
  });

  test("a network policy template that allows more than loopback or a user CA for a listed host fails loudly", () => {
    const mobileRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-template-"));
    try {
      mkdirSync(path.join(mobileRoot, path.dirname(NETWORK_SECURITY_TEMPLATE)), { recursive: true });
      const base = `<base-config cleartextTrafficPermitted="false"><trust-anchors><certificates src="system" /><certificates src="user" /></trust-anchors></base-config>`;
      const loopback = `<domain-config cleartextTrafficPermitted="true"><domain>127.0.0.1</domain></domain-config>`;
      const listed = anchors => `<domain-config cleartextTrafficPermitted="false"><domain>example.com</domain><trust-anchors>${anchors}</trust-anchors></domain-config>`;
      const install = body => {
        writeFileSync(path.join(mobileRoot, NETWORK_SECURITY_TEMPLATE), `<network-security-config>${base}${body}</network-security-config>`);
        return () => installNetworkSecurityConfig(mobileRoot, mobileRoot);
      };
      expect(install(`${loopback}${listed('<certificates src="system" />')}`)).not.toThrow();
      expect(install(loopback.replace("</domain>", "</domain><domain>example.com</domain>"))).toThrow(/loopback-only/);
      expect(install(`${loopback}${listed('<certificates src="system" /><certificates src="user" />')}`)).toThrow(/loopback-only/);
    } finally {
      rmSync(mobileRoot, { recursive: true, force: true });
    }
  });

  test("the manifest points the application at the network policy exactly once", () => {
    const manifest = `<?xml version="1.0" encoding="utf-8"?>\n<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n    <application\n        android:icon="@mipmap/ic_launcher"\n        android:usesCleartextTraffic="\${usesCleartextTraffic}">\n    </application>\n</manifest>\n`;
    const once = patchManifestNetworkSecurity(manifest);
    expect(once).toContain(`<application\n        ${NETWORK_SECURITY_ATTRIBUTE}\n        android:icon=`);
    expect(patchManifestNetworkSecurity(once)).toBe(once);
    expect(() => patchManifestNetworkSecurity("<manifest></manifest>")).toThrow(/application element/);
  });

  test("the FCM service and its manifest entries ship only with google-services.json", () => {
    const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
    const manifest = `<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n    <application>\n    </application>\n</manifest>\n`;
    for (const fcm of [false, true]) {
      const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-gen-"));
      try {
        const installed = installAndroidExtensions(mobileRoot, genRoot, { fcm });
        expect(installed.includes(path.join(genRoot, FCM_EXTENSION_FILE.target))).toBe(fcm);
        expect(installed).toContain(path.join(genRoot, "app/src/main/java/com/ferryx/mobile/ShareReceiveActivity.kt"));
        const sources = installed.map(file => readFileSync(file, "utf8")).join("\n");
        expect(sources.includes("com.google.firebase")).toBe(fcm);
        const out = patchManifestExtensions(manifest, { fcm });
        expect(out.includes("firebase")).toBe(fcm);
        expect(out.includes('android:name=".FerryxMessagingService"')).toBe(fcm);
        expect(out).toContain('android:name=".ShareReceiveActivity"');
        expect(out).toContain('<action android:name="android.intent.action.SENDTO"/>');
        expect(out.match(/<data android:scheme="mailto"\/>/g)).toHaveLength(2);
        expect(patchManifestExtensions(out, { fcm })).toBe(out);
      } finally {
        rmSync(genRoot, { recursive: true, force: true });
      }
    }
  });
});

describe("mail sign-in", () => {
  const mobileRoot = fileURLToPath(new URL("..", import.meta.url));

  test("android installs the bridge, its dependencies and one redirect activity", () => {
    const gen = mkdtempSync(path.join(tmpdir(), "ferryx-mail-auth-"));
    try {
      installMailAuthBridge(mobileRoot, gen);
      expect(readFileSync(path.join(gen, MAIL_AUTH_BRIDGE_PROGUARD), "utf8"))
        .toContain("-keep class com.ferryx.mobile.MailAuthBridge");
      expect(MAIN_ACTIVITY).toContain("MailAuthBridge.attach(this)");
      const manifest = `<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n    <application>\n    </application>\n</manifest>\n`;
      const out = patchManifestExtensions(manifest, { fcm: false });
      expect(out.match(/android:scheme="msauth" android:host="com\.ferryx\.mobile"/g)).toHaveLength(1);
      expect(patchManifestExtensions(out, { fcm: false })).toBe(out);
    } finally {
      rmSync(gen, { recursive: true, force: true });
    }
  });
});

describe("phone mail store backup exclusion", () => {
  const mobileRoot = fileURLToPath(new URL("..", import.meta.url));

  test("android installs the mail keystore bridge that keeps mail in no-backup storage", () => {
    const gen = mkdtempSync(path.join(tmpdir(), "ferryx-mail-bridge-"));
    try {
      installMailKeystoreBridge(mobileRoot, gen);
      expect(readFileSync(path.join(gen, MAIL_KEYSTORE_BRIDGE_TARGET), "utf8"))
        .toContain("fun dataDir(context: Context): String = context.noBackupFilesDir.absolutePath");
      expect(readFileSync(path.join(gen, MAIL_KEYSTORE_BRIDGE_PROGUARD), "utf8"))
        .toContain("-keep class com.ferryx.mobile.MailKeystoreBridge");
    } finally {
      rmSync(gen, { recursive: true, force: true });
    }
  });

  test("a bridge that moves mail into backed-up storage fails loudly", () => {
    const root = mkdtempSync(path.join(tmpdir(), "ferryx-mail-drift-"));
    try {
      const template = path.join(root, MAIL_KEYSTORE_BRIDGE_TEMPLATE);
      mkdirSync(path.dirname(template), { recursive: true });
      const source = readFileSync(path.join(mobileRoot, MAIL_KEYSTORE_BRIDGE_TEMPLATE), "utf8");
      writeFileSync(template, source.replace("context.noBackupFilesDir.absolutePath", "context.filesDir.absolutePath"));
      expect(() => installMailKeystoreBridge(root, path.join(root, "gen"))).toThrow(/MailKeystoreBridge/);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("android installs the mail attachment bridge and keeps its JNI methods", () => {
    const gen = mkdtempSync(path.join(tmpdir(), "ferryx-mail-attachment-"));
    try {
      installMailAttachmentBridge(mobileRoot, gen);
      expect(existsSync(path.join(gen, MAIL_ATTACHMENT_BRIDGE_TARGET))).toBe(true);
      expect(readFileSync(path.join(gen, MAIL_ATTACHMENT_BRIDGE_PROGUARD), "utf8"))
        .toContain("-keep class com.ferryx.mobile.MailAttachmentBridge");
    } finally {
      rmSync(gen, { recursive: true, force: true });
    }
  });

  test("ios marks the mail directory as excluded from iCloud backup", () => {
    const source = readFileSync(path.join(mobileRoot, "../crates/ferryx-mobile-ffi/src/mail/keystore/ios.rs"), "utf8");
    expect(source).toMatch(/setResourceValue_forKey_error\(Some\(&excluded\), NSURLIsExcludedFromBackupKey\)/);
  });
});

describe("ios patches", () => {
  const yml = fixture("project.yml");

  test("project spec preserves iPhone+iPad device family (1,2) and declares export compliance", () => {
    const out = patchProjectYml(yml, undefined);
    expect(out).toMatch(/settings:\n      base:\n        TARGETED_DEVICE_FAMILY: "1,2"\n/);
    expect(out).toContain("        ITSAppUsesNonExemptEncryption: false\n");
    // The call surface records audio; without the purpose string iOS kills the app on first record.
    expect(out).toContain("        NSMicrophoneUsageDescription: Talk to the supervisor by voice.\n");
    expect(out).toContain("        NSCameraUsageDescription: Scan the recovery code of mail sync.\n");
    expect(out).not.toContain("DEVELOPMENT_TEAM: undefined");
  });

  test("tauri.conf.json sets minimumSystemVersion >= 15.0 for Xcode 27 SDK compatibility", () => {
    const conf = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
    expect(Number.parseFloat(conf.bundle.iOS.minimumSystemVersion)).toBeGreaterThanOrEqual(15);
  });

  test("the webview may frame only loopback http and still connects only over https/wss", () => {
    const conf = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
    const directives = Object.fromEntries(
      conf.app.security.csp.split(";").map(part => part.trim().split(/\s+/)).map(([name, ...values]) => [name, values]),
    );
    expect(directives["frame-src"]).toEqual(["http://127.0.0.1:*"]);
    // ferryx-mail: serves the per-launch mail token (src-tauri/src/mail/gate.rs).
    expect(directives["connect-src"]).toEqual(["'self'", "https:", "wss:", "ferryx-mail:", "http://ferryx-mail.localhost"]);
  });

  const localNetworkingTemplate = readFileSync(new URL("../ios-templates/Info-local-networking.plist", import.meta.url), "utf8");
  const basePlist = `<?xml version="1.0"?>\n<plist version="1.0">\n<dict>\n\t<key>CFBundleName</key>\n\t<string>Ferryx</string>\n</dict>\n</plist>\n`;

  test("the committed local-networking template grants loopback only", () => {
    expect(localNetworkingTemplate).toMatch(/<key>NSAppTransportSecurity<\/key>\s*<dict>\s*<key>NSAllowsLocalNetworking<\/key>\s*<true\/>\s*<\/dict>/);
    expect(localNetworkingTemplate).not.toContain("NSAllowsArbitraryLoads");
  });

  test("Info.plist gains NSAllowsLocalNetworking once, merged into any existing ATS dict", () => {
    const once = patchLocalNetworkingInfoPlist(basePlist, localNetworkingTemplate);
    expect(once).toMatch(/<key>NSAppTransportSecurity<\/key>\n\t<dict>\n\t\t<key>NSAllowsLocalNetworking<\/key>\n\t\t<true\/>\n\t<\/dict>\n<\/dict>/);
    expect(once).toContain("<key>CFBundleName</key>");
    expect(patchLocalNetworkingInfoPlist(once, localNetworkingTemplate)).toBe(once);

    const existing = basePlist.replace("</dict>\n</plist>", "\t<key>NSAppTransportSecurity</key>\n\t<dict>\n\t\t<key>NSAllowsLocalNetworking</key>\n\t\t<false/>\n\t</dict>\n</dict>\n</plist>");
    const flipped = patchLocalNetworkingInfoPlist(existing, localNetworkingTemplate);
    expect(flipped).toMatch(/<key>NSAllowsLocalNetworking<\/key>\n\t\t<true\/>/);
    expect(flipped.match(/NSAppTransportSecurity/g)).toHaveLength(1);

    const other = basePlist.replace("</dict>\n</plist>", "\t<key>NSAppTransportSecurity</key>\n\t<dict>\n\t\t<key>NSAllowsArbitraryLoadsInWebContent</key>\n\t\t<false/>\n\t</dict>\n</dict>\n</plist>");
    const merged = patchLocalNetworkingInfoPlist(other, localNetworkingTemplate);
    expect(merged.match(/NSAppTransportSecurity/g)).toHaveLength(1);
    expect(merged).toMatch(/<key>NSAllowsLocalNetworking<\/key>\n\t\t<true\/>\n\t\t<key>NSAllowsArbitraryLoadsInWebContent<\/key>/);

    const selfClosing = basePlist.replace("</dict>\n</plist>", "\t<key>NSAppTransportSecurity</key>\n\t<dict/>\n</dict>\n</plist>");
    expect(patchLocalNetworkingInfoPlist(selfClosing, localNetworkingTemplate)).not.toContain("<dict/>");
  });

  test("a local-networking template that widens ATS fails loudly", () => {
    const widened = localNetworkingTemplate.replace("<key>NSAllowsLocalNetworking</key>", "<key>NSAllowsArbitraryLoads</key>");
    expect(() => patchLocalNetworkingInfoPlist(basePlist, widened)).toThrow(/Info-local-networking\.plist template/);
    expect(() => patchLocalNetworkingInfoPlist("not a plist", localNetworkingTemplate)).toThrow(/local networking/);
  });

  test("development team comes from the provided env value", () => {
    expect(patchProjectYml(yml, "ABCDE12345")).toContain("        DEVELOPMENT_TEAM: ABCDE12345\n");
  });

  test("privacy manifest is bundled as a resource", () => {
    expect(patchProjectYml(yml, undefined)).toContain("      - path: PrivacyInfo.xcprivacy\n        buildPhase: resources\n");
  });

  // A project generated before the team was known still carries the old signing settings, so
  // re-running init must add the team rather than skip. Measured: xcodebuild refused the build with
  // "Signing for ferryx-mobile_iOS requires a development team".
  test("patching a second time adds a team the first run did not have, without duplicating lines", () => {
    const first = patchProjectYml(yml, undefined);
    const second = patchProjectYml(first, "ABCDE12345");
    expect(second).toContain("        DEVELOPMENT_TEAM: ABCDE12345\n");
    expect(second.match(/TARGETED_DEVICE_FAMILY/g)).toHaveLength(1);
    expect(second.match(/ITSAppUsesNonExemptEncryption/g)).toHaveLength(1);
    expect(second.match(/NSMicrophoneUsageDescription/g)).toHaveLength(1);
    // The fixture is a raw handlebars template and keeps its own `{{apple.development-team}}`
    // line, so count concrete team ids rather than every DEVELOPMENT_TEAM mention.
    expect(second.match(/DEVELOPMENT_TEAM: [A-Z0-9]{10}\b/g)).toHaveLength(1);
    expect(second.match(/PrivacyInfo\.xcprivacy/g)).toHaveLength(1);
  });

  test("changing the team rewrites it instead of stacking a second value", () => {
    const a = patchProjectYml(yml, "AAAAAAAAAA");
    const b = patchProjectYml(a, "BBBBBBBBBB");
    expect(b).toContain("        DEVELOPMENT_TEAM: BBBBBBBBBB\n");
    expect(b).not.toContain("AAAAAAAAAA");
    // The fixture is a raw handlebars template, so its own unresolved
    // `{{apple.development-team}}` line is still there; count only concrete team ids.
    expect(b.match(/DEVELOPMENT_TEAM: [A-Z0-9]{10}\b/g)).toHaveLength(1);
  });

  test("Info.plist gains ITSAppUsesNonExemptEncryption=false, or flips an existing true", () => {
    const plist = `<?xml version="1.0"?>\n<plist version="1.0">\n<dict>\n\t<key>CFBundleName</key>\n\t<string>Ferryx</string>\n</dict>\n</plist>\n`;
    const patched = patchInfoPlist(plist);
    expect(patched).toMatch(/<key>ITSAppUsesNonExemptEncryption<\/key>\n\t<false\/>/);
    expect(patched).toMatch(/<key>NSSupportsLiveActivities<\/key>\n\t<true\/>/);
    expect(patched).toMatch(/<key>UIBackgroundModes<\/key>\n\t<array>\n\t\t<string>remote-notification<\/string>\n\t\t<string>fetch<\/string>\n\t\t<string>audio<\/string>\n\t<\/array>/);
    expect(patched).toMatch(/<key>BGTaskSchedulerPermittedIdentifiers<\/key>\n\t<array>\n\t\t<string>com\.ferryx\.mobile\.refresh<\/string>\n\t<\/array>/);
    expect(patched).toContain("<string>ferryx</string>");
    expect(patched).toMatch(
      new RegExp(`<key>${INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY}</key>\\n\\t<string>\\$\\(AppIdentifierPrefix\\)</string>`),
    );
    expect(patched).toContain("<string>mailto</string>");
    expect(patchInfoPlist(patched)).toBe(patched);
    const existing = plist.replace("</dict>", "\t<key>ITSAppUsesNonExemptEncryption</key>\n\t<true/>\n</dict>");
    expect(patchInfoPlist(existing)).toMatch(/<key>ITSAppUsesNonExemptEncryption<\/key>\n\t<false\/>/);
  });

  test("Info.plist merges remote-notification and audio into existing UIBackgroundModes idempotently", () => {
    const withAudio = basePlist.replace(
      "</dict>\n</plist>",
      "\t<key>UIBackgroundModes</key>\n\t<array>\n\t\t<string>audio</string>\n\t</array>\n</dict>\n</plist>",
    );
    const merged = patchInfoPlist(withAudio);
    expect(merged).toMatch(
      /<key>UIBackgroundModes<\/key>\n\t<array>\n\t\t<string>audio<\/string>\n\t\t<string>remote-notification<\/string>\n\t\t<string>fetch<\/string>\n\t<\/array>/,
    );
    expect(merged.match(/<key>UIBackgroundModes<\/key>/g)).toHaveLength(1);
    expect(merged.match(/<string>remote-notification<\/string>/g)).toHaveLength(1);
    expect(merged.match(/<string>audio<\/string>/g)).toHaveLength(1);
    expect(patchInfoPlist(merged)).toBe(merged);

    const alreadyPresent = basePlist.replace(
      "</dict>\n</plist>",
      "\t<key>UIBackgroundModes</key>\n\t<array>\n\t\t<string>remote-notification</string>\n\t\t<string>fetch</string>\n\t</array>\n</dict>\n</plist>",
    );
    const preserved = patchInfoPlist(alreadyPresent);
    expect(preserved).toContain("<string>fetch</string>");
    expect(preserved.match(/<string>remote-notification<\/string>/g)).toHaveLength(1);
    expect(preserved.match(/<string>audio<\/string>/g)).toHaveLength(1);
    expect(patchInfoPlist(preserved)).toBe(preserved);

    const selfClosing = basePlist.replace(
      "</dict>\n</plist>",
      "\t<key>UIBackgroundModes</key>\n\t<array/>\n</dict>\n</plist>",
    );
    const expanded = patchInfoPlist(selfClosing);
    expect(expanded).not.toContain("<array/>");
    expect(expanded).toMatch(/<key>UIBackgroundModes<\/key>\n\t<array>\n\t\t<string>remote-notification<\/string>\n\t\t<string>fetch<\/string>\n\t\t<string>audio<\/string>\n\t<\/array>/);
    expect(patchInfoPlist(expanded)).toBe(expanded);

    const malformed = basePlist.replace(
      "</dict>\n</plist>",
      "\t<key>UIBackgroundModes</key>\n\t<string>audio</string>\n</dict>\n</plist>",
    );
    expect(() => patchInfoPlist(malformed)).toThrow(/UIBackgroundModes array/);
  });

  test("launch screen uses #0a0a0a instead of the system background", () => {
    const out = patchLaunchScreen(fixture("LaunchScreen.storyboard"));
    expect(out).toContain(`<color key="backgroundColor" red="0.0392" green="0.0392" blue="0.0392" alpha="1"`);
    expect(out).not.toContain(`<color key="backgroundColor" systemColor="systemBackgroundColor"/>`);
  });

  test("committed privacy manifest declares no tracking and linked email for app functionality", () => {
    const manifest = readFileSync(new URL("../ios-templates/PrivacyInfo.xcprivacy", import.meta.url), "utf8");
    expect(manifest).toMatch(/<key>NSPrivacyTracking<\/key>\s*<false\/>/);
    expect(manifest).toMatch(/NSPrivacyCollectedDataTypeEmailAddress<\/string>\s*<key>NSPrivacyCollectedDataTypeLinked<\/key>\s*<true\/>/);
    expect(manifest).toContain("NSPrivacyCollectedDataTypePurposeAppFunctionality");
    expect(manifest).toMatch(/NSPrivacyAccessedAPICategoryUserDefaults<\/string>\s*<key>NSPrivacyAccessedAPITypeReasons<\/key>\s*<array>\s*<string>CA92\.1<\/string>/);
  });

  // `gen/apple` is gitignored, so a regenerated project is the normal case: without this patch
  // the entitlements file comes back without `aps-environment` and APNs registration fails.
  test("entitlements gain aps-environment so APNs can issue a device token", () => {
    const empty = `<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict>\n</dict>\n</plist>\n`;
    expect(patchEntitlements(empty)).toMatch(/<key>aps-environment<\/key>\n\t<string>development<\/string>/);
  });

  test("entitlements patch rewrites an existing production value to development", () => {
    const signed = `<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict>\n\t<key>aps-environment</key>\n\t<string>production</string>\n</dict>\n</plist>\n`;
    expect(patchEntitlements(signed)).toMatch(/<string>development<\/string>/);
    expect(patchEntitlements(signed)).not.toMatch(/<string>production<\/string>/);
  });

  test("entitlements patch is idempotent", () => {
    const once = patchEntitlements(`<plist version="1.0">\n<dict>\n</dict>\n</plist>\n`);
    expect(patchEntitlements(once)).toBe(once);
  });

  test("entitlements patch fails loudly when the template drifts", () => {
    expect(() => patchEntitlements("not a plist")).toThrow(/entitlements root dict/);
  });

  // Measured on a fresh `tauri ios init` (tauri-cli 2.11.x, macOS 27.2): the generated
  // entitlements file is 0 bytes, which the root-dict anchor above cannot match. Treat an empty
  // file as a template and emit a whole plist, or the init dies before building.
  test("entitlements patch fills an empty file with a complete plist", () => {
    for (const blank of ["", "   \n\t\n"]) {
      const patched = patchEntitlements(blank);
      expect(patched).toContain("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
      expect(patched).toContain("<!DOCTYPE plist");
      expect(patched).toMatch(/<key>aps-environment<\/key>\n\t<string>development<\/string>/);
      expect(patched.trimEnd().endsWith("</plist>")).toBe(true);
    }
  });

  test("an empty entitlements file patches idempotently", () => {
    const once = patchEntitlements("");
    expect(patchEntitlements(once)).toBe(once);
  });

  // Measured on the actual `tauri ios init` output: the template ships the root dict
  // self-closing (a bare dict with a single slash), which a `<dict>\s*` anchor never matches.
  test("entitlements patch fills a self-closing root dict", () => {
    const tauri =
      '<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0">\n<dict/>\n</plist>\n';
    const patched = patchEntitlements(tauri);
    expect(patched).not.toContain("<dict/>");
    expect(patched).toMatch(/<dict>\n\t<key>aps-environment<\/key>\n\t<string>development<\/string>\n/);
    expect(patched).toContain("<string>group.com.ferryx.mobile</string>");
    expect(patched).toContain(`<string>${KEYCHAIN_ACCESS_GROUP}</string>`);
    expect(patched).toContain(`<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>`);
    expect(patched.indexOf(`<string>${KEYCHAIN_ACCESS_GROUP}</string>`)).toBeLessThan(
      patched.indexOf(`<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>`),
    );
    expect(patchEntitlements(patched)).toBe(patched);
  });

  test("entitlements merges dedicated push-seal keychain group after the private default group", () => {
    const existing = `<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict>\n\t<key>aps-environment</key>\n\t<string>development</string>\n\t<key>com.apple.security.application-groups</key>\n\t<array>\n\t\t<string>group.com.ferryx.mobile</string>\n\t</array>\n\t<key>keychain-access-groups</key>\n\t<array>\n\t\t<string>${KEYCHAIN_ACCESS_GROUP}</string>\n\t</array>\n</dict>\n</plist>\n`;
    const merged = patchEntitlements(existing);
    expect(merged.match(/<key>keychain-access-groups<\/key>/g)).toHaveLength(1);
    expect(merged).toMatch(
      /<key>keychain-access-groups<\/key>\n\t<array>\n\t\t<string>\$\(AppIdentifierPrefix\)com\.ferryx\.mobile<\/string>\n\t\t<string>\$\(AppIdentifierPrefix\)com\.ferryx\.mobile\.push-seal<\/string>\n\t<\/array>/,
    );
    expect(patchEntitlements(merged)).toBe(merged);
  });

  test("FerryxNotify extension entitlements isolate push-seal keychain group and Info.plist exports AppIdentifierPrefix", () => {
    const notifyEnt = readFileSync(
      new URL("../ios-templates/extensions/notify/FerryxNotify.entitlements", import.meta.url),
      "utf8",
    );
    expect(notifyEnt).toContain(`<string>${PUSH_SEAL_KEYCHAIN_ACCESS_GROUP}</string>`);
    expect(notifyEnt).not.toContain(`<string>${KEYCHAIN_ACCESS_GROUP}</string>`);

    const notifyPlist = readFileSync(
      new URL("../ios-templates/extensions/notify/Info.plist", import.meta.url),
      "utf8",
    );
    expect(notifyPlist).toMatch(
      new RegExp(`<key>${INFO_PLIST_APP_IDENTIFIER_PREFIX_KEY}</key>\\s*<string>\\$\\(AppIdentifierPrefix\\)</string>`),
    );
  });

  test("extension targets inherit team, version settings, and setting group app idempotently", () => {
    const concreteYml = yml
      .replace("{{apple.bundle-version-short}}", "2.1.0")
      .replace("{{apple.bundle-version}}", "42");
    const withTeam = patchExtensionsProjectYml(patchProjectYml(concreteYml, "TEAM123456"));
    expect(patchExtensionsProjectYml(patchProjectYml(withTeam, "TEAM123456"))).toBe(withTeam);

    for (const ext of IOS_EXTENSION_TARGETS) {
      const targetStart = withTeam.indexOf(`  ${ext.name}:\n`);
      expect(targetStart).toBeGreaterThan(0);
      const block = withTeam.slice(targetStart, targetStart + 600);
      expect(block).toContain(`        PRODUCT_NAME: ${ext.name}\n`);
      expect(block).toContain(`        PRODUCT_BUNDLE_IDENTIFIER: ${ext.bundleId}\n`);
      expect(block).toContain("        DEVELOPMENT_TEAM: TEAM123456\n");
      expect(block).toContain('        MARKETING_VERSION: "2.1.0"\n');
      expect(block).toContain('        CURRENT_PROJECT_VERSION: "42"\n');
      expect(block).toContain("        SKIP_INSTALL: true\n");
      expect(block).toContain("      groups: [app]\n");
    }

    // Changing team rewrites all extension targets without duplicating them.
    const switched = patchExtensionsProjectYml(patchProjectYml(withTeam, "BBBBBBBBBB"));
    expect(switched).not.toContain("TEAM123456");
    expect(switched.match(/DEVELOPMENT_TEAM: BBBBBBBBBB\n/g)).toHaveLength(1 + IOS_EXTENSION_TARGETS.length);

    // Without a team, extensions omit DEVELOPMENT_TEAM cleanly.
    const noTeam = patchExtensionsProjectYml(patchProjectYml(concreteYml, undefined));
    expect(noTeam).not.toContain("DEVELOPMENT_TEAM: undefined");
    expect(noTeam).toContain('        MARKETING_VERSION: "2.1.0"\n');
    expect(noTeam).toContain("      groups: [app]\n");
  });
});

// The CarPlay surface is opt-in (FERRYX_CARPLAY=1) because the entitlement is managed: these
// transforms must be complete and idempotent, or a granted build still ships without a car scene.
describe("carplay patches", () => {
  test("project spec compiles the scene directory and links CarPlay", () => {
    const once = patchCarPlayFrameworks(patchCarPlayProjectYml(fixture("project.yml")));
    expect(once).toMatch(/\n      - path: CarPlay\n/);
    expect(once).toMatch(/\n      - sdk: CarPlay\.framework\n/);
    expect(patchCarPlayFrameworks(patchCarPlayProjectYml(once))).toBe(once);
  });

  test("info plist declares the CarPlay scene with the module-qualified delegate", () => {
    const plist = '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict>\n\t<key>CFBundleName</key>\n\t<string>Ferryx</string>\n</dict>\n</plist>\n';
    const once = patchCarPlayInfoPlist(plist);
    expect(once).toContain("CPTemplateApplicationSceneSessionRoleApplication");
    expect(once).toContain("$(PRODUCT_MODULE_NAME).FerryxCarPlaySceneDelegate");
    // The scene asks for speech recognition; without the purpose string iOS kills the app.
    expect(once).toContain("<key>NSSpeechRecognitionUsageDescription</key>");
    expect(patchCarPlayInfoPlist(once)).toBe(once);
  });

  test("entitlements gain the voice grant beside the push grant", () => {
    const once = patchCarPlayEntitlements(patchEntitlements(""));
    // The push grant keeps its indentation: the insertion must not eat the next line's tab.
    expect(once).toContain("\t<key>aps-environment</key>");
    expect(once).toContain("<key>com.apple.developer.carplay-voice-based-conversation</key>");
    expect(patchCarPlayEntitlements(once)).toBe(once);
  });

  test("a self-closing entitlements root takes the CarPlay grant", () => {
    const once = patchCarPlayEntitlements('<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict/>\n</plist>\n');
    expect(once).not.toContain("<dict/>");
    expect(once).toContain("<key>com.apple.developer.carplay-voice-based-conversation</key>");
    expect(patchCarPlayEntitlements(once)).toBe(once);
  });

  test("template drift fails loudly instead of shipping a half-patched project", () => {
    expect(() => patchCarPlayProjectYml("targets: {}\n")).toThrow(/CarPlay scene delegate/);
    expect(() => patchCarPlayFrameworks("targets: {}\n")).toThrow(/CarPlay/);
    expect(() => patchCarPlayInfoPlist("<plist></plist>")).toThrow(/CarPlay scene manifest/);
    expect(() => patchCarPlayEntitlements("<plist><array></array></plist>")).toThrow(/CarPlay grant/);
  });
});

describe("native build environment", () => {
  const options = { host: "linux", iosMinimum: "15.0", androidApi: 24, ndkVersion: "28.2.13676358", exists: () => true };

  test("android gives vendored OpenSSL the NDK compiler, archiver and ranlib at the minimum API", () => {
    const env = nativeBuildEnv({ NDK_HOME: "/ndk", PATH: "/usr/bin" }, "android", options);
    const bin = path.join("/ndk", "toolchains/llvm/prebuilt/linux-x86_64/bin");
    expect(env.CC_aarch64_linux_android).toBe(path.join(bin, "aarch64-linux-android24-clang"));
    expect(env.AR_aarch64_linux_android).toBe(path.join(bin, "llvm-ar"));
    expect(env.RANLIB_aarch64_linux_android).toBe(path.join(bin, "llvm-ranlib"));
    expect(env.ANDROID_NDK_ROOT).toBe("/ndk");
    expect(env.PATH).toBe(`${bin}${path.delimiter}/usr/bin`);
  });

  test("the pinned NDK under ANDROID_HOME is used when NDK_HOME is unset", () => {
    const env = nativeBuildEnv({ ANDROID_HOME: "/sdk" }, "android", options);
    expect(env.ANDROID_NDK_ROOT).toBe(path.join("/sdk", "ndk", "28.2.13676358"));
  });

  test("ios pins the minimum OS and keeps a caller's value", () => {
    expect(nativeBuildEnv({}, "ios", options).IPHONEOS_DEPLOYMENT_TARGET).toBe("15.0");
    expect(nativeBuildEnv({ IPHONEOS_DEPLOYMENT_TARGET: "17.0" }, "ios", options).IPHONEOS_DEPLOYMENT_TARGET).toBe("17.0");
  });

  test("other subcommands leave the environment alone", () => {
    expect(nativeBuildEnv({ PATH: "/usr/bin" }, "info", options)).toEqual({ PATH: "/usr/bin" });
  });
});

describe("native test list", () => {
  const repo = fileURLToPath(new URL("../..", import.meta.url));

  test("every native test file in the repository is listed with sources that exist", () => {
    const entries = parseNativeTestList(readFileSync(path.join(repo, "mobile/native-test-files.txt"), "utf8"));
    expect(checkListing(entries, discoverNativeTests(repo), file => existsSync(path.join(repo, file)))).toEqual([]);
    expect(entries.length).toBeGreaterThan(0);
  });

  test("unlisted, missing and source-less tests are all reported", () => {
    const entries = parseNativeTestList("a/tests/OneTest.kt a/One.kt\nb/tests/two_test.swift\n");
    const errors = checkListing(entries, ["a/tests/OneTest.kt", "c/tests/ThreeTest.kt"], file => file !== "a/One.kt");
    expect(errors).toEqual([
      "b/tests/two_test.swift lists no source under test",
      "missing file: a/One.kt",
      "native test not listed: c/tests/ThreeTest.kt",
    ]);
  });

  test("a test is compiled together with its sources and run with its arguments", () => {
    const [entry] = parseNativeTestList("t/tests/a_test.swift t/A.swift -- contracts/v.json # note\n");
    expect(compileCommands(entry, "/out")).toEqual([
      ["swiftc", "t/A.swift", "t/tests/a_test.swift", "-o", path.join("/out", "a_test")],
      [path.join("/out", "a_test"), "contracts/v.json"],
    ]);
  });
});

describe("phone push hooks", () => {
  const mobileRoot = fileURLToPath(new URL("..", import.meta.url));

  test("the iOS app links BackgroundTasks and permits the identifier the Rust side registers", () => {
    const linked = patchBackgroundTasksFramework(fixture("project.yml"));
    expect(linked).toContain("      - sdk: BackgroundTasks.framework\n");
    expect(patchBackgroundTasksFramework(linked)).toBe(linked);
    expect(() => patchBackgroundTasksFramework("targets: {}\n")).toThrow(/BackgroundTasks/);
    const rust = readFileSync(path.join(mobileRoot, "../crates/ferryx-mobile-ffi/src/push/mod.rs"), "utf8");
    expect(rust).toContain(`REFRESH_TASK_ID: &str = "${REFRESH_TASK_ID}"`);
  });

  test("android installs the push bridge, its keep rules and the permission", () => {
    const gen = mkdtempSync(path.join(tmpdir(), "ferryx-push-bridge-"));
    try {
      installPushBridge(mobileRoot, gen);
      expect(existsSync(path.join(gen, PUSH_BRIDGE_TARGET))).toBe(true);
      const rules = readFileSync(path.join(gen, PUSH_BRIDGE_PROGUARD), "utf8");
      expect(rules).toContain("-keep class com.ferryx.mobile.PushBridge");
      expect(rules).toContain("-keep class com.ferryx.mobile.FcmTokenSource");
    } finally {
      rmSync(gen, { recursive: true, force: true });
    }
    expect(MAIN_ACTIVITY).toContain("PushBridge.attach(this)");
    const manifest = `<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n    <application>\n    </application>\n</manifest>\n`;
    for (const fcm of [false, true]) {
      expect(patchManifestExtensions(manifest, { fcm })).toContain(`android:name="${POST_NOTIFICATIONS_PERMISSION}"`);
    }
  });

  test("the FCM service forwards token rotation, dropped messages and signals, and keeps agent pushes", () => {
    const service = readFileSync(path.join(mobileRoot, "android-templates/FerryxMessagingService.kt"), "utf8");
    for (const entry of ["override fun onNewToken", "override fun onDeletedMessages", "PushRouting.route(data)", "Route.AGENT -> showAgentPush(data)", "object FcmTokenSource"]) {
      expect(service).toContain(entry);
    }
  });
});

describe("android auto patches", () => {
  test("app gradle adds androidx.car.app dependencies idempotently", () => {
    const once = patchAppGradleAndroidAuto(patchAppGradle(appGradle));
    expect(once).toContain(`implementation("${CAR_APP_DEPENDENCY}")`);
    expect(once).toContain(`implementation("${CAR_APP_PROJECTED_DEPENDENCY}")`);
    expect(patchAppGradleAndroidAuto(once)).toBe(once);
    expect(() => patchAppGradleAndroidAuto("plugins {}\n")).toThrow(/dependencies block/);
  });

  test("AndroidManifest declares CarAppService (MESSAGING), AutoReplyReceiver, and LiveVoiceForegroundService idempotently", () => {
    const baseManifest = `<?xml version="1.0" encoding="utf-8"?>\n<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n    <application\n        android:icon="@mipmap/ic_launcher">\n    </application>\n</manifest>\n`;
    const once = patchManifestAndroidAuto(baseManifest);
    expect(once).toContain(`android.permission.RECORD_AUDIO`);
    expect(once).toContain(`android.permission.FOREGROUND_SERVICE`);
    expect(once).toContain(`android.permission.FOREGROUND_SERVICE_MICROPHONE`);
    expect(once).toContain(`android.permission.MODIFY_AUDIO_SETTINGS`);
    expect(once).toContain(`android:name="com.google.android.gms.car.application"`);
    expect(once).toContain(`android:resource="@xml/automotive_app_desc"`);
    expect(once).toContain(`android:name="androidx.car.app.minCarApiLevel"`);
    expect(once).toContain(`android:value="7"`);
    expect(once).toContain(`android:name=".auto.FerryxCarAppService"`);
    expect(once).toContain(`androidx.car.app.category.MESSAGING`);
    expect(once).toContain(`android:name=".auto.AutoReplyReceiver"`);
    expect(once).toContain(`android:name=".auto.LiveVoiceForegroundService"`);
    expect(once).toContain(`android:foregroundServiceType="microphone"`);
    expect(patchManifestAndroidAuto(once)).toBe(once);
    expect(() => patchManifestAndroidAuto("<broken/>")).toThrow();
  });

  test("installAndroidAuto copies Kotlin sources, automotive_app_desc.xml, and R8 keep rules", () => {
    const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
    const genRoot = mkdtempSync(path.join(tmpdir(), "ferryx-android-auto-"));
    try {
      const installed = installAndroidAuto(mobileRoot, genRoot);
      expect(installed.files.length).toBe(ANDROID_AUTO_FILES.length);
      expect(installed.automotiveAppDesc).toBe(path.join(genRoot, AUTOMOTIVE_APP_DESC_TARGET));
      expect(installed.proguard).toBe(path.join(genRoot, CAR_AUTO_PROGUARD));
      const desc = readFileSync(path.join(genRoot, AUTOMOTIVE_APP_DESC_TARGET), "utf8");
      expect(desc).toContain(`<uses name="notification"`);
      expect(desc).toContain(`<uses name="template"`);
      const keep = readFileSync(path.join(genRoot, CAR_AUTO_PROGUARD), "utf8");
      expect(keep).toContain("com.ferryx.mobile.auto.CarCredentialsStore");
      expect(keep).toContain("com.ferryx.mobile.auto.CarRustBridge");
      expect(keep).toContain("com.ferryx.mobile.auto.FerryxCarAppService");
      expect(keep).toContain("com.ferryx.mobile.auto.AutoReplyReceiver");
      expect(keep).toContain("com.ferryx.mobile.auto.LiveVoiceForegroundService");
    } finally {
      rmSync(genRoot, { recursive: true, force: true });
    }
  });
});
