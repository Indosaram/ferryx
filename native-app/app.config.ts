import type { ExpoConfig } from "expo/config";
import { readFileSync } from "node:fs";
import { join } from "node:path";

import { version } from "./package.json";

const BACKGROUND = "#0a0a0a";

const VARIANTS = {
  // Installs beside the released app.
  development: { id: "com.ferryx.mobile.next", name: "Ferryx Next" },
  // Carries the device checks of modules/ferryx-core (see its qa/), beside everything else.
  core: { id: "com.ferryx.mobile.next.core", name: "Ferryx Checks" },
  // Replaces the released app, so only a build signed with its key may use it.
  release: { id: "com.ferryx.mobile", name: "Ferryx" },
} as const;

/** The version code the current app derives too (1.4.0 -> 1004000), so an update always has a higher one. */
function versionCode(): number {
  const override = process.env.FERRYX_ANDROID_VERSION_CODE;
  if (override !== undefined) {
    if (!/^[1-9]\d*$/.test(override)) throw new Error(`FERRYX_ANDROID_VERSION_CODE is not a positive integer: ${override}`);
    return Number(override);
  }
  return version.split(".").reduce((code, part) => code * 1000 + Number(part), 0);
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
  const { id, name } = VARIANTS[variant];
  return {
    name,
    slug: "ferryx",
    version,
    icon: "./assets/icon.png",
    userInterfaceStyle: "automatic",
    ios: {
      bundleIdentifier: id,
      supportsTablet: true,
      // WebRTC links the camera and microphone APIs, so Apple requires both texts. Only its data
      // channel is used; nothing records.
      infoPlist: {
        NSCameraUsageDescription: "Ferryx does not use the camera. Its connection library includes camera support that stays off.",
        NSMicrophoneUsageDescription: "Ferryx does not record audio. Its connection library includes microphone support that stays off.",
      },
    },
    android: {
      package: id,
      versionCode: versionCode(),
      // libwebrtc watches the network, and without this the first connection kills the app.
      permissions: ["android.permission.ACCESS_NETWORK_STATE"],
      // A data channel records and captures nothing. A feature that records adds its own.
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
    plugins: [["expo-splash-screen", { image: "./assets/icon-foreground.png", backgroundColor: BACKGROUND }], "./plugins/entitlements", "./modules/ferryx-core/plugin.js"],
  };
}
