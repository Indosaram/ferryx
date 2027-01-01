// react-native-webrtc is patched (native-app/patches). An upgrade that drops the patch fails here.
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";

import { dataChannelCarrier } from "../../../../packages/remote-core/src/webrtcCarrier";
import { byteCarrier } from "./remoteCore";

const mockListeners = new Map<string, (event: object) => void>();
const mockSend = jest.fn();
jest.mock("react-native", () => ({
  NativeModules: {
    WebRTCModule: {
      dataChannelSend: (_: number, __: string, data: string) => mockSend(data),
      dataChannelDispose: () => {},
    },
  },
}));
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

test("a stalled link holds the writer below libwebrtc's queue limit", async () => {
  const LIMIT = 16 * 1024 * 1024;
  const RTCDataChannel = require("react-native-webrtc/src/RTCDataChannel").default;
  const channel = new RTCDataChannel({ peerConnectionId: 1, reactTag: "s", label: "l", id: 2, readyState: "open" });
  const state = (next: string) => mockListeners.get("dataChannelStateChanged")!({ reactTag: "s", state: next, id: 2 });
  let queued = 0;
  let peak = 0;
  let overflowed = false;
  mockSend.mockImplementation((data: string) => {
    const size = Buffer.from(data, "base64").length;
    // libwebrtc closes a channel whose queue would pass its limit.
    if (queued + size > LIMIT) {
      overflowed = true;
      return state("closed");
    }
    queued += size;
    peak = Math.max(peak, queued);
  });
  const bytes = byteCarrier(dataChannelCarrier(channel));
  let sent = 0;
  const writing = (async () => {
    for (; sent < 32; sent += 1) await bytes.send(new ArrayBuffer(1024 * 1024));
  })();
  const turns = async () => {
    for (let turn = 0; turn < 100; turn += 1) await Promise.resolve();
  };
  await turns();
  expect(overflowed).toBe(false);
  expect(sent).toBeLessThan(3);
  while (sent < 32) {
    const took = queued;
    queued = 0;
    mockListeners.get("dataChannelDidChangeBufferedAmount")!({ reactTag: "s", bufferedAmount: took });
    await turns();
    expect(overflowed).toBe(false);
  }
  await writing;
  expect(peak).toBeLessThan(3 * 1024 * 1024);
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
