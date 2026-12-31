// React Native takes over the back button for predictive back only from Android 16 (ReactActivity
// registers its callback there). On Android 13 to 15 the manifest flag alone makes back close the
// app from any screen, so the flag follows the system version. It overrides
// `android.predictiveBackGestureEnabled`, which has no version condition.
const fs = require("node:fs");
const path = require("node:path");
const { AndroidConfig, withAndroidManifest, withDangerousMod } = require("expo/config-plugins");

const FLAG = "ferryx_predictive_back";

const boolResource = value => `<?xml version="1.0" encoding="utf-8"?>\n<resources>\n  <bool name="${FLAG}">${value}</bool>\n</resources>\n`;

function writeFlag(resources) {
  for (const [folder, value] of [["values", false], ["values-v36", true]]) {
    fs.mkdirSync(path.join(resources, folder), { recursive: true });
    fs.writeFileSync(path.join(resources, folder, `${FLAG}.xml`), boolResource(value));
  }
}

function useFlag(manifest) {
  AndroidConfig.Manifest.getMainApplicationOrThrow(manifest).$["android:enableOnBackInvokedCallback"] = `@bool/${FLAG}`;
  return manifest;
}

module.exports = function withPredictiveBack(config) {
  if (!config.android?.predictiveBackGestureEnabled) return config;
  config = withDangerousMod(config, [
    "android",
    mod => {
      writeFlag(path.join(mod.modRequest.platformProjectRoot, "app/src/main/res"));
      return mod;
    },
  ]);
  return withAndroidManifest(config, mod => {
    useFlag(mod.modResults);
    return mod;
  });
};

Object.assign(module.exports, { useFlag, writeFlag });
