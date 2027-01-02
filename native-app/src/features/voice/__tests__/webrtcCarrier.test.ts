import type { RandomBytesProvider } from "../clock";
import {
  CARRIER_CLOSE_CODE,
  DATA_CHANNEL_CHUNK_BYTES,
  DATA_CHANNEL_HIGH_WATER_BYTES,
  DATA_CHANNEL_LABEL,
  DATA_CHANNEL_LOW_WATER_BYTES,
  ICE_GATHER_BUDGET_MS,
  WEBRTC_OFFER_PATH,
  createSessionNonce,
  encodeBase64Url,
  isWebRtcAvailable,
  mapOfferRefusalReason,
  negotiateWebRtcCarrier,
  parseWebRtcAnswer,
  sliceFrameChunks,
} from "../webrtcCarrier";
import {
  DirectPathError,
  type CarrierCloseEvent,
  type DataChannelLike,
  type DataChannelReadyStateLike,
  type FetchLikeRequest,
  type FetchLikeResponse,
  type IceConnectionStateLike,
  type IceGatheringStateLike,
  type PeerConnectionFactory,
  type PeerConnectionLike,
  type PeerConnectionStateLike,
  type RelayFetchTransport,
  type SessionDescriptionInitLike,
} from "../webrtcCarrierTypes";
import { FakeClock } from "./fakeClock";

class FakeDataChannel implements DataChannelLike {
  readonly label: string;
  readyState: DataChannelReadyStateLike = "connecting";
  binaryType = "";
  bufferedAmount = 0;
  bufferedAmountLowThreshold = 0;
  onopen: (() => void) | null = null;
  onmessage: ((event: { readonly data: ArrayBuffer | Uint8Array }) => void) | null =
    null;
  onerror: ((event: unknown) => void) | null = null;
  onclose: (() => void) | null = null;
  onbufferedamountlow: (() => void) | null = null;

  readonly sentChunks: Uint8Array[] = [];
  closeCalls = 0;

  constructor(label: string) {
    this.label = label;
  }

  send(data: ArrayBuffer | Uint8Array): void {
    const bytes = data instanceof Uint8Array ? new Uint8Array(data) : new Uint8Array(data);
    this.sentChunks.push(bytes);
    this.bufferedAmount += bytes.length;
  }

  close(): void {
    this.closeCalls += 1;
    this.readyState = "closed";
  }

  triggerOpen(): void {
    this.readyState = "open";
    this.onopen?.();
  }

  triggerMessage(data: Uint8Array): void {
    this.onmessage?.({ data });
  }

  triggerClose(): void {
    this.readyState = "closed";
    this.onclose?.();
  }

  drainTo(bytes: number): void {
    this.bufferedAmount = bytes;
    if (this.bufferedAmount <= this.bufferedAmountLowThreshold) {
      this.onbufferedamountlow?.();
    }
  }
}

class FakePeerConnection implements PeerConnectionLike {
  iceGatheringState: IceGatheringStateLike = "new";
  iceConnectionState: IceConnectionStateLike = "new";
  connectionState: PeerConnectionStateLike = "new";
  localDescription: SessionDescriptionInitLike | null = null;
  remoteDescription: SessionDescriptionInitLike | null = null;

  onicegatheringstatechange: (() => void) | null = null;
  oniceconnectionstatechange: (() => void) | null = null;
  onconnectionstatechange: (() => void) | null = null;

  readonly steps: string[] = [];
  channel: FakeDataChannel | null = null;
  closeCalls = 0;

  createDataChannel(label: string, init: { readonly ordered: boolean }): DataChannelLike {
    this.steps.push(`createDataChannel:${label}:${init.ordered}`);
    this.channel = new FakeDataChannel(label);
    return this.channel;
  }

  async createOffer(): Promise<SessionDescriptionInitLike> {
    this.steps.push("createOffer");
    return { type: "offer", sdp: "v=0\r\no=local-offer" };
  }

