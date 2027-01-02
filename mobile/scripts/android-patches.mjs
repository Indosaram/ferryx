// Pure transforms applied to the `tauri android init` output (gen/ is gitignored,
// so every native release setting lives here). Each function maps the generated
// file text to the patched text and throws when an anchor is missing, so a CLI
// template drift fails loudly instead of shipping an unpatched project.
// `installBiometricBridge`, `installNotificationTapBridge` and `installTranscriptExportBridge` copy
// committed Kotlin sources (plus their R8 keep rules) into the generated project;
// `installNetworkSecurityConfig` copies the loopback-only cleartext policy.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

// API 36 needs AGP >= 8.9.1 (AGP 8.11 release notes: "maximum API level ... 36",
// minimum Gradle 8.13). We pin the latest 8.x line known on Google Maven.
export const ANDROID_SDK = 36;
export const AGP_VERSION = "8.13.2";
export const KOTLIN_VERSION = "2.1.21";
export const GRADLE_VERSION = "8.14.3";
// r28+ links native libraries with 16 KB ELF alignment (Play requirement for API 35+).
export const NDK_VERSION = "28.2.13676358";
export const SHELL_BACKGROUND = "#0a0a0a";
// BiometricPrompt for the on-device secret store (android-templates/BiometricSecretBridge.kt).
export const BIOMETRIC_DEPENDENCY = "androidx.biometric:biometric:1.1.0";
export const BIOMETRIC_BRIDGE_TEMPLATE = "android-templates/BiometricSecretBridge.kt";
export const BIOMETRIC_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/BiometricSecretBridge.kt";
// Release builds minify with R8; app/build.gradle.kts feeds every app/**/*.pro to proguardFiles,
// and nothing else keeps the @JvmStatic methods the Rust side only reaches over JNI.
export const BIOMETRIC_BRIDGE_PROGUARD = "app/proguard-biometric-bridge.pro";
export const BIOMETRIC_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.BiometricSecretBridge {
    public static *;
}
`;
// Notification taps (android-templates/NotificationTapBridge.kt): MainActivity hands it every
// launch/resume intent and its JNI-only `nativeOnTap` lands in src-tauri/src/android_notify.rs.
export const NOTIFICATION_TAP_BRIDGE_TEMPLATE = "android-templates/NotificationTapBridge.kt";
export const NOTIFICATION_TAP_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/NotificationTapBridge.kt";
export const NOTIFICATION_TAP_BRIDGE_PROGUARD = "app/proguard-notification-tap-bridge.pro";
export const NOTIFICATION_TAP_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.NotificationTapBridge {
    public static *;
}
`;
// Supervisor transcript export (android-templates/TranscriptExportBridge.kt): the system save dialog
// MainActivity registers; src-tauri/src/share.rs calls its JNI-only `saveText`.
export const TRANSCRIPT_EXPORT_BRIDGE_TEMPLATE = "android-templates/TranscriptExportBridge.kt";
export const TRANSCRIPT_EXPORT_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/TranscriptExportBridge.kt";
export const TRANSCRIPT_EXPORT_BRIDGE_PROGUARD = "app/proguard-transcript-export-bridge.pro";
export const TRANSCRIPT_EXPORT_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.TranscriptExportBridge {
    public static *;
}
`;
// Mail store keys (android-templates/MailKeystoreBridge.kt); src-tauri/src/mail/keystore/android.rs
// calls it over JNI. Its data directory is no-backup storage, which is what keeps the mail database
// out of Android backup and device transfer.
export const MAIL_KEYSTORE_BRIDGE_TEMPLATE = "android-templates/MailKeystoreBridge.kt";
export const MAIL_KEYSTORE_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/MailKeystoreBridge.kt";
export const MAIL_KEYSTORE_BRIDGE_PROGUARD = "app/proguard-mail-keystore-bridge.pro";
export const MAIL_KEYSTORE_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.MailKeystoreBridge {
    public static *;
}
`;
// Mail attachment handoff (android-templates/MailAttachmentBridge.kt);
// src-tauri/src/mail/attachments.rs calls it over JNI.
export const MAIL_ATTACHMENT_BRIDGE_TEMPLATE = "android-templates/MailAttachmentBridge.kt";
export const MAIL_ATTACHMENT_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/MailAttachmentBridge.kt";
export const MAIL_ATTACHMENT_BRIDGE_PROGUARD = "app/proguard-mail-attachment-bridge.pro";
export const MAIL_ATTACHMENT_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.MailAttachmentBridge {
    public static *;
}
`;
// Mail sign-in (android-templates/MailAuthBridge.kt); src-tauri/src/mail/oauth_android.rs calls it
// over JNI. MailAuthRedirectActivity, installed with the extensions, receives the Microsoft redirect.
export const MAIL_AUTH_BRIDGE_TEMPLATE = "android-templates/MailAuthBridge.kt";
export const MAIL_AUTH_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/MailAuthBridge.kt";
export const MAIL_AUTH_BRIDGE_PROGUARD = "app/proguard-mail-auth-bridge.pro";
export const MAIL_AUTH_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.MailAuthBridge {
    public static *;
}
-if class androidx.credentials.CredentialManager
-keep class androidx.credentials.playservices.** {
    *;
}
`;
// MailSyncWork.kt and MailPeriodicWork.kt, with or without Firebase.
export const WORK_DEPENDENCY = "androidx.work:work-runtime-ktx:2.10.0";
export const MAIL_AUTH_DEPENDENCIES = [
  "com.google.android.gms:play-services-auth:22.0.0",
  "androidx.credentials:credentials:1.5.0",
  "androidx.credentials:credentials-play-services-auth:1.5.0",
  "com.google.android.libraries.identity.googleid:googleid:1.1.1",
];
// Haptic feedback bridge (preserved from Task 7).
export const HAPTICS_BRIDGE_TEMPLATE = "android-templates/HapticsBridge.kt";
export const HAPTICS_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/HapticsBridge.kt";
export const HAPTICS_BRIDGE_PROGUARD = "app/proguard-haptics-bridge.pro";
export const HAPTICS_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.HapticsBridge {
    public static *;
}
`;
// The native push entry and permission prompt (android-templates/PushBridge.kt);
// src-tauri/src/push/android.rs calls it, and the FCM token source, over JNI.
export const PUSH_BRIDGE_TEMPLATE = "android-templates/PushBridge.kt";
export const PUSH_BRIDGE_TARGET = "app/src/main/java/com/ferryx/mobile/PushBridge.kt";
export const PUSH_BRIDGE_PROGUARD = "app/proguard-push-bridge.pro";
export const PUSH_BRIDGE_KEEP_RULE = `-keep class com.ferryx.mobile.PushBridge {
    *;
}
-keep class com.ferryx.mobile.FcmTokenSource {
    public static *;
}
`;
// Native Android extensions (FCM E2EE push, inbound Share, Android 16 Live Updates).
export const ANDROID_EXTENSION_FILES = [
  { template: "android-templates/PushPayloadDecoder.kt", target: "app/src/main/java/com/ferryx/mobile/PushPayloadDecoder.kt" },
  { template: "android-templates/PushRouting.kt", target: "app/src/main/java/com/ferryx/mobile/PushRouting.kt" },
  { template: "android-templates/MailPolicy.kt", target: "app/src/main/java/com/ferryx/mobile/MailPolicy.kt" },
  { template: "android-templates/MailSyncWork.kt", target: "app/src/main/java/com/ferryx/mobile/MailSyncWork.kt" },
  { template: "android-templates/MailPeriodicWork.kt", target: "app/src/main/java/com/ferryx/mobile/MailPeriodicWork.kt" },
  { template: "android-templates/ReceivedShareStore.kt", target: "app/src/main/java/com/ferryx/mobile/ReceivedShareStore.kt" },
  { template: "android-templates/ShareReceiveActivity.kt", target: "app/src/main/java/com/ferryx/mobile/ShareReceiveActivity.kt" },
  { template: "android-templates/MailAuthRedirectActivity.kt", target: "app/src/main/java/com/ferryx/mobile/MailAuthRedirectActivity.kt" },
  { template: "android-templates/LiveUpdateManager.kt", target: "app/src/main/java/com/ferryx/mobile/LiveUpdateManager.kt" },
];
// Firebase config the app/build.gradle.kts guard reads. The FCM service compiles only against the
// firebase-messaging dependency that guard adds, so it is installed only when this file exists.
export const GOOGLE_SERVICES_TARGET = "app/google-services.json";
export const FCM_EXTENSION_FILE = {
  template: "android-templates/FerryxMessagingService.kt",
  target: "app/src/main/java/com/ferryx/mobile/FerryxMessagingService.kt",
};
// Newest release of the 4.4 line; the plugin the app/build.gradle.kts guard applies.
export const GOOGLE_SERVICES_CLASSPATH = "com.google.gms:google-services:4.4.4";
export const FIREBASE_MESSAGING_DEPENDENCY = "com.google.firebase:firebase-messaging:24.1.0";
export const POST_PROMOTED_NOTIFICATIONS_PERMISSION = "android.permission.POST_PROMOTED_NOTIFICATIONS";
export const POST_NOTIFICATIONS_PERMISSION = "android.permission.POST_NOTIFICATIONS";
// Release builds allow cleartext only to the loopback preview listener; debug builds keep the
// cleartext dev server (`tauri android dev`) reachable.
export const NETWORK_SECURITY_TEMPLATE = "android-templates/network_security_config.xml";
export const NETWORK_SECURITY_TARGET = "app/src/main/res/xml/network_security_config.xml";
export const NETWORK_SECURITY_DEBUG_TARGET = "app/src/debug/res/xml/network_security_config.xml";
export const NETWORK_SECURITY_ATTRIBUTE = `android:networkSecurityConfig="@xml/network_security_config"`;

function replaceRequired(source, pattern, replacement, label) {
  if (!pattern.test(source)) throw new Error(`android patch anchor missing: ${label}`);
  return source.replace(pattern, replacement);
}

export function patchAgp(source) {
  return replaceRequired(source, /com\.android\.tools\.build:gradle:[^"\s]+/, `com.android.tools.build:gradle:${AGP_VERSION}`, "AGP classpath");
}

/** Root build.gradle.kts: the template's Kotlin 1.9 cannot read the Kotlin 2.1 metadata of androidx.car.app 1.8. */
export function patchKotlin(source) {
  return replaceRequired(source, /org\.jetbrains\.kotlin:kotlin-gradle-plugin:[^"\s]+/, `org.jetbrains.kotlin:kotlin-gradle-plugin:${KOTLIN_VERSION}`, "Kotlin classpath");
}

/**
 * Root build.gradle.kts: put the Google Services plugin on the build script classpath, where the
 * app/build.gradle.kts guard's `apply(plugin = "com.google.gms.google-services")` finds it. Idempotent.
 */
export function patchGoogleServicesClasspath(source) {
  return replaceRequired(
    source,
    /^([ \t]*)(classpath\("com\.android\.tools\.build:gradle:[^"\s]+"\))(?:\s*classpath\("com\.google\.gms:google-services:[^"\s]+"\))?/m,
    `$1$2\n$1classpath("${GOOGLE_SERVICES_CLASSPATH}")`,
    "AGP classpath",
  );
}

export function patchGradleWrapper(source) {
  return replaceRequired(source, /gradle-[\d.]+-bin\.zip/, `gradle-${GRADLE_VERSION}-bin.zip`, "gradle wrapper");
}

const SIGNING_LOADER = `
// Release signing (Ferryx): keystore.properties holds storeFile/storePassword/keyAlias/keyPassword.
val ferryxKeystoreProperties = Properties().apply {
    val path = System.getenv("FERRYX_ANDROID_KEYSTORE_PROPERTIES")
        ?: rootProject.file("../../../keystore.properties").path
    val propFile = file(path)
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
        // storeFile is resolved relative to keystore.properties, not the Gradle module.
        getProperty("storeFile")?.let { setProperty("storeFile", propFile.parentFile.resolve(it).path) }
    } else {
        logger.warn("WARNING: Ferryx release signing disabled: no keystore.properties at $path (set FERRYX_ANDROID_KEYSTORE_PROPERTIES). Release outputs will be UNSIGNED and cannot be uploaded to Play.")
    }
}
val ferryxVersionCode = System.getenv("FERRYX_ANDROID_VERSION_CODE")?.toInt()
`;

const SIGNING_CONFIG = `    signingConfigs {
        if (ferryxKeystoreProperties.getProperty("storeFile") != null) {
            create("release") {
                storeFile = file(ferryxKeystoreProperties.getProperty("storeFile"))
                storePassword = ferryxKeystoreProperties.getProperty("storePassword")
                keyAlias = ferryxKeystoreProperties.getProperty("keyAlias")
                keyPassword = ferryxKeystoreProperties.getProperty("keyPassword")
            }
        }
    }
