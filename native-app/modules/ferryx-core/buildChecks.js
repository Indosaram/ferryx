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

/** The permissions an APK asks for, from the output of `aapt2 dump permissions`. */
const apkPermissions = (dump) => [...dump.matchAll(/^uses-permission: name='([^']+)'/gm)].map((match) => match[1]);

/** The fields of one protobuf message: [number, bytes] for each length-delimited one. */
function* fields(message) {
  let at = 0;
  const varint = () => {
    let value = 0;
    for (let scale = 1; ; scale *= 128) {
      const byte = message[at++];
      value += (byte & 0x7f) * scale;
      if (byte < 0x80) return value;
    }
  };
  while (at < message.length) {
    const key = varint();
    const type = key % 8;
    if (type === 2) {
      const length = varint();
      yield [Math.floor(key / 8), message.subarray(at, (at += length))];
    } else if (type === 0) varint();
    else at += type === 5 ? 4 : 8;
  }
}
const field = (message, number) => [...fields(message)].filter(([found]) => found === number).map(([, bytes]) => bytes);

/**
 * The permissions an AAB asks for. Its manifest is an aapt.pb.XmlNode (element 1), whose XmlElement
 * has name 3, attribute 4 (name 2, value 3) and child 5.
 */
function aabPermissions(manifest) {
  const root = field(manifest, 1)[0];
  if (!root) throw new Error("ferryx-core: the AAB manifest holds no element");
  return field(root, 5)
    .flatMap((child) => field(child, 1))
    .filter((element) => String(field(element, 3)[0]).startsWith("uses-permission"))
    .flatMap((element) => field(element, 4))
    .filter((attribute) => String(field(attribute, 2)[0]) === "name")
    .map((attribute) => String(field(attribute, 3)[0]));
}

async function checkAab(file) {
  const { zipEntries } = await import("../../scripts/release/inspect.mjs");
  for (const [name, content] of zipEntries(readFileSync(file))) {
    if (name === "base/manifest/AndroidManifest.xml") return checkPermissions(aabPermissions(content));
  }
  throw new Error(`ferryx-core: ${file} has no base manifest`);
}

function checkPermissions(names) {
  const used = new Set(names);
  const wrong = [
    ...REQUIRED.filter((name) => !used.has(name)).map((name) => `missing ${name}`),
    ...FORBIDDEN.filter((name) => used.has(name)).map((name) => `forbidden ${name}`),
  ];
  if (wrong.length > 0) throw new Error(`ferryx-core: app permissions: ${wrong.join(", ")}`);
}

const NO_ARG_INIT = /\bvoid <init>\(\).* -> <init>$/;
const WORKER_INIT = /\bvoid <init>\(android\.content\.Context,\s*androidx\.work\.WorkerParameters\).* -> <init>$/;
const NON_STARTUP_INITIALIZERS = new Set([
  "androidx.startup.Initializer",
  "androidx.startup.AppInitializer",
  "androidx.lifecycle.viewmodel.ViewModelInitializer",
]);

function requiredConstructor(className) {
  if (className.includes("$")) return null;
  if (/^com\.google\.(?:mlkit|firebase)\..*Registrar$/.test(className) && className !== "com.google.firebase.components.ComponentRegistrar") {
    return NO_ARG_INIT;
  }
  if (/Database_Impl$/.test(className)) return NO_ARG_INIT;
  if (/^(?:androidx|com\.ferryx)\..*Initializer$/.test(className) && !NON_STARTUP_INITIALIZERS.has(className)) {
    return NO_ARG_INIT;
  }
  if (/^(?:androidx\.work|com\.ferryx)\..*Worker$/.test(className)) return WORKER_INIT;
  return null;
}

/**
 * Libraries and AndroidX create registrars, Room databases, startup initializers and WorkManager
 * workers by name, which R8 does not see. Reads the map of what it kept.
 */
function checkRegistrars(mapping) {
  let current = null;
  let pattern = null;
  const constructors = new Map();
  for (const rawLine of mapping.split("\n")) {
    const line = rawLine.replace(/\r$/, "");
    if (/^\S.* -> .*:$/.test(line)) {
      const name = line.slice(0, line.indexOf(" -> "));
      pattern = requiredConstructor(name);
      current = pattern ? name : null;
      if (current && !constructors.has(current)) constructors.set(current, false);
    } else if (current && pattern.test(line)) {
      constructors.set(current, true);
    }
  }
  if (constructors.size === 0) throw new Error("no registrar of ML Kit in the map");
  const missing = [...constructors].filter(([, kept]) => !kept).map(([name]) => name);
  if (missing.length > 0) throw new Error(`${missing.join(", ")} lost its constructor`);
}

const webrtcRoot = () => require("node:path").dirname(require.resolve("react-native-webrtc/package.json"));

module.exports = { checkRegistrars, checkWebrtcPatch, checkPermissions, apkPermissions, aabPermissions, checkAab, webrtcRoot };

if (require.main === module) {
  const [what, file] = process.argv.slice(2);
  if (what === "patch") checkWebrtcPatch(webrtcRoot());
  else if (what === "permissions") checkPermissions(apkPermissions(readFileSync(0, "utf8")));
  else if (what === "registrars" && file) checkRegistrars(readFileSync(file, "utf8"));
  else if (what === "aab" && file) {
    checkAab(file).catch((error) => {
      console.error(error.message);
      process.exit(1);
    });
  } else throw new Error("usage: buildChecks.js <patch | permissions | registrars file | aab file>");
}