  async setLocalDescription(desc: SessionDescriptionInitLike): Promise<void> {
    this.steps.push("setLocalDescription");
    this.localDescription = desc;
  }

  async setRemoteDescription(desc: SessionDescriptionInitLike): Promise<void> {
    this.steps.push("setRemoteDescription");
    this.remoteDescription = desc;
  }

  close(): void {
    this.closeCalls += 1;
    this.connectionState = "closed";
    this.iceConnectionState = "closed";
  }

  setIceGatheringComplete(): void {
    this.iceGatheringState = "complete";
    this.onicegatheringstatechange?.();
  }

  setIceConnectionState(state: IceConnectionStateLike): void {
    this.iceConnectionState = state;
    this.oniceconnectionstatechange?.();
  }

  setConnectionState(state: PeerConnectionStateLike): void {
    this.connectionState = state;
    this.onconnectionstatechange?.();
  }
}

const FIXED_RANDOM: RandomBytesProvider = {
  getRandomBytes: (length) => {
    const out = new Uint8Array(length);
    for (let i = 0; i < length; i += 1) {
      out[i] = i + 1;
    }
    return out;
  },
};

describe("webrtcCarrier pure helpers", () => {
  it("detects WebRTC availability", () => {
    expect(isWebRtcAvailable({ RTCPeerConnection: function Mock() {} })).toBe(true);
    expect(isWebRtcAvailable({})).toBe(false);
  });

  it("encodes 16-byte sessionNonce as base64url without padding", () => {
    const nonce = createSessionNonce(FIXED_RANDOM);
    expect(nonce).not.toContain("=");
    expect(nonce).not.toContain("+");
    expect(nonce).not.toContain("/");
    expect(nonce).toHaveLength(22);
    expect(encodeBase64Url(new Uint8Array([0xfb, 0xff]))).toBe("-_8");
  });

  it("maps offer refusal reasons according to contract precedence", () => {
    expect(
      mapOfferRefusalReason(503, { details: { reason: "udp_blocked" } }),
    ).toBe("udp_blocked");
    expect(mapOfferRefusalReason(429, {})).toBe("capacity");
    expect(mapOfferRefusalReason(500, { code: "CAPACITY_EXCEEDED" })).toBe("capacity");
    expect(mapOfferRefusalReason(402, {})).toBe("suspended");
    expect(mapOfferRefusalReason(403, { code: "REMOTE_SUSPENDED" })).toBe("suspended");
    expect(mapOfferRefusalReason(500, { code: "OTHER" })).toBe("offer_refused");
  });

  it("validates WebRtcAnswer and rejects malformed responses", () => {
    expect(
      parseWebRtcAnswer({ sdp: "v=0", sessionId: "fxw1|abc" }),
    ).toEqual({ sdp: "v=0", sessionId: "fxw1|abc" });

    expect(() => parseWebRtcAnswer({ sdp: "", sessionId: "fxw1|abc" })).toThrow(
      DirectPathError,
    );
    expect(() => parseWebRtcAnswer({ sdp: "v=0" })).toThrow(DirectPathError);
  });

  it("slices frames into 16 KiB chunks with zero byteOffset and preserves zero-byte frames", () => {
    expect(sliceFrameChunks(new Uint8Array(0))).toHaveLength(1);
    expect(sliceFrameChunks(new Uint8Array(0))[0]?.length).toBe(0);

    const large = new Uint8Array(DATA_CHANNEL_CHUNK_BYTES * 2 + 10);
    const chunks = sliceFrameChunks(large);
    expect(chunks.map((c) => c.length)).toEqual([
      DATA_CHANNEL_CHUNK_BYTES,
      DATA_CHANNEL_CHUNK_BYTES,
      10,
    ]);
    for (const chunk of chunks) {
      expect(chunk.byteOffset).toBe(0);
      expect(chunk.buffer.byteLength).toBe(chunk.byteLength);
    }
  });
});

