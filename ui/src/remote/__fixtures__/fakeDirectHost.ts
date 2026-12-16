import { attachPrologue, decodeFrames, encodeFrame } from "../attachFraming";
import { createNoisePrimitives } from "../noisePrimitives";
import { decodeMuxFrame, encodeMuxFrame, MuxKind, RELAY_MUX_HELLO, RELAY_MUX_HELLO_OK } from "../tunnelMux";
import type { CreatePeerConnection } from "../webrtcCarrier";
import { concatAll, TestNoiseResponder } from "./noiseResponder";

/** Test-only RTCDataChannel: what the client sends is recorded and handed to `onSend`. */
export class FakeDataChannel extends EventTarget {
  readyState: RTCDataChannelState = "connecting";
  binaryType: BinaryType = "blob";
  bufferedAmount = 0;
  bufferedAmountLowThreshold = 0;
  readonly sent: Uint8Array[] = [];
  onSend: ((bytes: Uint8Array) => void) | null = null;

  constructor(readonly label: string, readonly ordered: boolean) {
    super();
  }

  send(data: ArrayBuffer | ArrayBufferView): void {
    if (this.readyState !== "open") throw new Error("InvalidStateError: channel not open");
    const bytes = data instanceof ArrayBuffer
      ? new Uint8Array(data.slice(0))
      : new Uint8Array(data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength));
    this.sent.push(bytes);
    this.onSend?.(bytes);
  }

  open(): void {
    this.readyState = "open";
    this.dispatchEvent(new Event("open"));
  }

  deliver(bytes: Uint8Array): void {
    this.dispatchEvent(new MessageEvent("message", { data: bytes.slice().buffer }));
  }

  close(): void {
    if (this.readyState === "closed") return;
    this.readyState = "closed";
    this.dispatchEvent(new Event("close"));
  }
}

/** Test-only RTCPeerConnection with a complete local description and settable ICE state. */
export class FakePeerConnection extends EventTarget {
  iceConnectionState: RTCIceConnectionState = "new";
  connectionState: RTCPeerConnectionState = "new";
  iceGatheringState: RTCIceGatheringState = "new";
  localDescription: RTCSessionDescriptionInit | null = null;
  remoteDescription: RTCSessionDescriptionInit | null = null;
  channel: FakeDataChannel | null = null;
  closed = false;
  onAnswer: ((peer: FakePeerConnection) => void) | null = null;

  constructor(readonly configuration: RTCConfiguration) {
    super();
  }

  createDataChannel(label: string, init?: RTCDataChannelInit): FakeDataChannel {
    this.channel = new FakeDataChannel(label, init?.ordered ?? true);
    return this.channel;
  }

  async createOffer(): Promise<RTCSessionDescriptionInit> {
    return { type: "offer", sdp: "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=fake-offer\r\n" };
  }

  async setLocalDescription(description: RTCSessionDescriptionInit): Promise<void> {
    this.localDescription = description;
    this.iceGatheringState = "complete";
  }

  async setRemoteDescription(description: RTCSessionDescriptionInit): Promise<void> {
    this.remoteDescription = description;
    this.onAnswer?.(this);
  }

  setIceState(state: RTCIceConnectionState): void {
    this.iceConnectionState = state;
    this.dispatchEvent(new Event("iceconnectionstatechange"));
  }

  close(): void {
    this.closed = true;
  }
}

export function fakePeerFactory(onCreate: (peer: FakePeerConnection) => void): CreatePeerConnection {
  return (configuration) => {
    const peer = new FakePeerConnection(configuration);
    onCreate(peer);
    return peer as unknown as RTCPeerConnection;
  };
}

export interface FakeDirectHostOptions {
  machineId: string;
  enrollmentEpoch: string;
  sessionId: string;
  keys: { privateKey: Uint8Array; publicKey: Uint8Array };
  /** Answers one HTTP/1.1 request that arrived on a mux channel with raw response text. */
  respond: (request: string) => string;
}

function sameBytes(a: Uint8Array, b: Uint8Array): boolean {
  return a.length === b.length && a.every((byte, index) => byte === b[index]);
}

