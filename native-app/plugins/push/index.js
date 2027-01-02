// What the encrypted alerts need in the released iOS app: the background mode of the silent pushes that
// take an alert back, and the prefix of the keychain group it shares with the notify extension. The
// service itself is in targets/notify, which plugins/entitlements adds to the project. Android's part
// is in the manifests of modules/ferryx-push.
const { withInfoPlist } = require("expo/config-plugins");
const { SIGN_TARGETS } = require("../../scripts/sign/targets.mjs");

function addPush(infoPlist) {
  return {
    ...infoPlist,
    FerryxAppIdentifierPrefix: "$(AppIdentifierPrefix)",
    UIBackgroundModes: [...new Set([...(infoPlist.UIBackgroundModes ?? []), "remote-notification"])],
  };
}

module.exports = function withPush(config) {
  // The development app has neither the capability nor the group.
  if (config.ios?.bundleIdentifier !== SIGN_TARGETS[0].bundleId) return config;
  return withInfoPlist(config, (mod) => {
    mod.modResults = addPush(mod.modResults);
    return mod;
  });
};

module.exports.addPush = addPush;
