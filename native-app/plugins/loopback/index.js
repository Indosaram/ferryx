// The viewers and the dev preview read from a proxy of this app on http://127.0.0.1. Android blocks
// plain http in release builds, so it is allowed for that one address and for nothing else. iOS
// allows it by itself (NSAllowsLocalNetworking).
const fs = require("node:fs");
const path = require("node:path");
const { AndroidConfig, withAndroidManifest, withDangerousMod } = require("expo/config-plugins");

const FILE = "ferryx_network_security";

const RULES = `<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
  <base-config cleartextTrafficPermitted="false" />
  <domain-config cleartextTrafficPermitted="true">
    <domain includeSubdomains="false">127.0.0.1</domain>
  </domain-config>
</network-security-config>
`;

function writeRules(resources) {
  fs.mkdirSync(path.join(resources, "xml"), { recursive: true });
  fs.writeFileSync(path.join(resources, "xml", `${FILE}.xml`), RULES);
}

function useRules(manifest) {
  AndroidConfig.Manifest.getMainApplicationOrThrow(manifest).$["android:networkSecurityConfig"] = `@xml/${FILE}`;
  return manifest;
}

module.exports = function withLoopback(config) {
  config = withDangerousMod(config, [
    "android",
    mod => {
      writeRules(path.join(mod.modRequest.platformProjectRoot, "app/src/main/res"));
      return mod;
    },
  ]);
  return withAndroidManifest(config, mod => {
    useRules(mod.modResults);
    return mod;
  });
};

Object.assign(module.exports, { useRules, writeRules });
