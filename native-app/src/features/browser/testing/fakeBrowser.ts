import { FakeSocket } from "../../../connection/testing/fakes";
import type { Frame, FrameMetadata } from "../reference";
import { encodeFrame } from "./encode";

const EPOCHS = { browserInstanceId: "i1", browserServiceEpoch: "1", desktopEpoch: "1" };
const COMMANDS = ["click", "scroll", "insertText", "keypress", "navigate", "back", "forward", "reload", "fill", "show"];

/** The start of a JPEG picture of 400 by 300, as far as anybody reads it here. */
const JPEG = new Uint8Array([0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 300 >> 8, 300 & 255, 400 >> 8, 400 & 255, 1, 1, 0x11, 0, 0xff, 0xd9]);

type Sent = { type: string; requestId?: string; command?: string; params?: Record<string, unknown> };

/** The computer's side of one browser socket. */
export class FakeBrowser {
  readonly socket = new FakeSocket("browser");
  readonly got: Sent[] = [];
  /** What a claim is answered with; null grants it. */
  refuseClaim: object | null = null;
  /** What a command is answered with; null does it. */
  refuseCommand: object | null = null;
  constructor(readonly commands: string[] = COMMANDS) {
    this.socket.send = (data) => this.take(JSON.parse(String(data)) as Sent);
  }
  hello() {
    this.socket.say({ type: "browserHello", browserId: "headless-1", ...EPOCHS, protocolVersion: 1, supportedCommands: this.commands });
  }
  private take(message: Sent) {
    this.got.push(message);
    const { type, requestId } = message;
    switch (type) {
      case "browserSubscribe":
        return this.socket.say({ type: "browserSubscribed", requestId, subscriptionId: "sub", streamId: 7, browserId: "headless-1", ...EPOCHS, documentGeneration: "1", options: { format: "jpeg", quality: 70 } });
      case "browserDriverClaim":
        return this.socket.say(this.refuseClaim ? { type: "browserError", requestId, retryable: false, message: "x", ...this.refuseClaim } : { type: "browserDriverClaimed", requestId, leaseEpoch: "9", expiresAt: 0 });
      case "browserDriverRelease":
        return this.socket.say({ type: "browserDriverReleased", requestId });
      case "browserCommand":
        return this.socket.say(this.refuseCommand ? { type: "browserError", requestId, retryable: false, message: "x", ...this.refuseCommand } : { type: "browserResult", requestId });
      case "browserHeartbeat":
        return this.socket.say({ type: "browserPong", requestId });
    }
  }
  frame(seq: number, change: Partial<FrameMetadata> = {}) {
    const metadata = {
      offsetTop: 0,
      pageScaleFactor: 1,
      deviceWidth: 800,
      deviceHeight: 600,
      imageWidth: 400,
      imageHeight: 300,
      scrollOffsetX: 0,
      scrollOffsetY: 0,
      timestamp: seq,
      streamId: 7,
      ...EPOCHS,
      documentGeneration: "1",
      viewportRevision: "1",
      captureRect: { x: 0, y: 0, width: 800, height: 600 },
      geometrySource: "wkSnapshot",
      ...change,
    };
    const frame: Frame = { format: "jpeg", seq, metadata, imageBytes: JPEG };
    this.socket.onmessage?.({ data: encodeFrame(frame) });
  }
  state(change: object = {}) {
    this.socket.say({ type: "browserState", browserId: "headless-1", documentGeneration: "1", viewportRevision: "1", loading: false, paused: false, ...change });
  }
  sent = (type: string) => this.got.filter((message) => message.type === type);
  commandsSent = (): Record<string, unknown>[] => this.sent("browserCommand").map(({ command, params }) => ({ command, ...params }));
}
