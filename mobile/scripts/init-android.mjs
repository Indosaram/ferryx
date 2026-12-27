import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import {
  MAIN_ACTIVITY, NDK_VERSION, GOOGLE_SERVICES_TARGET, installAndroidAuto, installAndroidExtensions, installBiometricBridge, installHapticsBridge, installMailAttachmentBridge, installMailAuthBridge, installMailKeystoreBridge,
  installNetworkSecurityConfig, installNotificationTapBridge, installPushBridge, installRustlsVerifierKeepRule,
  installTranscriptExportBridge, patchAgp, patchAppGradle, patchAppGradleAndroidAuto, patchAppGradleFirebaseGuard, patchAppGradleRustlsVerifier, patchBuildTask, patchColors, patchGoogleServicesClasspath, patchKotlin,
  patchGradleProperties, patchGradleWrapper, patchManifestAndroidAuto, patchManifestExtensions, patchManifestNetworkSecurity, patchTheme,
} from "./android-patches.mjs";
import { installMailNoticeBridge, patchManifestMailNotice } from "./android-mail-notice.mjs";

const mobile = fileURLToPath(new URL("..", import.meta.url));
const cli = path.join(mobile, "../node_modules/@tauri-apps/cli/tauri.js");
const gen = path.join(mobile, "src-tauri/gen/android");
const androidAuto = process.env.FERRYX_ANDROID_AUTO !== "0";

const ndkHome = process.env.NDK_HOME ?? "";
if (!ndkHome.includes(NDK_VERSION)) {
  console.warn(`WARNING: NDK_HOME=${ndkHome || "<unset>"}; release builds need NDK ${NDK_VERSION} for 16 KB page alignment.`);
}

execFileSync(process.execPath, [cli, "android", "init", "--ci"], { cwd: mobile, stdio: "inherit" });

// FCM push needs Firebase config: FERRYX_ANDROID_GOOGLE_SERVICES_JSON names a google-services.json to
// copy in, or one already placed at gen/android/app/ is kept. Without it the FCM service is left out.
const googleServices = path.join(gen, GOOGLE_SERVICES_TARGET);
if (process.env.FERRYX_ANDROID_GOOGLE_SERVICES_JSON) {
  copyFileSync(process.env.FERRYX_ANDROID_GOOGLE_SERVICES_JSON, googleServices);
}
const fcm = existsSync(googleServices);
if (!fcm) {
  console.warn(`WARNING: no ${GOOGLE_SERVICES_TARGET} (set FERRYX_ANDROID_GOOGLE_SERVICES_JSON); FCM push service skipped. Run android:init again after adding the file: a build alone cannot apply it.`);
}

function patch(file, transform) {
  const target = path.join(gen, file);
  writeFileSync(target, transform(readFileSync(target, "utf8")));
}
patch("build.gradle.kts", s => {
  const out = patchKotlin(patchAgp(s));
  return fcm ? patchGoogleServicesClasspath(out) : out;
});
patch("buildSrc/build.gradle.kts", patchAgp);
patch("gradle/wrapper/gradle-wrapper.properties", patchGradleWrapper);
patch("app/build.gradle.kts", s => {
  let out = patchAppGradleFirebaseGuard(patchAppGradle(s));
  if (androidAuto) out = patchAppGradleAndroidAuto(out);
  return patchAppGradleRustlsVerifier(out);
});
installRustlsVerifierKeepRule(gen);
patch("gradle.properties", patchGradleProperties);
patch("app/src/main/res/values/colors.xml", patchColors);
patch("app/src/main/res/values/themes.xml", patchTheme);
if (existsSync(path.join(gen, "app/src/main/res/values-night/themes.xml"))) {
  patch("app/src/main/res/values-night/themes.xml", patchTheme);
}
patch("app/src/main/java/com/ferryx/mobile/MainActivity.kt", () => MAIN_ACTIVITY);
// MainActivity registers this bridge; the Rust biometric store calls it over JNI.
installBiometricBridge(mobile, gen);
// MainActivity forwards launch/resume intents to this bridge; it calls android_notify.rs over JNI.
installNotificationTapBridge(mobile, gen);
// MainActivity registers its permission prompt; FCM and Rust enter the push hooks through it.
installPushBridge(mobile, gen);
// MainActivity registers this bridge's save dialog; the Rust transcript export calls it over JNI.
installTranscriptExportBridge(mobile, gen);
// The Rust mail keystore calls this bridge over JNI; its data directory is excluded from backup.
installMailKeystoreBridge(mobile, gen);
// The Rust mail commands open, save and share attachments through this bridge.
installMailAttachmentBridge(mobile, gen);
// Mail sign-in: the Rust commands reach Google's authorization client and the browser through it.
installMailAuthBridge(mobile, gen);
// Haptic feedback bridge (preserved from Task 7).
installHapticsBridge(mobile, gen);
// Native extensions (FCM E2EE push, Share receive, Android 16 Live Updates).
installAndroidExtensions(mobile, gen, { fcm });
// Android Auto Messaging App + Bluetooth Live Voice Audio (enabled unless FERRYX_ANDROID_AUTO=0).
if (androidAuto) {
  installAndroidAuto(mobile, gen);
}
// Cleartext is allowed only to the loopback preview listener (debug builds also reach the dev server).
installNetworkSecurityConfig(mobile, gen);
// Scheduled mail prompts: an alarm receiver and the bridge the Rust mail notices call.
installMailNoticeBridge(mobile, gen);
patch("app/src/main/AndroidManifest.xml", patchManifestMailNotice);
patch("app/src/main/AndroidManifest.xml", s => {
  let out = patchManifestExtensions(patchManifestNetworkSecurity(s), { fcm });
  if (androidAuto) out = patchManifestAndroidAuto(out);
  return out;
});
patch("buildSrc/src/main/java/com/ferryx/mobile/kotlin/BuildTask.kt", s => patchBuildTask(s, cli));

// Committed launcher icons (mipmaps + adaptive XML + background colour) from `bun scripts/icons.mjs`.
cpSync(path.join(mobile, "src-tauri/icons/android"), path.join(gen, "app/src/main/res"), { recursive: true });
console.log("android project patched: SDK 36, AGP/Gradle pinned, release signing, icons, dark splash, biometric secret bridge, notification tap bridge, transcript export bridge, mail keystore bridge, mail attachment bridge, loopback-only cleartext.");
