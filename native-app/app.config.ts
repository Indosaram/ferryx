import type { ExpoConfig } from "expo/config";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";

import { version } from "./package.json";

const BACKGROUND = "#0a0a0a";
const CAMERA_USE = "Ferryx uses the camera to scan the QR code of a computer you add, and to take a picture you attach to a chat.";
const MICROPHONE_USE = "Ferryx does not record audio. Its connection library includes microphone support that stays off.";

const FACE_ID_USE = "Ferryx uses Face ID to approve requests to your vault and to unlock the secrets you saved on this phone.";

const VARIANTS = {
  // Installs beside the released app.
  development: { id: "com.ferryx.mobile.next", name: "Ferryx Next" },
  // Carries the device checks of modules/ferryx-core (see its qa/), beside everything else.
  core: { id: "com.ferryx.mobile.next.core", name: "Ferryx Checks" },
  // Replaces the released app, so only a build signed with its key may use it.
  release: { id: "com.ferryx.mobile", name: "Ferryx" },
} as const;

/** Lets a build install beside other development builds: com.ferryx.mobile.next.<suffix>. */
function developmentSuffix(variant: string): string {
  const suffix = process.env.FERRYX_APP_ID_SUFFIX;
  if (suffix === undefined) return "";
  if (variant !== "development") throw new Error("FERRYX_APP_ID_SUFFIX applies to the development variant only");
  if (!/^[a-z][a-z0-9]*$/.test(suffix)) throw new Error(`FERRYX_APP_ID_SUFFIX is not one app id segment: ${suffix}`);
  return `.${suffix}`;
}

/** The version code the current app derives too (1.4.0 -> 1004000), so an update always has a higher one. */
function versionCode(): number {
  const override = process.env.FERRYX_ANDROID_VERSION_CODE;
  if (override !== undefined) {
    if (!/^[1-9]\d*$/.test(override)) throw new Error(`FERRYX_ANDROID_VERSION_CODE is not a positive integer: ${override}`);
    return Number(override);
  }
  return version.split(".").reduce((code, part) => code * 1000 + Number(part), 0);
}

/** Names this build to the relay as `buildStamp` in ui/vite.config.ts does, without the clock: two builds of one commit agree. */
function build(): string {
  const git = (...args: string[]) => execFileSync("git", args, { cwd: __dirname, stdio: ["ignore", "pipe", "ignore"] }).toString().trim();
  try {
    const dirty = git("status", "--porcelain", "--", ".", "../packages/remote-core/src", "../packages/mail-html/src", "../packages/mail-editor/src") !== "";
    return `${version} ${git("rev-parse", "--short=9", "HEAD")}${dirty ? "+dirty" : ""}`;
  } catch {
    return `${version} unknown`;
  }
}

export default function config(): ExpoConfig {
  const variant: string = process.env.FERRYX_APP_VARIANT ?? "development";
  if (variant !== "development" && variant !== "core" && variant !== "release") {
    throw new Error(`FERRYX_APP_VARIANT must be development, core or release, not ${variant}`);
  }
  // qa/build.sh makes the checks the app's entry; no other variant may ship them.
  if (variant !== "core" && readFileSync(join(__dirname, "index.ts"), "utf8").includes("ferryx-core/qa")) {
    throw new Error(`the device checks are the app's entry; only the core variant may build them, not ${variant}`);
  }
  const { id: baseId, name } = VARIANTS[variant];
  const id = baseId + developmentSuffix(variant);
  return {
    name,
    slug: "ferryx",
    version,
    icon: "./assets/icon.png",
    userInterfaceStyle: "automatic",
    // Screens for people working on the app (the component gallery). Never in a store build.
    extra: { internal: variant === "development", build: build() },
    ios: {
      bundleIdentifier: id,
      supportsTablet: true,
      buildNumber: process.env.FERRYX_IOS_BUILD_NUMBER,
      // WebRTC links the camera and microphone APIs, so Apple requires both texts. Only its data
      // channel is used; nothing records. The camera reads the code of a computer that is added.
      infoPlist: {
        NSCameraUsageDescription: CAMERA_USE,
        NSMicrophoneUsageDescription: MICROPHONE_USE,
        NSFaceIDUsageDescription: FACE_ID_USE,
        // Web views and players load the proxies of the app on 127.0.0.1, which have no certificate.
        NSAppTransportSecurity: { NSAllowsLocalNetworking: true },
      },
    },
    android: {
      package: id,
      versionCode: versionCode(),
      // The names of the Firebase project, no secret. Without the file the app says that it cannot
      // receive alerts. It is made for the released app's id, so no other variant can use it.
      googleServicesFile: variant === "release" ? process.env.FERRYX_ANDROID_GOOGLE_SERVICES_JSON : undefined,
      predictiveBackGestureEnabled: true,
      // libwebrtc watches the network, and without this the first connection kills the app.
      permissions: ["android.permission.ACCESS_NETWORK_STATE"],
      // A data channel records and captures nothing, and codes are read by the scanner of Play
      // services (modules/ferryx-scanner). A feature that records adds its own.
      blockedPermissions: [
        "CAMERA",
        "RECORD_AUDIO",
        "MODIFY_AUDIO_SETTINGS",
        "SYSTEM_ALERT_WINDOW",
        "BLUETOOTH",
        "BLUETOOTH_ADMIN",
        "BLUETOOTH_CONNECT",
        "FOREGROUND_SERVICE_MEDIA_PROJECTION",
      ].map((permission) => `android.permission.${permission}`),
      adaptiveIcon: { foregroundImage: "./assets/icon-foreground.png", backgroundColor: BACKGROUND },
    },
    plugins: [
      ["expo-splash-screen", { image: "./assets/icon-foreground.png", backgroundColor: BACKGROUND }],
      // Before the entitlements: their extension target has to exist when this adds to it.
      "./plugins/mail-background",
      "./plugins/push",
      "./plugins/entitlements",
      "./plugins/predictive-back",
      "./plugins/network-security",
      "./plugins/platform-webp",
      "./plugins/r8-keep-rules",
      "./modules/ferryx-core/plugin.js",
      "./modules/ferryx-mail-webview/plugin.js",
      // Lets the button navigation bar take the app's theme instead of the system's.
      ["expo-navigation-bar", { enforceContrast: false }],
      // Only scans codes, without sound. `false` for a text would take it out of the Info.plist.
      ["expo-camera", { cameraPermission: CAMERA_USE, microphonePermission: MICROPHONE_USE, recordAudioAndroid: false, barcodeScannerEnabled: true }],
    ],
  };
}
