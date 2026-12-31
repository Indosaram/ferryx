const { withMainApplication } = require("expo/config-plugins");

const CALL = "com.ferryx.core.RustContext.initialize(this)";

/** Adds the one call Rust needs before anything else to `Application.onCreate`. */
function addRustContext(source) {
  if (source.includes(CALL)) return source;
  const anchor = /super\.onCreate\(\)/;
  if (!anchor.test(source)) throw new Error("ferryx-core: MainApplication has no super.onCreate()");
  return source.replace(anchor, (found) => `${found}\n    ${CALL}`);
}

module.exports = function withFerryxCore(config) {
  return withMainApplication(config, (mod) => {
    mod.modResults.contents = addRustContext(mod.modResults.contents);
    return mod;
  });
};
module.exports.addRustContext = addRustContext;
