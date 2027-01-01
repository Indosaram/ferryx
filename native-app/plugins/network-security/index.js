// Gives the Android app the network rules of the current one: TLS everywhere but to the proxies on
// 127.0.0.1, and certificates a user installed for mail servers only. Android applies them to its own
// HTTP stack and web views, and to the mail connections of the Rust core, which ask it about
// certificates. The tunnels of the Rust core are encrypted by themselves and not subject to them.
const { AndroidConfig, withAndroidManifest, withDangerousMod } = require("expo/config-plugins");
const path = require("node:path");
const { installNetworkSecurityConfig } = require("../../../mobile/scripts/android-patches.mjs");

/** Writes the rules into an Android project; a debug build may also reach its development server. */
function installRules(project) {
  installNetworkSecurityConfig(path.join(__dirname, "../../../mobile"), project);
}

function useRules(manifest) {
  AndroidConfig.Manifest.getMainApplicationOrThrow(manifest).$["android:networkSecurityConfig"] = "@xml/network_security_config";
  return manifest;
}

module.exports = function withNetworkSecurity(config) {
  config = withDangerousMod(config, [
    "android",
    mod => {
      installRules(mod.modRequest.platformProjectRoot);
      return mod;
    },
  ]);
  return withAndroidManifest(config, mod => {
    useRules(mod.modResults);
    return mod;
  });
};

Object.assign(module.exports, { installRules, useRules });
