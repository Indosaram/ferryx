import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const { checkRegistrars, checkWebrtcPatch, checkPermissions, apkPermissions, aabPermissions, webrtcRoot } = require("./buildChecks.js") as {
  checkRegistrars(mapping: string): void;
  checkWebrtcPatch(root: string): void;
  checkPermissions(names: string[]): void;
  apkPermissions(dump: string): string[];
  aabPermissions(manifest: Uint8Array): string[];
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

test("what Google's libraries create by name keeps its constructor", () => {
  const registrar = "com.google.mlkit.common.internal.CommonComponentRegistrar";
  const mapping = (...members: string[]) => ["# compiler: R8", `${registrar} -> ${registrar}:`, ...members, "com.example.Other -> a.b:", "    1:1:void <init>():5:5 -> <init>"].join("\n");
  expect(() => checkRegistrars(mapping("    1:2:void <init>():9:9 -> <init>", "    1:3:java.util.List getComponents():10:12 -> getComponents"))).not.toThrow();
  expect(() => checkRegistrars(mapping("    1:3:java.util.List getComponents():10:12 -> getComponents"))).toThrow(`${registrar} lost its constructor`);
  expect(() => checkRegistrars("com.example.Other -> a.b:")).toThrow("no registrar");
});

test("an APK needs the network permissions and must not ask for the rest", () => {
  const dump = (...names: string[]) =>
    apkPermissions(names.map((name) => `uses-permission: name='android.permission.${name}'`).join("\n"));
  expect(() => checkPermissions(dump("INTERNET", "ACCESS_NETWORK_STATE", "WAKE_LOCK"))).not.toThrow();
  expect(() => checkPermissions(dump("INTERNET"))).toThrow("missing android.permission.ACCESS_NETWORK_STATE");
  expect(() => checkPermissions(dump("INTERNET", "ACCESS_NETWORK_STATE", "CAMERA"))).toThrow("forbidden android.permission.CAMERA");
});

test("an AAB's permissions are read from its protobuf manifest", () => {
  // A length-delimited field; every payload here is shorter than 128 bytes.
  const part = (number: number, ...payload: (Buffer | string)[]) => {
    const body = Buffer.concat(payload.map((piece) => Buffer.from(piece)));
    return Buffer.concat([Buffer.from([(number << 3) | 2, body.length]), body]);
  };
  const uses = (name: string) => part(5, part(1, part(3, "uses-permission"), part(4, part(2, "name"), part(3, name))));
  const manifest = part(1, part(3, "manifest"), uses("a.INTERNET"), uses("a.CAMERA"), part(5, part(1, part(3, "application"))));
  expect(aabPermissions(manifest)).toEqual(["a.INTERNET", "a.CAMERA"]);
});
