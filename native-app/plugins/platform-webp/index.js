// Every supported Android draws WebP pictures by itself. Expo's template also packs Fresco's own decoder.
const { AndroidConfig, withGradleProperties } = require("expo/config-plugins");

const KEY = "expo.webp.enabled";

module.exports = function withPlatformWebp(config) {
  return withGradleProperties(config, mod => {
    mod.modResults = AndroidConfig.BuildProperties.updateAndroidBuildProperty(mod.modResults, KEY, "false");
    return mod;
  });
};