/**
 * Test-only host end of the WebRTC direct path, as `webrtc_direct.rs` serves it: the Noise IK
 * responder bound to the offered session id, then FXMUX1 with one HTTP/1.1 exchange per request.
 * Replies go out in 16 KiB DataChannel messages like the host's.
 */
export class FakeDirectHost {
  readonly requests: string[] = [];
  initiatorKey: Uint8Array | null = null;
  muxed = false;
  private readonly responder: TestNoiseResponder;
  private rx: Uint8Array = new Uint8Array(0);
  private chain: Promise<void> = Promise.resolve();
  private handshaken = false;
  private readonly channels = new Map<number, Uint8Array>();
  private channel: FakeDataChannel | null = null;

  constructor(private readonly options: FakeDirectHostOptions) {
    this.responder = new TestNoiseResponder(
      createNoisePrimitives(),
      options.keys.privateKey,
      options.keys.publicKey,
      attachPrologue(options.machineId, options.sessionId, options.enrollmentEpoch),
    );
  }

  attach(channel: FakeDataChannel): void {
    this.channel = channel;
    channel.onSend = (bytes) => {
      this.chain = this.chain.then(() => this.receive(bytes));
    };
  }

  private async receive(bytes: Uint8Array): Promise<void> {
    this.rx = concatAll([this.rx, bytes]);
    const { messages, rest } = decodeFrames(this.rx);
    this.rx = new Uint8Array(rest);
    for (const message of messages) {
      if (!this.handshaken) {
        const { msg2, initiatorStaticPub } = await this.responder.accept(message, () => true);
        this.initiatorKey = initiatorStaticPub;
        this.handshaken = true;
        this.deliver(encodeFrame(msg2));
        continue;
      }
      const plaintext = await this.responder.decrypt(message);
      if (!this.muxed) {
        if (sameBytes(plaintext, RELAY_MUX_HELLO)) {
          this.muxed = true;
          await this.send(RELAY_MUX_HELLO_OK);
        }
        continue;
      }
      const frame = decodeMuxFrame(plaintext);
      if (!frame) continue;
      if (frame.kind === MuxKind.Open) {
        this.channels.set(frame.channel, new Uint8Array(0));
      } else if (frame.kind === MuxKind.Ping) {
        await this.send(encodeMuxFrame(0, MuxKind.Pong, frame.payload));
      } else if (frame.kind === MuxKind.Close) {
        this.channels.delete(frame.channel);
      } else if (frame.kind === MuxKind.Data) {
        await this.onData(frame.channel, frame.payload);
      }
    }
  }

  private async onData(channel: number, payload: Uint8Array): Promise<void> {
    const pending = this.channels.get(channel);
    if (!pending) return;
    let buffered = concatAll([pending, payload]);
    for (;;) {
      const text = new TextDecoder().decode(buffered);
      const headerEnd = text.indexOf("\r\n\r\n");
      if (headerEnd < 0) break;
      const lengthLine = text.slice(0, headerEnd).split("\r\n").find((line) => line.toLowerCase().startsWith("content-length:"));
      const bodyLength = lengthLine ? Number(lengthLine.split(":")[1].trim()) : 0;
      const total = new TextEncoder().encode(text.slice(0, headerEnd + 4)).length + bodyLength;
      if (buffered.length < total) break;
      const request = new TextDecoder().decode(buffered.subarray(0, total));
      buffered = buffered.slice(total);
      this.requests.push(request);
      await this.send(encodeMuxFrame(channel, MuxKind.Data, new TextEncoder().encode(this.options.respond(request))));
    }
    this.channels.set(channel, buffered);
  }

  private async send(plaintext: Uint8Array): Promise<void> {
    this.deliver(encodeFrame(await this.responder.encrypt(plaintext)));
  }

  private deliver(frame: Uint8Array): void {
    for (let offset = 0; offset < frame.length; offset += 16 * 1024) {
      this.channel?.deliver(frame.subarray(offset, offset + 16 * 1024));
    }
  }
}

export function httpJson(status: number, body: unknown): string {
  const json = JSON.stringify(body);
  return `HTTP/1.1 ${status} OK\r\nContent-Type: application/json\r\nContent-Length: ${new TextEncoder().encode(json).length}\r\n\r\n${json}`;
}
