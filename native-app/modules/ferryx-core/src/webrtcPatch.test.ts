// react-native-webrtc is patched (native-app/patches). An upgrade that drops the patch fails here.
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";

const mockListeners = new Map<string, (event: object) => void>();
jest.mock("react-native", () => ({ NativeModules: { WebRTCModule: { dataChannelSend: () => {} } } }));
jest.mock("react-native-webrtc/src/EventEmitter", () => ({
  addListener: (_: unknown, name: string, listener: (event: object) => void) => mockListeners.set(name, listener),
  removeListener: () => {},
}));

const root = dirname(require.resolve("react-native-webrtc/package.json"));

test("bufferedAmount counts what was sent and not yet taken by the link", () => {
  const RTCDataChannel = require("react-native-webrtc/src/RTCDataChannel").default;
  const channel = new RTCDataChannel({ peerConnectionId: 1, reactTag: "c", label: "l", id: 1 });
  channel.bufferedAmountLowThreshold = 5;
  let lows = 0;
  channel.addEventListener("bufferedamountlow", () => (lows += 1));
  const took = (amount: number) =>
    mockListeners.get("dataChannelDidChangeBufferedAmount")!({ reactTag: "c", bufferedAmount: amount });
  channel.send(new Uint8Array(100));
  expect(channel.bufferedAmount).toBe(100);
  took(40); // libwebrtc reports the bytes it sent, not the bytes left
  expect([channel.bufferedAmount, lows]).toEqual([60, 0]);
  took(60);
  expect([channel.bufferedAmount, lows]).toEqual([0, 1]);
});

test("a send the native queue refuses closes the channel on both platforms", () => {
  const native = (path: string) => readFileSync(join(root, path), "utf8");
  expect(native("android/src/main/java/com/oney/WebRTCModule/PeerConnectionObserver.java")).toMatch(
    /if \(!dcw\.getDataChannel\(\)\.send\(buffer\)\)[\s{]*dcw\.getDataChannel\(\)\.close\(\)/,
  );
  expect(native("ios/RCTWebRTC/WebRTCModule+RTCDataChannel.m")).toMatch(
    /if \(!\[dcw\.channel sendData:buffer\]\)[\s{]*\[dcw\.channel close\]/,
  );
});
