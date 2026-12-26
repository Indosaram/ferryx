#!/usr/bin/env node
// Deterministic verification gate for iOS and Android patch transforms and native extension invariants.
// Runs ios-patches.mjs and android-patches.mjs twice against synthetic temp fixtures to prove
// idempotency (zero diff on the 2nd run), and validates entitlements, Info.plist, project.yml,
// AndroidManifest.xml, Firebase graceful degradation, and Live Activity AppIntent auth policies.

import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  APP_GROUP_ID,
  IOS_EXTENSION_TARGETS,
  KEYCHAIN_ACCESS_GROUP,
  URL_SCHEME,
  patchEntitlements,
  patchExtensionsProjectYml,
  patchInfoPlist,
  patchLaunchScreen,
  patchProjectYml,
} from "./ios-patches.mjs";

import {
  CAR_APP_DEPENDENCY,
  POST_PROMOTED_NOTIFICATIONS_PERMISSION,
  installAndroidAuto,
  installAndroidExtensions,
  installHapticsBridge,
  patchAgp,
  patchAppGradle,
  patchAppGradleAndroidAuto,
  patchAppGradleFirebaseGuard,
  patchGradleWrapper,
  patchManifestAndroidAuto,
  patchManifestExtensions,
  patchManifestNetworkSecurity,
} from "./android-patches.mjs";

const scriptsDir = fileURLToPath(new URL(".", import.meta.url));
const mobileRoot = path.resolve(scriptsDir, "..");
const fixture = name => readFileSync(path.join(scriptsDir, "fixtures", name), "utf8");

function verifyIos() {
  // 1. project.yml extension targets + idempotency
  const baseYml = fixture("project.yml");
  const yml1 = patchExtensionsProjectYml(patchProjectYml(baseYml, "TEAM123456"));
  const yml2 = patchExtensionsProjectYml(patchProjectYml(yml1, "TEAM123456"));
  assert.equal(yml2, yml1, "iOS project.yml patch must be idempotent on 2nd run");
  for (const ext of IOS_EXTENSION_TARGETS) {
    assert.ok(yml1.includes(`  ${ext.name}:`), `project.yml missing target ${ext.name}`);
    assert.ok(yml1.includes(`PRODUCT_BUNDLE_IDENTIFIER: ${ext.bundleId}`), `project.yml missing bundleId ${ext.bundleId}`);
    assert.ok(yml1.includes(`      - target: ${ext.name}`), `project.yml missing dependency on ${ext.name}`);
  }
  assert.ok(!yml1.includes("CarPlay"), "default iOS patch must NOT enable opt-in CarPlay");

  // 2. Info.plist + idempotency
  const basePlist = `<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0">\n<dict>\n\t<key>CFBundleName</key>\n\t<string>Ferryx</string>\n</dict>\n</plist>\n`;
  const plist1 = patchInfoPlist(basePlist);
  const plist2 = patchInfoPlist(plist1);
  assert.equal(plist2, plist1, "iOS Info.plist patch must be idempotent on 2nd run");
  assert.ok(plist1.includes("<key>ITSAppUsesNonExemptEncryption</key>\n\t<false/>"), "Info.plist export compliance missing");
  assert.ok(plist1.includes("<key>NSSupportsLiveActivities</key>\n\t<true/>"), "Info.plist NSSupportsLiveActivities missing");
  assert.ok(plist1.includes("<string>remote-notification</string>"), "Info.plist remote-notification background mode missing");
  assert.ok(plist1.includes("<string>audio</string>"), "Info.plist audio background mode missing");
  assert.ok(plist1.includes(`<string>${URL_SCHEME}</string>`), "Info.plist ferryx:// URL scheme missing");

  // 3. Entitlements + idempotency
  const ent1 = patchEntitlements("");
  const ent2 = patchEntitlements(ent1);
  assert.equal(ent2, ent1, "iOS entitlements patch must be idempotent on 2nd run");
  assert.ok(ent1.includes("<key>aps-environment</key>"), "entitlements missing aps-environment");
  assert.ok(ent1.includes(`<string>${APP_GROUP_ID}</string>`), "entitlements missing App Group");
  assert.ok(ent1.includes(`<string>${KEYCHAIN_ACCESS_GROUP}</string>`), "entitlements missing Keychain Access Group");

  // 4. LaunchScreen sanity
  const ls1 = patchLaunchScreen(fixture("LaunchScreen.storyboard"));
  const ls2 = patchLaunchScreen(ls1);
  assert.equal(ls2, ls1, "LaunchScreen patch must be idempotent");

  // 5. AnswerIntent.swift auth-vs-deny split assertion
  const answerIntentPath = path.join(mobileRoot, "ios-templates/extensions/activity/AnswerIntent.swift");
  const answerIntent = readFileSync(answerIntentPath, "utf8");
  const allowMatch = answerIntent.match(/struct FerryxAllowIntent[\s\S]*?public static let authenticationPolicy:\s*IntentAuthenticationPolicy\s*=\s*\.requiresAuthentication/);
  const denyMatch = answerIntent.match(/struct FerryxDenyIntent[\s\S]*?public static let authenticationPolicy:\s*IntentAuthenticationPolicy\s*=\s*\.alwaysAllowed/);
  assert.ok(allowMatch, "FerryxAllowIntent must declare authenticationPolicy = .requiresAuthentication");
  assert.ok(denyMatch, "FerryxDenyIntent must declare authenticationPolicy = .alwaysAllowed");

  console.log("verify-patches: iOS OK (idempotent, extensions, entitlements, Info.plist, AnswerIntent auth split)");
}

