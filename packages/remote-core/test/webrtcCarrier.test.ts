import { negotiateWebRtcCarrier, type DataChannelPort, type PeerConnectionPort, type WebRtcOffer } from "../src/webrtcCarrier";
import { manualClock } from "./manualClock";

function fakePeer() {
  const channel: DataChannelPort = {
    binaryType: "blob",
    bufferedAmountLowThreshold: 0,
    bufferedAmount: 0,
    readyState: "connecting",
    addEventListener() {},
    send() {},
    close() {},
  };
  let gathering!: () => void;
  const waiting = new Promise<void>((resolve) => {
    gathering = resolve;
  });
  let closed = false;
  const peer: PeerConnectionPort = {
    iceConnectionState: "new",
    connectionState: "new",
    iceGatheringState: "gathering",
    localDescription: { sdp: "local-sdp" },
    addEventListener(type) {
      if (type === "icegatheringstatechange") gathering();
    },
    removeEventListener() {},
    createDataChannel: () => channel,
    createOffer: async () => ({ type: "offer", sdp: "local-sdp" }),
    async setLocalDescription() {},
    async setRemoteDescription() {},
    close() {
      closed = true;
    },
  };
  return { peer, waiting, isClosed: () => closed };
}

describe("WebRTC signalling ports", () => {
  it("offers what was gathered when the budget ends, with a nonce from the random port", async () => {
    const clock = manualClock();
    const { peer, waiting } = fakePeer();
    const offers: WebRtcOffer[] = [];
    const negotiating = negotiateWebRtcCarrier({
      iceServers: [],
      createPeerConnection: () => peer,
      random: { randomBytes: (length) => new Uint8Array(length).fill(0xff) },
      clock,
      gatherBudgetMs: 1_500,
      signal: async (offer) => {
        offers.push(offer);
        return { sdp: "answer-sdp", sessionId: "fxw1|1" };
      },
    });
    await waiting;
    expect(offers).toEqual([]);
    clock.advance(1_500);
    expect((await negotiating).sessionId).toBe("fxw1|1");
    expect(offers).toEqual([{ sdp: "local-sdp", sessionNonce: "_____________________w" }]);
  });

  it("closes the peer when the offer is refused", async () => {
    const { peer, waiting, isClosed } = fakePeer();
    const clock = manualClock();
    const negotiating = negotiateWebRtcCarrier({
      iceServers: [],
      createPeerConnection: () => peer,
      random: { randomBytes: (length) => new Uint8Array(length) },
      clock,
      signal: async () => {
        throw new Error("refused");
      },
    });
    await waiting;
    clock.advance(1_500);
    await expect(negotiating).rejects.toThrow("refused");
    expect(isClosed()).toBe(true);
  });
});
