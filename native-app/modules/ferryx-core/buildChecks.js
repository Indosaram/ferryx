// What a build of this app must hold. The config plugin checks the patch on every prebuild, and
// scripts/build-release.sh checks the patch before it builds and the permissions of the APK after.
const { readFileSync } = require("node:fs");
const { join } = require("node:path");

/** Lines of patches/react-native-webrtc: without them a data channel loses backpressure. */
const PATCHED = {
  "src/RTCDataChannel.ts": [
    "this._bufferedAmount += (data as Uint8Array).byteLength;",
    "this._bufferedAmount = Math.max(0, before - ev.bufferedAmount);",
  ],
  "android/src/main/java/com/oney/WebRTCModule/PeerConnectionObserver.java": ["if (!dcw.getDataChannel().send(buffer)) {"],
  "ios/RCTWebRTC/WebRTCModule+RTCDataChannel.m": ["if (![dcw.channel sendData:buffer]) {"],
};

const permission = (name) => `android.permission.${name}`;
// libwebrtc's network monitor throws SecurityException without the network state, killing the app.
const REQUIRED = ["INTERNET", "ACCESS_NETWORK_STATE"].map(permission);
const FORBIDDEN = [
  "CAMERA",
  "RECORD_AUDIO",
  "MODIFY_AUDIO_SETTINGS",
  "SYSTEM_ALERT_WINDOW",
  "BLUETOOTH",
  "BLUETOOTH_ADMIN",
  "BLUETOOTH_CONNECT",
  "FOREGROUND_SERVICE_MEDIA_PROJECTION",
].map(permission);

function checkWebrtcPatch(root) {
  for (const [file, lines] of Object.entries(PATCHED)) {
    const source = readFileSync(join(root, file), "utf8");
    for (const line of lines) {
      if (!source.includes(line)) throw new Error(`ferryx-core: react-native-webrtc is not patched (${file}); run bun install`);
    }
  }
}

/** `dump` is the output of `aapt2 dump permissions`. */
function checkPermissions(dump) {
  const used = new Set([...dump.matchAll(/^uses-permission: name='([^']+)'/gm)].map((match) => match[1]));
  const wrong = [
    ...REQUIRED.filter((name) => !used.has(name)).map((name) => `missing ${name}`),
    ...FORBIDDEN.filter((name) => used.has(name)).map((name) => `forbidden ${name}`),
  ];
  if (wrong.length > 0) throw new Error(`ferryx-core: APK permissions: ${wrong.join(", ")}`);
}

const webrtcRoot = () => require("node:path").dirname(require.resolve("react-native-webrtc/package.json"));

module.exports = { checkWebrtcPatch, checkPermissions, webrtcRoot, REQUIRED, FORBIDDEN };

if (require.main === module) {
  const [what] = process.argv.slice(2);
  if (what === "patch") checkWebrtcPatch(webrtcRoot());
  else if (what === "permissions") checkPermissions(readFileSync(0, "utf8"));
  else throw new Error("usage: buildChecks.js <patch|permissions>");
}