function verifyAndroid() {
  // 1. Gradle build + Firebase graceful guard + idempotency
  const baseGradle = fixture("app.build.gradle.kts")
    .replace("compileSdk = 36", "compileSdk = 34")
    .replace("targetSdk = 36", "targetSdk = 34");
  const gradle1 = patchAppGradleAndroidAuto(patchAppGradleFirebaseGuard(patchAppGradle(baseGradle)));
  const gradle2 = patchAppGradleAndroidAuto(patchAppGradleFirebaseGuard(gradle1));
  assert.equal(gradle2, gradle1, "app.build.gradle.kts Firebase + Android Auto guard must be idempotent");
  assert.ok(gradle1.includes('if (file("google-services.json").exists())'), "Firebase wiring must be guarded on google-services.json");
  assert.ok(gradle1.includes(CAR_APP_DEPENDENCY), "app.build.gradle.kts missing Android Auto Car App dependency");

  const agp = patchAgp('classpath("com.android.tools.build:gradle:8.11.0")');
  assert.equal(patchAgp(agp), agp, "AGP patch must be idempotent");
  const wrapper = patchGradleWrapper("distributionUrl=https\\://services.gradle.org/distributions/gradle-8.9-bin.zip");
  assert.equal(patchGradleWrapper(wrapper), wrapper, "Gradle wrapper patch must be idempotent");

  // 2. AndroidManifest.xml + idempotency
  const baseManifest = `<?xml version="1.0" encoding="utf-8"?>\n<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n    <application\n        android:icon="@mipmap/ic_launcher">\n    </application>\n</manifest>\n`;
  const m1 = patchManifestAndroidAuto(patchManifestExtensions(patchManifestNetworkSecurity(baseManifest), { fcm: true }));
  const m2 = patchManifestAndroidAuto(patchManifestExtensions(patchManifestNetworkSecurity(m1), { fcm: true }));
  assert.equal(m2, m1, "AndroidManifest.xml patch must be idempotent on 2nd run");
  assert.ok(m1.includes(POST_PROMOTED_NOTIFICATIONS_PERMISSION), "Manifest missing POST_PROMOTED_NOTIFICATIONS");
  assert.ok(m1.includes('android:name=".auto.FerryxCarAppService"'), "Manifest missing FerryxCarAppService");
  assert.ok(m1.includes('android:name=".auto.AutoReplyReceiver"'), "Manifest missing AutoReplyReceiver");
  assert.ok(m1.includes('android:name=".auto.LiveVoiceForegroundService"'), "Manifest missing LiveVoiceForegroundService");
  assert.ok(m1.includes('android:name="firebase_messaging_auto_init_enabled"'), "Manifest missing firebase_messaging_auto_init_enabled");
  assert.ok(m1.includes('android:value="false"'), "firebase_messaging_auto_init_enabled must default to false");
  assert.ok(m1.includes('android:name=".FerryxMessagingService"'), "Manifest missing FerryxMessagingService");
  assert.ok(m1.includes('android:name=".ShareReceiveActivity"'), "Manifest missing ShareReceiveActivity");
  assert.ok(m1.includes('android.intent.action.SEND'), "Manifest missing ACTION_SEND");
  assert.ok(m1.includes('android.intent.action.SEND_MULTIPLE'), "Manifest missing ACTION_SEND_MULTIPLE");
  const noFcm = patchManifestExtensions(patchManifestNetworkSecurity(baseManifest), { fcm: false });
  assert.ok(!noFcm.includes("firebase") && !noFcm.includes(".FerryxMessagingService"), "Manifest without google-services.json must not reference Firebase");

  // 3. Template install smoke test into synthetic temp gen root (including preserved HapticsBridge.kt)
  const tmpGen = mkdtempSync(path.join(tmpdir(), "ferryx-verify-android-"));
  try {
    const hapticsPath = installHapticsBridge(mobileRoot, tmpGen);
    assert.ok(readFileSync(hapticsPath, "utf8").includes("object HapticsBridge"), "HapticsBridge.kt must be preserved");
    const installed = installAndroidExtensions(mobileRoot, tmpGen, { fcm: true });
    assert.equal(installed.length, 5, "expected 5 Android extension Kotlin files installed");
    const autoInstalled = installAndroidAuto(mobileRoot, tmpGen);
    assert.ok(autoInstalled.files.length >= 9, "expected Android Auto Kotlin sources installed");
    assert.ok(readFileSync(autoInstalled.automotiveAppDesc, "utf8").includes('name="template"'), "automotive_app_desc.xml missing template capability");
    assert.ok(readFileSync(autoInstalled.proguard, "utf8").includes("CarRustBridge"), "proguard-car-auto-bridge.pro missing CarRustBridge keep rule");
  } finally {
    rmSync(tmpGen, { recursive: true, force: true });
  }

  console.log("verify-patches: Android OK (idempotent, manifest, firebase_messaging_auto_init_enabled=false, google-services.json guard, HapticsBridge preserved)");
}

verifyIos();
verifyAndroid();
console.log("verify-patches: ALL PASSED");