`;

// rustls-platform-verifier's Kotlin component (mail TLS). Setup from the crate's README: its Maven
// archive, with the version read from the Cargo.lock entry of rustls-platform-verifier-android.
export const RUSTLS_VERIFIER_PROGUARD = "app/proguard-rustls-platform-verifier.pro";
export const RUSTLS_VERIFIER_KEEP_RULE = `-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }
`;
const RUSTLS_VERIFIER_GRADLE = `
// rustls-platform-verifier (Ferryx mail TLS): Kotlin component matching the Rust crate.
repositories {
    maven {
        url = uri("https://github.com/rustls/rustls-platform-verifier/raw/maven-archive/android-release-support/maven/")
        content { includeGroup("org.rustls") }
    }
}

abstract class RustlsVersion : ValueSource<String, RustlsVersion.Params> {
    interface Params : ValueSourceParameters {
        val lockFile: RegularFileProperty
    }

    override fun obtain(): String {
        val lines = parameters.lockFile.get().asFile.readLines()
        val name = lines.indexOfFirst { it.trim() == "name = \\"rustls-platform-verifier-android\\"" }
        val version = if (name < 0) null else lines.drop(name + 1)
            .firstOrNull { it.startsWith("version = ") }
            ?.substringAfter('"')?.substringBefore('"')
        return version ?: error("rustls-platform-verifier-android not found in Cargo.lock")
    }
}

