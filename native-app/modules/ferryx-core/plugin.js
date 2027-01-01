const { withAndroidManifest, withGradleProperties, withMainApplication } = require("expo/config-plugins");

const { checkWebrtcPatch, webrtcRoot } = require("./buildChecks.js");

const CALL = "com.ferryx.core.RustContext.initialize(this)";

// The ABIs the published app ships; the library is built for these and no others.
const ABIS = "arm64-v8a,armeabi-v7a,x86_64";

/** Adds the one call Rust needs before anything else to `Application.onCreate`. */
const PACKAGES = "PackageList(this).packages.apply {";
const STATUS = "add(com.ferryx.core.FerryxStatusPackage())";

/** Registers the module that tells JavaScript why Rust is not ready. */
function addStatusPackage(source) {
  if (source.includes(STATUS)) return source;
  if (!source.includes(PACKAGES)) throw new Error("ferryx-core: MainApplication has no package list to extend");
  return source.replace(PACKAGES, `${PACKAGES}\n          ${STATUS}`);
}

function addRustContext(source) {
  if (source.includes(CALL)) return source;
  const anchor = /super\.onCreate\(\)/;
  if (!anchor.test(source)) throw new Error("ferryx-core: MainApplication has no super.onCreate()");
  return source.replace(anchor, (found) => `${found}\n    ${CALL}`);
}

module.exports = function withFerryxCore(config) {
  checkWebrtcPatch(webrtcRoot());
  const narrowed = withGradleProperties(config, (mod) => {
    const key = "reactNativeArchitectures";
    mod.modResults = mod.modResults.filter((item) => !(item.type === "property" && item.key === key));
    mod.modResults.push({ type: "property", key, value: ABIS });
    return mod;
  });
  // react-native-webrtc declares a screen capture service that a data channel has no use for.
  const trimmed = withAndroidManifest(narrowed, (mod) => {
    mod.modResults.manifest.$["xmlns:tools"] = "http://schemas.android.com/tools";
    const application = mod.modResults.manifest.application[0];
    const name = "com.oney.WebRTCModule.MediaProjectionService";
    application.service = (application.service ?? []).filter((item) => item.$["android:name"] !== name);
    application.service.push({ $: { "android:name": name, "tools:node": "remove" } });
    return mod;
  });
  return withMainApplication(trimmed, (mod) => {
    mod.modResults.contents = addStatusPackage(addRustContext(mod.modResults.contents));
    return mod;
  });
};
module.exports.addRustContext = addRustContext;
module.exports.addStatusPackage = addStatusPackage;
