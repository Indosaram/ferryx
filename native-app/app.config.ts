import type { ExpoConfig } from "expo/config";

import { version } from "./package.json";

const BACKGROUND = "#0a0a0a";

const VARIANTS = {
  // Installs beside the released app.
  development: { id: "com.ferryx.mobile.next", name: "Ferryx Next" },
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
  if (variant !== "development" && variant !== "release") {
    throw new Error(`FERRYX_APP_VARIANT must be development or release, not ${variant}`);
  }
  const { id, name } = VARIANTS[variant];
  return {
    name,
    slug: "ferryx",
    version,
    icon: "./assets/icon.png",
    userInterfaceStyle: "automatic",
    // Screens for people working on the app (the component gallery). Never in a store build.
    extra: { internal: variant === "development" },
    ios: { bundleIdentifier: id, supportsTablet: true },
    android: {
      package: id,
      versionCode: versionCode(),
      predictiveBackGestureEnabled: true,
      adaptiveIcon: { foregroundImage: "./assets/icon-foreground.png", backgroundColor: BACKGROUND },
    },
    plugins: [
      ["expo-splash-screen", { image: "./assets/icon-foreground.png", backgroundColor: BACKGROUND }],
      "./plugins/entitlements",
      "./plugins/predictive-back",
      // Lets the button navigation bar take the app's theme instead of the system's.
      ["expo-navigation-bar", { enforceContrast: false }],
    ],
  };
}