val rustlsPlatformVerifierVersion = providers.of(RustlsVersion::class.java) {
    parameters.lockFile.set(layout.projectDirectory.file("../../../Cargo.lock"))
}

configurations.configureEach {
    resolutionStrategy.eachDependency {
        if (requested.group == "org.rustls" && requested.name == "rustls-platform-verifier") {
            useVersion(rustlsPlatformVerifierVersion.get())
        }
    }
}

dependencies {
    add("implementation", "org.rustls:rustls-platform-verifier")
}
`;

/** app/build.gradle.kts: add the certificate verifier's Kotlin component. Idempotent. */
export function patchAppGradleRustlsVerifier(source) {
  if (source.includes("org.rustls:rustls-platform-verifier")) return source;
  return source.replace(/\s*$/, "\n") + RUSTLS_VERIFIER_GRADLE;
}

/** R8 cannot see the JNI calls into the verifier, so release minification must keep it. */
export function installRustlsVerifierKeepRule(genRoot) {
  const target = path.join(genRoot, RUSTLS_VERIFIER_PROGUARD);
  mkdirSync(path.dirname(target), { recursive: true });
  writeFileSync(target, RUSTLS_VERIFIER_KEEP_RULE);
  return target;
}

/** app/build.gradle.kts: SDK 36, NDK r28, env versionCode, keystore-backed release signing. */
export function patchAppGradle(source) {
  let s = replaceRequired(source, /compileSdk = \d+/, `compileSdk = ${ANDROID_SDK}`, "compileSdk");
  s = replaceRequired(s, /targetSdk = \d+/, `targetSdk = ${ANDROID_SDK}`, "targetSdk");
  s = replaceRequired(s, /\nandroid \{\n/, `\n${SIGNING_LOADER}\nandroid {\n    ndkVersion = "${NDK_VERSION}"\n${SIGNING_CONFIG}`, "android block");
  s = replaceRequired(
    s,
    /versionCode = (tauriProperties\.getProperty\("tauri\.android\.versionCode", "1"\)\.toInt\(\))/,
    "versionCode = ferryxVersionCode ?: $1",
    "versionCode",
  );
  s = replaceRequired(
    s,
    /getByName\("release"\) \{\n/,
    `getByName("release") {\n            signingConfigs.findByName("release")?.let { signingConfig = it }\n`,
    "release buildType",
  );
  s = replaceRequired(s, /\ndependencies \{\n/, `\ndependencies {\n    implementation("${BIOMETRIC_DEPENDENCY}")\n    implementation("${WORK_DEPENDENCY}")\n${MAIL_AUTH_DEPENDENCIES.map(dependency => `    implementation("${dependency}")\n`).join("")}`, "dependencies block");
  // Older templates used the AGP 9 DSL; keep the plain flag for AGP 8.
  return s.replace(/optimization\s*\{\s*enable = true\s*\}/, "isMinifyEnabled = true");
}

export function patchGradleProperties(source) {
  return replaceRequired(source, /^org\.gradle\.jvmargs=.*$/m, "org.gradle.jvmargs=-Xmx768m -XX:MaxMetaspaceSize=384m", "jvmargs")
    + "\nandroid.useAndroidX=true\norg.gradle.workers.max=1\nkotlin.compiler.execution.strategy=in-process\norg.gradle.daemon=false\n";
}

/** values/themes.xml + values-night/themes.xml: dark shell background on launch (splash) and window. */
export function patchTheme(source) {
  const items = [
    `        <item name="android:windowBackground">@color/ferryx_shell</item>`,
    `        <item name="android:windowSplashScreenBackground" tools:targetApi="31">@color/ferryx_shell</item>`,
    `        <item name="android:statusBarColor">@color/ferryx_shell</item>`,
    `        <item name="android:navigationBarColor">@color/ferryx_shell</item>`,
  ].join("\n");
  return replaceRequired(source, /(<style name="Theme\.[^"]+"[^>]*>)[\s\S]*?(<\/style>)/, `$1\n${items}\n    $2`, "app theme style");
}

export function patchColors(source) {
  return replaceRequired(source, /<\/resources>/, `    <color name="ferryx_shell">${SHELL_BACKGROUND}</color>\n</resources>`, "colors resources");
}

// Back navigation: Tauri's AppPlugin registers an OnBackPressedCallback that calls
// WebView.goBack() while history exists (works with predictive back at targetSdk 36),
// so the UI only needs to push history entries for in-app screens.
export const MAIN_ACTIVITY = `package com.ferryx.mobile

import android.content.Intent
import android.os.Bundle
import android.view.View
import android.webkit.WebView
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.graphics.Insets
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsAnimationCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  private var page: WebView? = null

  override fun onWebViewCreate(webView: WebView) {
    page = webView
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge(SystemBarStyle.dark(0xFF0A0A0A.toInt()), SystemBarStyle.dark(0xFF0A0A0A.toInt()))
    super.onCreate(savedInstanceState)
    // The biometric secret store shows its BiometricPrompt over this activity.
    BiometricSecretBridge.attach(this)
    // The notification permission prompt must be registered before the activity starts.
    PushBridge.attach(this)
    // The transcript export's save dialog must be registered before the activity starts.
    TranscriptExportBridge.attach(this)
    // Google's consent screen returns through a result launcher of this activity.
    MailAuthBridge.attach(this)
    // A notification tapped while the app was not running arrives as the launch intent.
    NotificationTapBridge.handleIntent(intent)
    val content = findViewById<View>(android.R.id.content)
    // Inset padding exposes the window background; match the app shell instead of a light strip.
    content.setBackgroundColor(0xFF0A0A0A.toInt())
    followKeyboard(content)
  }

  // Edge-to-edge keeps the WebView full height under the soft keyboard. Resizing it when the
  // keyboard starts to move blanks the lower half until the page has laid out again, so while the
  // keyboard slides the WebView keeps its full height and the page is told, frame by frame, how
  // much of it stays visible (ui/src/lib/softKeyboard.ts). Once the keyboard rests, padding
  // resizes the WebView to that same height.
  private fun followKeyboard(content: View) {
    var sliding = false
    var opening = false
    var bars = Insets.NONE

    fun tellPage(imeBottom: Int) {
      val webView = page ?: return
      val visible = (content.height - bars.top - maxOf(bars.bottom, imeBottom)) / content.resources.displayMetrics.density
      val height = if (sliding || opening) visible.toString() else "null"
      webView.evaluateJavascript("window.__ferryxSoftKeyboard&&window.__ferryxSoftKeyboard($height,$opening)", null)
    }

    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
      val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
      opening = ime.bottom > bars.bottom
      view.setPadding(bars.left, bars.top, bars.right, if (sliding) bars.bottom else maxOf(bars.bottom, ime.bottom))
      if (!sliding) tellPage(ime.bottom)
      WindowInsetsCompat.CONSUMED
    }
    ViewCompat.setWindowInsetsAnimationCallback(content, object : WindowInsetsAnimationCompat.Callback(DISPATCH_MODE_STOP) {
      private fun isKeyboard(animation: WindowInsetsAnimationCompat) =
        animation.typeMask and WindowInsetsCompat.Type.ime() != 0

      override fun onPrepare(animation: WindowInsetsAnimationCompat) {
        if (isKeyboard(animation)) sliding = true
      }

      override fun onProgress(insets: WindowInsetsCompat, running: List<WindowInsetsAnimationCompat>): WindowInsetsCompat {
        if (sliding) tellPage(insets.getInsets(WindowInsetsCompat.Type.ime()).bottom)
        return insets
      }

      override fun onEnd(animation: WindowInsetsAnimationCompat) {
        if (!isKeyboard(animation)) return
        sliding = false
        ViewCompat.requestApplyInsets(content)
      }
    })
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    // A notification tapped while the app was already running.
    NotificationTapBridge.handleIntent(intent)
  }
}
`;

export function patchBuildTask(source, cli) {
  return replaceRequired(
    source,
    /listOf\("tauri", "android", "android-studio-script"\)/,
    `listOf("${cli.replaceAll("\\", "/")}", "android", "android-studio-script")`,
    "BuildTask tauri command",
  );
}

/**
 * Copies the committed BiometricSecretBridge.kt from `mobileRoot` into the generated Android
 * project at `genRoot`, next to MainActivity (same `com.ferryx.mobile` package). Throws when the
 * template no longer declares that package or the bridge object the Rust JNI side loads. Also
 * writes the R8 keep rule so release minification keeps the JNI-only static methods.
 */
export function installBiometricBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "BiometricSecretBridge",
    template: BIOMETRIC_BRIDGE_TEMPLATE,
    target: BIOMETRIC_BRIDGE_TARGET,
    proguard: BIOMETRIC_BRIDGE_PROGUARD,
    keepRule: BIOMETRIC_BRIDGE_KEEP_RULE,
    anchors: [/\bobject BiometricSecretBridge\b/],
  });
}

/**
 * Copies a committed Kotlin bridge beside MainActivity and writes its R8 keep rule. Throws when the
 * template left the `com.ferryx.mobile` package or lost one of its `anchors`.
 */
function installKotlinBridge(mobileRoot, genRoot, { name, template, target, proguard, keepRule, anchors }) {
  const source = readFileSync(path.join(mobileRoot, template), "utf8");
  if (!/^package com\.ferryx\.mobile$/m.test(source) || anchors.some(anchor => !anchor.test(source))) {
    throw new Error(`android patch anchor missing: ${name} template`);
  }
  const installed = path.join(genRoot, target);
  mkdirSync(path.dirname(installed), { recursive: true });
  writeFileSync(installed, source);
  writeFileSync(path.join(genRoot, proguard), keepRule);
  return installed;
}

/**
 * Copies the committed NotificationTapBridge.kt beside MainActivity and writes its R8 keep rule.
 * Throws when the template left the app package or no longer declares the bridge object and its
 * JNI entry point.
 */
export function installNotificationTapBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "NotificationTapBridge",
    template: NOTIFICATION_TAP_BRIDGE_TEMPLATE,
    target: NOTIFICATION_TAP_BRIDGE_TARGET,
    proguard: NOTIFICATION_TAP_BRIDGE_PROGUARD,
    keepRule: NOTIFICATION_TAP_BRIDGE_KEEP_RULE,
    anchors: [/\bobject NotificationTapBridge\b/, /\bexternal fun nativeOnTap\(url: String\)/],
  });
}

/**
 * Copies the committed TranscriptExportBridge.kt beside MainActivity and writes its R8 keep rule.
 * Throws when the template left the app package or no longer declares the bridge object, the
 * `attach` MainActivity calls, or the `saveText` signature src-tauri/src/share.rs calls over JNI.
 */
export function installTranscriptExportBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "TranscriptExportBridge",
    template: TRANSCRIPT_EXPORT_BRIDGE_TEMPLATE,
    target: TRANSCRIPT_EXPORT_BRIDGE_TARGET,
    proguard: TRANSCRIPT_EXPORT_BRIDGE_PROGUARD,
    keepRule: TRANSCRIPT_EXPORT_BRIDGE_KEEP_RULE,
    anchors: [
      /\bobject TranscriptExportBridge\b/,
      /\bfun attach\(activity: ComponentActivity\)/,
      /@JvmStatic\s+fun saveText\(context: Context, fileName: String, text: String\): Boolean/,
      /ActivityResultContracts\.CreateDocument\(/,
    ],
  });
}

/**
 * Copies the committed MailKeystoreBridge.kt beside MainActivity and writes its R8 keep rule.
 * Throws when the template no longer puts the mail data directory in no-backup storage or lost a
 * method src-tauri/src/mail/keystore/android.rs calls over JNI.
 */
export function installMailKeystoreBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "MailKeystoreBridge",
    template: MAIL_KEYSTORE_BRIDGE_TEMPLATE,
    target: MAIL_KEYSTORE_BRIDGE_TARGET,
    proguard: MAIL_KEYSTORE_BRIDGE_PROGUARD,
    keepRule: MAIL_KEYSTORE_BRIDGE_KEEP_RULE,
    anchors: [
      /\bobject MailKeystoreBridge\b/,
      /@JvmStatic\s+fun dataDir\(context: Context\): String = context\.noBackupFilesDir\.absolutePath/,
      /@JvmStatic\s+fun load\(context: Context, name: String\): ByteArray\?/,
      /@JvmStatic\s+fun store\(context: Context, name: String, value: ByteArray\)/,
      /@JvmStatic\s+fun delete\(context: Context, name: String\)/,
    ],
  });
}

/**
 * Copies the committed MailAttachmentBridge.kt beside MainActivity and writes its R8 keep rule.
 * Throws when the template lost a method src-tauri/src/mail/attachments.rs calls over JNI.
 */
export function installMailAttachmentBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "MailAttachmentBridge",
    template: MAIL_ATTACHMENT_BRIDGE_TEMPLATE,
    target: MAIL_ATTACHMENT_BRIDGE_TARGET,
    proguard: MAIL_ATTACHMENT_BRIDGE_PROGUARD,
    keepRule: MAIL_ATTACHMENT_BRIDGE_KEEP_RULE,
    anchors: [
      /\bobject MailAttachmentBridge\b/,
      ...["open", "share", "save"].map(
        method => new RegExp(`@JvmStatic\\s+fun ${method}\\(context: Context, path: String, name: String\\): Boolean`),
      ),
    ],
  });
}

/**
 * Writes the release network policy (cleartext only to 127.0.0.1) and a debug override that keeps
 * the cleartext dev server reachable. Throws when the template stops being loopback-only, or lets
 * a user-installed CA into a domain it lists.
 */
export function installNetworkSecurityConfig(mobileRoot, genRoot) {
  const source = readFileSync(path.join(mobileRoot, NETWORK_SECURITY_TEMPLATE), "utf8");
  const domains = [...source.matchAll(/<domain-config([^>]*)>([\s\S]*?)<\/domain-config>/g)].map(([, attributes, body]) => ({
    pinned: attributes.includes('cleartextTrafficPermitted="false"')
      && /<trust-anchors>\s*<certificates src="system"\s*\/>\s*<\/trust-anchors>/.test(body),
    names: [...body.matchAll(/<domain(?:\s[^>]*)?>([^<]*)<\/domain>/g)].map(match => match[1].trim()),
  }));
  const loopback = domains.filter(({ pinned }) => !pinned).flatMap(({ names }) => names);
  if (
    !/<base-config cleartextTrafficPermitted="false">\s*<trust-anchors>\s*<certificates src="system"\s*\/>\s*<certificates src="user"\s*\/>\s*<\/trust-anchors>\s*<\/base-config>/.test(source)
    || loopback.length !== 1
    || loopback[0] !== "127.0.0.1"
  ) {
    throw new Error("android patch anchor missing: loopback-only network_security_config template");
  }
  const release = path.join(genRoot, NETWORK_SECURITY_TARGET);
  const debug = path.join(genRoot, NETWORK_SECURITY_DEBUG_TARGET);
  mkdirSync(path.dirname(release), { recursive: true });
  mkdirSync(path.dirname(debug), { recursive: true });
  writeFileSync(release, source);
  writeFileSync(debug, source.replace(/<base-config cleartextTrafficPermitted="false"/, `<base-config cleartextTrafficPermitted="true"`));
  return { release, debug };
}

/** AndroidManifest.xml: point the application at the network policy. Idempotent. */
export function patchManifestNetworkSecurity(source) {
  if (source.includes(NETWORK_SECURITY_ATTRIBUTE)) return source;
  return replaceRequired(source, /<application\b/, `<application\n        ${NETWORK_SECURITY_ATTRIBUTE}`, "AndroidManifest application element");
}

/**
 * app/build.gradle.kts: guard Firebase Messaging & Google Services plugin behind
 * `file("google-services.json").exists()` so CI builds without Firebase credentials degrade cleanly.
 * Idempotent.
 */
export function patchAppGradleFirebaseGuard(source) {
  if (source.includes('file("google-services.json").exists()')) return source;
  const guardBlock = [
    "",
    '// Guard Firebase wiring so builds without google-services.json degrade cleanly in CI.',
    'if (file("google-services.json").exists()) {',
    '    apply(plugin = "com.google.gms.google-services")',
    "    dependencies {",
    `        add("implementation", "${FIREBASE_MESSAGING_DEPENDENCY}")`,
    "    }",
    "} else {",
    '    logger.warn("WARNING: google-services.json missing; FCM Firebase plugin skipped. Run android:init again after adding it.")',
    "}",
    "",
  ].join("\n");
  return source.replace(/\s*$/, "\n") + guardBlock;
}

/**
 * AndroidManifest.xml: idempotently inject POST_PROMOTED_NOTIFICATIONS permission, ShareReceiveActivity
 * (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) and, with `fcm`, `firebase_messaging_auto_init_enabled = false`
 * plus FerryxMessagingService.
 */
export function patchManifestExtensions(source, { fcm }) {
  let s = source;
  if (!s.includes(POST_PROMOTED_NOTIFICATIONS_PERMISSION)) {
    s = replaceRequired(
      s,
      /<manifest\b[^>]*>/,
      match => `${match}\n    <uses-permission android:name="${POST_PROMOTED_NOTIFICATIONS_PERMISSION}"/>`,
      "AndroidManifest root element for POST_PROMOTED_NOTIFICATIONS",
    );
  }
  if (!s.includes(`"${POST_NOTIFICATIONS_PERMISSION}"`)) {
    s = replaceRequired(
      s,
      /<manifest\b[^>]*>/,
      match => `${match}\n    <uses-permission android:name="${POST_NOTIFICATIONS_PERMISSION}"/>`,
      "AndroidManifest root element for POST_NOTIFICATIONS",
    );
  }
  if (fcm && !s.includes('android:name="firebase_messaging_auto_init_enabled"')) {
    const meta = [
      "        <meta-data",
      '            android:name="firebase_messaging_auto_init_enabled"',
      '            android:value="false"/>',
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${meta}\n    </application>`, "AndroidManifest application close for firebase auto-init");
  }
  if (fcm && !s.includes('android:name=".FerryxMessagingService"')) {
    const service = [
      "        <service",
      '            android:name=".FerryxMessagingService"',
      '            android:exported="false">',
      "            <intent-filter>",
      '                <action android:name="com.google.firebase.MESSAGING_EVENT"/>',
      "            </intent-filter>",
      "        </service>",
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${service}\n    </application>`, "AndroidManifest application close for FerryxMessagingService");
  }
  if (!s.includes('android:name=".MailAuthRedirectActivity"')) {
    const redirect = [
      "        <activity",
      '            android:name=".MailAuthRedirectActivity"',
      '            android:exported="true">',
      "            <intent-filter>",
      '                <action android:name="android.intent.action.VIEW"/>',
      '                <category android:name="android.intent.category.DEFAULT"/>',
      '                <category android:name="android.intent.category.BROWSABLE"/>',
      '                <data android:scheme="msauth" android:host="com.ferryx.mobile"/>',
      "            </intent-filter>",
      "        </activity>",
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${redirect}\n    </application>`, "AndroidManifest application close for MailAuthRedirectActivity");
  }
  if (!s.includes('android:name=".ShareReceiveActivity"')) {
    const activity = [
      "        <activity",
      '            android:name=".ShareReceiveActivity"',
      '            android:exported="true"',
      '            android:launchMode="singleTop">',
      "            <intent-filter>",
      '                <action android:name="android.intent.action.SEND"/>',
      '                <category android:name="android.intent.category.DEFAULT"/>',
      '                <data android:mimeType="text/*"/>',
      "            </intent-filter>",
      "            <intent-filter>",
      '                <action android:name="android.intent.action.SEND"/>',
      '                <action android:name="android.intent.action.SEND_MULTIPLE"/>',
      '                <category android:name="android.intent.category.DEFAULT"/>',
      '                <data android:mimeType="image/*"/>',
      '                <data android:mimeType="application/*"/>',
      "            </intent-filter>",
      "            <intent-filter>",
      '                <action android:name="android.intent.action.VIEW"/>',
      '                <category android:name="android.intent.category.DEFAULT"/>',
      '                <category android:name="android.intent.category.BROWSABLE"/>',
      '                <data android:scheme="mailto"/>',
      "            </intent-filter>",
      "            <intent-filter>",
      '                <action android:name="android.intent.action.SENDTO"/>',
      '                <category android:name="android.intent.category.DEFAULT"/>',
      '                <data android:scheme="mailto"/>',
      "            </intent-filter>",
      "        </activity>",
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${activity}\n    </application>`, "AndroidManifest application close for ShareReceiveActivity");
  }
  return s;
}

/**
 * Copies PushBridge.kt beside MainActivity and writes the R8 keep rule of the classes Rust loads.
 * Throws when the template lost a method either side of the JNI boundary calls.
 */
export function installPushBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "PushBridge",
    template: PUSH_BRIDGE_TEMPLATE,
    target: PUSH_BRIDGE_TARGET,
    proguard: PUSH_BRIDGE_PROGUARD,
    keepRule: PUSH_BRIDGE_KEEP_RULE,
    anchors: [
      /\bobject PushBridge\b/,
      /System\.loadLibrary\("ferryx_mobile_lib"\)/,
      /\bfun attach\(activity: ComponentActivity\)/,
      /@JvmStatic\s+fun requestPermission\(context: Context\): Boolean/,
      /external fun nativeOnSignal\(context: Context, data: String\): Int/,
      /external fun nativeOnDeletedMessages\(context: Context\): Int/,
      /external fun nativeOnToken\(context: Context, token: String\)/,
      /external fun nativeOnPeriodic\(context: Context\): Int/,
    ],
  });
}

/** Copies MailAuthBridge.kt beside MainActivity and writes its R8 keep rules. */
export function installMailAuthBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "MailAuthBridge",
    template: MAIL_AUTH_BRIDGE_TEMPLATE,
    target: MAIL_AUTH_BRIDGE_TARGET,
    proguard: MAIL_AUTH_BRIDGE_PROGUARD,
    keepRule: MAIL_AUTH_BRIDGE_KEEP_RULE,
    anchors: [
      /\bobject MailAuthBridge\b/,
      /@JvmStatic\s+fun attach\(activity: ComponentActivity\)/,
      ...["googleToken", "googleIdToken", "openBrowser"].map(
        method => new RegExp(`@JvmStatic\\s+fun ${method}\\(context: Context,`),
      ),
    ],
  });
}

/** Copies HapticsBridge.kt (preserved from Task 7) alongside MainActivity with R8 keep rules. */
export function installHapticsBridge(mobileRoot, genRoot) {
  return installKotlinBridge(mobileRoot, genRoot, {
    name: "HapticsBridge",
    template: HAPTICS_BRIDGE_TEMPLATE,
    target: HAPTICS_BRIDGE_TARGET,
    proguard: HAPTICS_BRIDGE_PROGUARD,
    keepRule: HAPTICS_BRIDGE_KEEP_RULE,
    anchors: [/\bobject HapticsBridge\b/, /@JvmStatic\s+fun trigger\(context: Context, style: String\)/],
  });
}

export const MAIL_WORK_PROGUARD = "app/proguard-mail-work.pro";
// src-tauri/src/mail/delivery.rs calls these by name.
export const MAIL_WORK_KEEP_RULE = `-keep class com.ferryx.mobile.MailPeriodicWork {
    public static *;
}
`;

// Names shown by MailSyncWork.kt and MailNoticeBridge.kt, English by default and Korean.
export const MAIL_STRING_DIRS = ["values"];

/** Copies Android extension Kotlin templates (Share, Live Updates and, with `fcm`, FCM) into the generated project. */
export function installAndroidExtensions(mobileRoot, genRoot, { fcm }) {
  const installed = [];
  for (const entry of fcm ? [...ANDROID_EXTENSION_FILES, FCM_EXTENSION_FILE] : ANDROID_EXTENSION_FILES) {
    const source = readFileSync(path.join(mobileRoot, entry.template), "utf8");
    if (!/^package com\.ferryx\.mobile$/m.test(source)) {
      throw new Error(`android patch anchor missing: ${entry.template} package`);
    }
    const targetPath = path.join(genRoot, entry.target);
    mkdirSync(path.dirname(targetPath), { recursive: true });
    writeFileSync(targetPath, source);
    installed.push(targetPath);
  }
  for (const directory of MAIL_STRING_DIRS) {
    const target = path.join(genRoot, "app/src/main/res", directory, "mail_strings.xml");
    mkdirSync(path.dirname(target), { recursive: true });
    writeFileSync(target, readFileSync(path.join(mobileRoot, "android-templates/res", directory, "mail_strings.xml"), "utf8"));
    installed.push(target);
  }
  const rules = path.join(genRoot, MAIL_WORK_PROGUARD);
  mkdirSync(path.dirname(rules), { recursive: true });
  writeFileSync(rules, MAIL_WORK_KEEP_RULE);
  return installed;
}

// Android Auto Messaging App + Bluetooth Live Voice Audio (androidx.car.app 1.8.0, Car API 7+).
export const CAR_APP_DEPENDENCY = "androidx.car.app:app:1.8.0";
export const CAR_APP_PROJECTED_DEPENDENCY = "androidx.car.app:app-projected:1.8.0";
export const ANDROID_AUTO_FILES = [
  { template: "android-templates/auto/CarAutoLogic.kt", target: "app/src/main/java/com/ferryx/mobile/auto/CarAutoLogic.kt" },
  { template: "android-templates/auto/CarCredentialsStore.kt", target: "app/src/main/java/com/ferryx/mobile/auto/CarCredentialsStore.kt" },
  { template: "android-templates/auto/CarRustBridge.kt", target: "app/src/main/java/com/ferryx/mobile/auto/CarRustBridge.kt" },
  { template: "android-templates/auto/FerryxCarAppService.kt", target: "app/src/main/java/com/ferryx/mobile/auto/FerryxCarAppService.kt" },
  { template: "android-templates/auto/SupervisorConversationScreen.kt", target: "app/src/main/java/com/ferryx/mobile/auto/SupervisorConversationScreen.kt" },
  { template: "android-templates/auto/AutoReplyReceiver.kt", target: "app/src/main/java/com/ferryx/mobile/auto/AutoReplyReceiver.kt" },
  { template: "android-templates/auto/AndroidLiveVoiceAudioRouter.kt", target: "app/src/main/java/com/ferryx/mobile/auto/AndroidLiveVoiceAudioRouter.kt" },
  { template: "android-templates/auto/AndroidLiveVoiceAudioEngine.kt", target: "app/src/main/java/com/ferryx/mobile/auto/AndroidLiveVoiceAudioEngine.kt" },
  { template: "android-templates/auto/LiveVoiceForegroundService.kt", target: "app/src/main/java/com/ferryx/mobile/auto/LiveVoiceForegroundService.kt" },
];
export const AUTOMOTIVE_APP_DESC_TEMPLATE = "android-templates/auto/automotive_app_desc.xml";
export const AUTOMOTIVE_APP_DESC_TARGET = "app/src/main/res/xml/automotive_app_desc.xml";
export const CAR_AUTO_PROGUARD = "app/proguard-car-auto-bridge.pro";
export const CAR_AUTO_KEEP_RULE = `-keep class com.ferryx.mobile.auto.CarCredentialsStore {
    public static *;
}
-keep class com.ferryx.mobile.auto.CarRustBridge {
    public static *;
    native <methods>;
}
-keep interface com.ferryx.mobile.auto.LiveEventCallback {
    public *;
}
-keep class * implements com.ferryx.mobile.auto.LiveEventCallback {
    public *;
}
-keep class com.ferryx.mobile.auto.LiveVoiceForegroundService {
    public static *;
}
-keep class com.ferryx.mobile.auto.LiveVoiceForegroundService$Companion {
    public *;
}
-keep class com.ferryx.mobile.auto.FerryxCarAppService { *; }
-keep class com.ferryx.mobile.auto.AutoReplyReceiver { *; }
`;

/** app/build.gradle.kts: add AndroidX Car App Library dependencies for Android Auto. Idempotent. */
export function patchAppGradleAndroidAuto(source) {
  const missing = [CAR_APP_DEPENDENCY, CAR_APP_PROJECTED_DEPENDENCY].filter(dep => !source.includes(dep));
  if (missing.length === 0) return source;
  const lines = missing.map(dep => `    implementation("${dep}")`).join("\n");
  return replaceRequired(
    source,
    /^dependencies \{\n/m,
    `dependencies {\n${lines}\n`,
    "dependencies block for Android Auto",
  );
}

/**
 * AndroidManifest.xml: idempotently add microphone/audio foreground service permissions,
 * Android Auto metadata (`com.google.android.gms.car.application`, `minCarApiLevel = 7`),
 * `FerryxCarAppService`, `AutoReplyReceiver`, and `LiveVoiceForegroundService`.
 */
export function patchManifestAndroidAuto(source) {
  let s = source;
  const permissions = [
    "android.permission.RECORD_AUDIO",
    "android.permission.FOREGROUND_SERVICE",
    "android.permission.FOREGROUND_SERVICE_MICROPHONE",
    "android.permission.MODIFY_AUDIO_SETTINGS",
  ];
  for (const permission of permissions) {
    if (!s.includes(permission)) {
      s = replaceRequired(
        s,
        /<manifest\b[^>]*>/,
        match => `${match}\n    <uses-permission android:name="${permission}"/>`,
        `AndroidManifest root element for ${permission}`,
      );
    }
  }
  if (!s.includes('android:name="com.google.android.gms.car.application"')) {
    const meta = [
      "        <meta-data",
      '            android:name="com.google.android.gms.car.application"',
      '            android:resource="@xml/automotive_app_desc"/>',
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${meta}\n    </application>`, "AndroidManifest application close for car descriptor");
  }
  if (!s.includes('android:name="androidx.car.app.minCarApiLevel"')) {
    const minApi = [
      "        <meta-data",
      '            android:name="androidx.car.app.minCarApiLevel"',
      '            android:value="7"/>',
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${minApi}\n    </application>`, "AndroidManifest application close for minCarApiLevel");
  }
  if (!s.includes('android:name=".auto.FerryxCarAppService"')) {
    const carService = [
      "        <service",
      '            android:name=".auto.FerryxCarAppService"',
      '            android:exported="true">',
      "            <intent-filter>",
      '                <action android:name="androidx.car.app.CarAppService"/>',
      '                <category android:name="androidx.car.app.category.MESSAGING"/>',
      "            </intent-filter>",
      "        </service>",
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${carService}\n    </application>`, "AndroidManifest application close for FerryxCarAppService");
  }
  if (!s.includes('android:name=".auto.AutoReplyReceiver"')) {
    const receiver = [
      "        <receiver",
      '            android:name=".auto.AutoReplyReceiver"',
      '            android:exported="false">',
      "            <intent-filter>",
      '                <action android:name="com.ferryx.mobile.auto.ACTION_AUTO_REPLY"/>',
      '                <action android:name="com.ferryx.mobile.auto.ACTION_AUTO_MARK_READ"/>',
      "            </intent-filter>",
      "        </receiver>",
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${receiver}\n    </application>`, "AndroidManifest application close for AutoReplyReceiver");
  }
  if (!s.includes('android:name=".auto.LiveVoiceForegroundService"')) {
    const liveService = [
      "        <service",
      '            android:name=".auto.LiveVoiceForegroundService"',
      '            android:exported="false"',
      '            android:foregroundServiceType="microphone"/>',
    ].join("\n");
    s = replaceRequired(s, /<\/application>/, `${liveService}\n    </application>`, "AndroidManifest application close for LiveVoiceForegroundService");
  }
  return s;
}

/**
 * Copies the committed Android Auto Kotlin sources (`com.ferryx.mobile.auto`),
 * `res/xml/automotive_app_desc.xml`, and `app/proguard-car-auto-bridge.pro` into `genRoot`.
 */
export function installAndroidAuto(mobileRoot, genRoot) {
  const installed = [];
  for (const entry of ANDROID_AUTO_FILES) {
    const source = readFileSync(path.join(mobileRoot, entry.template), "utf8");
    if (!/^package com\.ferryx\.mobile\.auto$/m.test(source)) {
      throw new Error(`android patch anchor missing: ${entry.template} package`);
    }
    const targetPath = path.join(genRoot, entry.target);
    mkdirSync(path.dirname(targetPath), { recursive: true });
    writeFileSync(targetPath, source);
    installed.push(targetPath);
  }

  const descSource = readFileSync(path.join(mobileRoot, AUTOMOTIVE_APP_DESC_TEMPLATE), "utf8");
  if (
    !/<automotiveApp>/.test(descSource)
    || !/<uses\s+name="notification"\s*\/>/.test(descSource)
    || !/<uses\s+name="template"\s*\/>/.test(descSource)
  ) {
    throw new Error("android patch anchor missing: automotive_app_desc.xml template");
  }
  const automotiveAppDesc = path.join(genRoot, AUTOMOTIVE_APP_DESC_TARGET);
  mkdirSync(path.dirname(automotiveAppDesc), { recursive: true });
  writeFileSync(automotiveAppDesc, descSource);

  const proguard = path.join(genRoot, CAR_AUTO_PROGUARD);
  mkdirSync(path.dirname(proguard), { recursive: true });
  writeFileSync(proguard, CAR_AUTO_KEEP_RULE);

  return { files: installed, automotiveAppDesc, proguard };
}
