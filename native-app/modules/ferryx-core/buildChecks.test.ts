import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const { checkWebrtcPatch, checkPermissions, webrtcRoot } = require("./buildChecks.js") as {
  checkWebrtcPatch(root: string): void;
  checkPermissions(dump: string): void;
  webrtcRoot(): string;
};

const FILES = [
  "src/RTCDataChannel.ts",
  "android/src/main/java/com/oney/WebRTCModule/PeerConnectionObserver.java",
  "ios/RCTWebRTC/WebRTCModule+RTCDataChannel.m",
];

test("the installed react-native-webrtc passes, and a copy missing one patched line does not", () => {
  expect(() => checkWebrtcPatch(webrtcRoot())).not.toThrow();
  for (const broken of FILES) {
    const copy = mkdtempSync(join(tmpdir(), "webrtc-"));
    for (const file of FILES) {
      mkdirSync(join(copy, dirname(file)), { recursive: true });
      cpSync(join(webrtcRoot(), file), join(copy, file));
    }
    writeFileSync(join(copy, broken), readFileSync(join(copy, broken), "utf8").replace(/bufferedAmount|send\(buffer\)\)|sendData:buffer\]\)/g, "x"));
    expect(() => checkWebrtcPatch(copy)).toThrow("not patched");
    rmSync(copy, { recursive: true });
  }
});

test("an APK needs the network permissions and must not ask for the rest", () => {
  const dump = (...names: string[]) => names.map((name) => `uses-permission: name='android.permission.${name}'`).join("\n");
  expect(() => checkPermissions(dump("INTERNET", "ACCESS_NETWORK_STATE", "WAKE_LOCK"))).not.toThrow();
  expect(() => checkPermissions(dump("INTERNET"))).toThrow("missing android.permission.ACCESS_NETWORK_STATE");
  expect(() => checkPermissions(dump("INTERNET", "ACCESS_NETWORK_STATE", "CAMERA"))).toThrow("forbidden android.permission.CAMERA");
});
