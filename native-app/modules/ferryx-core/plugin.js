const { withGradleProperties, withMainApplication } = require("expo/config-plugins");

const CALL = "com.ferryx.core.RustContext.initialize(this)";

// The ABIs the published app ships; the library is built for these and no others.
const ABIS = "arm64-v8a,armeabi-v7a,x86_64";

/** Adds the one call Rust needs before anything else to `Application.onCreate`. */
function addRustContext(source) {
  if (source.includes(CALL)) return source;
  const anchor = /super\.onCreate\(\)/;
  if (!anchor.test(source)) throw new Error("ferryx-core: MainApplication has no super.onCreate()");
  return source.replace(anchor, (found) => `${found}\n    ${CALL}`);
}

module.exports = function withFerryxCore(config) {
  const narrowed = withGradleProperties(config, (mod) => {
    const key = "reactNativeArchitectures";
    mod.modResults = mod.modResults.filter((item) => !(item.type === "property" && item.key === key));
    mod.modResults.push({ type: "property", key, value: ABIS });
    return mod;
  });
  return withMainApplication(narrowed, (mod) => {
    mod.modResults.contents = addRustContext(mod.modResults.contents);
    return mod;
  });
};
module.exports.addRustContext = addRustContext;