describe("negotiateWebRtcCarrier & DirectWebRtcCarrier", () => {
  function createHarness(options?: {
    fetchImpl?: (path: string, init: FetchLikeRequest) => Promise<FetchLikeResponse>;
    iceImmediateComplete?: boolean;
  }) {
    const clock = new FakeClock();
    const peer = new FakePeerConnection();
    if (options?.iceImmediateComplete) {
      peer.iceGatheringState = "complete";
    }
    const peerFactory: PeerConnectionFactory = {
      create: () => peer,
    };
    const fetchCalls: Array<{ path: string; init: FetchLikeRequest }> = [];
    const transport: RelayFetchTransport = {
      fetchLike: async (path, init) => {
        peer.steps.push("signal");
        fetchCalls.push({ path, init });
        if (options?.fetchImpl) {
          return options.fetchImpl(path, init);
        }
        return {
          status: 200,
          json: async () => ({ sdp: "v=0\r\no=remote-answer", sessionId: "fxw1|123" }),
        };
      },
    };

    return { clock, peer, peerFactory, transport, fetchCalls };
  }

  it("executes negotiation in contract order and respects ICE gather budget", async () => {
    const { clock, peer, peerFactory, transport, fetchCalls } = createHarness();

    const promise = negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok-123",
      iceServers: [{ urls: "stun:stun.example.net:3478" }],
    });

    await Promise.resolve();
    await Promise.resolve();
    // Still waiting for ICE gathering budget.
    expect(fetchCalls).toHaveLength(0);

    clock.advanceBy(ICE_GATHER_BUDGET_MS);
    const carrier = await promise;

    expect(carrier.sessionId).toBe("fxw1|123");
    expect(peer.steps).toEqual([
      `createDataChannel:${DATA_CHANNEL_LABEL}:true`,
      "createOffer",
      "setLocalDescription",
      "signal",
      "setRemoteDescription",
    ]);
    expect(peer.channel?.binaryType).toBe("arraybuffer");
    expect(fetchCalls[0]?.path).toBe(WEBRTC_OFFER_PATH);
    expect(fetchCalls[0]?.init.headers).toEqual({
      Authorization: "Bearer tok-123",
      "Content-Type": "application/json",
    });
  });

  it("aborts and cleans up peer on offer timeout via injected clock", async () => {
    let markFetchStarted: () => void = () => {
      throw new Error("Expected fetchStarted promise to initialize");
    };
    const fetchStarted = new Promise<void>((resolve) => {
      markFetchStarted = resolve;
    });
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
      fetchImpl: () => {
        markFetchStarted();
        return new Promise(() => undefined);
      },
    });

    const promise = negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      offerTimeoutMs: 4_000,
    });

    await fetchStarted;
    clock.advanceBy(4_000);

    await expect(promise).rejects.toMatchObject({
      reason: "offer_refused",
    });
    expect(peer.closeCalls).toBe(1);
    expect(peer.channel?.closeCalls).toBe(1);
  });

  it("buffers open and message events arriving before listen() is attached", async () => {
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
    });
    const carrier = await negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
    });

    peer.channel?.triggerOpen();
    peer.channel?.triggerMessage(new Uint8Array([1, 2, 3]));

    const received: string[] = [];
    carrier.listen({
      open: () => received.push("open"),
      message: (data) => received.push(`msg:${Array.from(data).join(",")}`),
      error: () => received.push("error"),
      close: () => received.push("close"),
    });

    expect(received).toEqual(["open", "msg:1,2,3"]);
  });

  it("allows ICE disconnected recovery within grace window and closes on expiry", async () => {
    const closedReasons: string[] = [];
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
    });
    const carrier = await negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      iceDisconnectedGraceMs: 5_000,
      onClosed: (reason) => closedReasons.push(reason),
    });
    peer.channel?.triggerOpen();

    // Brief disconnect that recovers within grace period.
    peer.setIceConnectionState("disconnected");
    expect(carrier.getState().lifecycle).toBe("ice_disconnected_grace");
    clock.advanceBy(3_000);
    peer.setIceConnectionState("connected");
    clock.advanceBy(5_000);
    expect(closedReasons).toEqual([]);
    expect(carrier.getState().lifecycle).toBe("open");

    // Sustained disconnect that exceeds grace period.
    peer.setIceConnectionState("disconnected");
    clock.advanceBy(5_000);
    expect(closedReasons).toEqual(["ice_disconnected"]);
    expect(carrier.getState().lifecycle).toBe("closed");
  });

  it("enforces high-water/low-water backpressure and queues frames before open", async () => {
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
    });
    const carrier = await negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
    });

    // Send while still connecting -> queued FIFO until open.
    const queuedSend = carrier.send(new Uint8Array([9, 8]));
    expect(carrier.getState().pendingOutboundCount).toBe(1);
    peer.channel?.triggerOpen();
    await queuedSend;
    expect(peer.channel?.sentChunks).toHaveLength(1);
    expect(Array.from(peer.channel!.sentChunks[0]!)).toEqual([9, 8]);

    // Backpressure: simulate high water reached.
    peer.channel!.bufferedAmount = DATA_CHANNEL_HIGH_WATER_BYTES;
    let sendFinished = false;
    const backpressured = carrier.send(new Uint8Array([7])).then(() => {
      sendFinished = true;
    });
    await Promise.resolve();
    expect(sendFinished).toBe(false);

    peer.channel!.drainTo(DATA_CHANNEL_LOW_WATER_BYTES);
    await backpressured;
    expect(sendFinished).toBe(true);
  });

  it("runs finish() at most once with code 1006 and wasClean false", async () => {
    const closeEvents: CarrierCloseEvent[] = [];
    const onClosedReasons: string[] = [];
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
    });
    const carrier = await negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      onClosed: (reason) => onClosedReasons.push(reason),
    });

    carrier.listen({
      open: () => undefined,
      message: () => undefined,
      error: () => undefined,
      close: (ev) => closeEvents.push(ev),
    });

    peer.setIceConnectionState("failed");
    peer.channel?.triggerClose();
    carrier.close("channel_closed");

    expect(onClosedReasons).toEqual(["ice_failed"]);
    expect(closeEvents).toEqual([
      { code: CARRIER_CLOSE_CODE, wasClean: false, reason: "ice_failed" },
    ]);
  });

  it("serializes concurrent and queued sends without interleaving chunks under backpressure", async () => {
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
    });
    const carrier = await negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
    });

    const frame1 = new Uint8Array(DATA_CHANNEL_CHUNK_BYTES * 2).fill(1);
    const frame2 = new Uint8Array(DATA_CHANNEL_CHUNK_BYTES).fill(2);
    const frame3 = new Uint8Array(DATA_CHANNEL_CHUNK_BYTES).fill(3);

    // Queue frame1 and frame2 while connecting, then pause frame1 on backpressure after open.
    const p1 = carrier.send(frame1);
    const p2 = carrier.send(frame2);

    peer.channel!.bufferedAmount = DATA_CHANNEL_HIGH_WATER_BYTES - DATA_CHANNEL_CHUNK_BYTES;
    peer.channel!.triggerOpen();
    await Promise.resolve();

    // frame1 sent 1 chunk and is now paused; send frame3 while channel is open.
    const p3 = carrier.send(frame3);
    await Promise.resolve();

    peer.channel!.drainTo(DATA_CHANNEL_LOW_WATER_BYTES);
    await Promise.all([p1, p2, p3]);

    expect(peer.channel!.sentChunks.map((c) => c[0])).toEqual([1, 1, 2, 3]);
  });

  it("closes carrier on ICE closed, stalled checking after disconnect, or pre-failed peer at construction", async () => {
    const stalledReasons: string[] = [];
    const h1 = createHarness({ iceImmediateComplete: true });
    const c1 = await negotiateWebRtcCarrier({
      peerFactory: h1.peerFactory,
      transport: h1.transport,
      clock: h1.clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      iceDisconnectedGraceMs: 5_000,
      onClosed: (reason) => stalledReasons.push(reason),
    });
    h1.peer.channel?.triggerOpen();
    h1.peer.setIceConnectionState("disconnected");
    h1.peer.setIceConnectionState("checking");
    h1.clock.advanceBy(5_000);
    expect(stalledReasons).toEqual(["ice_disconnected"]);
    expect(c1.getState().lifecycle).toBe("closed");

    const closedReasons: string[] = [];
    const h2 = createHarness({ iceImmediateComplete: true });
    const c2 = await negotiateWebRtcCarrier({
      peerFactory: h2.peerFactory,
      transport: h2.transport,
      clock: h2.clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      onClosed: (reason) => closedReasons.push(reason),
    });
    h2.peer.channel?.triggerOpen();
    h2.peer.setIceConnectionState("closed");
    expect(closedReasons).toEqual(["channel_closed"]);
    expect(c2.getState().lifecycle).toBe("closed");

    const preFailedReasons: string[] = [];
    const h3 = createHarness({ iceImmediateComplete: true });
    h3.peer.connectionState = "failed";
    const c3 = await negotiateWebRtcCarrier({
      peerFactory: h3.peerFactory,
      transport: h3.transport,
      clock: h3.clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      onClosed: (reason) => preFailedReasons.push(reason),
    });
    expect(preFailedReasons).toEqual(["ice_failed"]);
    expect(c3.getState().lifecycle).toBe("closed");
  });

  it("aborts negotiation during ICE gathering or setRemoteDescription and cleans up peer", async () => {
    const h1 = createHarness({ iceImmediateComplete: false });
    const abort1 = new AbortController();
    const p1 = negotiateWebRtcCarrier({
      peerFactory: h1.peerFactory,
      transport: h1.transport,
      clock: h1.clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      signal: abort1.signal,
    });
    await Promise.resolve();
    await Promise.resolve();
    abort1.abort();
    await expect(p1).rejects.toMatchObject({ reason: "offer_refused" });
    expect(h1.peer.closeCalls).toBe(1);
    expect(h1.peer.channel?.closeCalls).toBe(1);

    const h2 = createHarness({ iceImmediateComplete: true });
    const abort2 = new AbortController();
    let releaseRemote: () => void = () => undefined;
    h2.peer.setRemoteDescription = async (desc) => {
      h2.peer.remoteDescription = desc;
      await new Promise<void>((resolve) => {
        releaseRemote = resolve;
      });
    };
    const p2 = negotiateWebRtcCarrier({
      peerFactory: h2.peerFactory,
      transport: h2.transport,
      clock: h2.clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
      signal: abort2.signal,
    });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    abort2.abort();
    releaseRemote();
    await expect(p2).rejects.toMatchObject({ reason: "offer_refused" });
    expect(h2.peer.closeCalls).toBe(1);
    expect(h2.peer.channel?.closeCalls).toBe(1);
  });

  it("emits an error instead of a 0-byte frame on non-binary DataChannel messages", async () => {
    const { clock, peer, peerFactory, transport } = createHarness({
      iceImmediateComplete: true,
    });
    const carrier = await negotiateWebRtcCarrier({
      peerFactory,
      transport,
      clock,
      random: FIXED_RANDOM,
      deviceToken: "tok",
      iceServers: [],
    });

    const messages: Uint8Array[] = [];
    const errors: unknown[] = [];
    carrier.listen({
      open: () => undefined,
      message: (data) => messages.push(data),
      error: (err) => errors.push(err),
      close: () => undefined,
    });

    peer.channel?.onmessage?.({
      data: "unexpected-text" as unknown as ArrayBuffer,
    });

    expect(messages).toHaveLength(0);
    expect(errors).toHaveLength(1);
    expect(errors[0]).toBeInstanceOf(DirectPathError);
  });
});
