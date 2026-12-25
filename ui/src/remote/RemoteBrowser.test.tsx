import { useState } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  encodeFrame,
  type BrowserFrame,
  type BrowserFrameMetadata,
  type BrowserHelloMessage,
  type BrowserSubscribedMessage,
} from "./browserProtocol";
import { BackpressureError, BrowserClient } from "./browserClient";
import { useRemoteBrowser } from "./useRemoteBrowser";
import { RemoteBrowser, resolveViewportClickParams } from "./RemoteBrowser";
import { RemoteBrowserWorkspace } from "./RemoteBrowserWorkspace";
import { useRemoteBrowserDriver } from "./useRemoteBrowserDriver";
import { RemoteBrowserSharingIndicator } from "../components/RemoteBrowserSharingIndicator";

// Mock WebSocket
class MockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;

  readonly CONNECTING = 0;
  readonly OPEN = 1;
  readonly CLOSING = 2;
  readonly CLOSED = 3;

  static instances: MockWebSocket[] = [];
  static creationListeners = new Set<() => void>();
  binaryType: string = "blob";
  onopen: (() => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  onerror: ((err: unknown) => void) | null = null;
  onmessage: ((event: { data: string | ArrayBuffer | ArrayBufferLike }) => void) | null = null;
  sentMessages: (string | ArrayBuffer)[] = [];
  readyState: number = 1; // Start OPEN in tests
  bufferedAmount: number = 0;

  constructor(readonly url: string) {
    MockWebSocket.instances.push(this);
    for (const listener of [...MockWebSocket.creationListeners]) listener();
    queueMicrotask(() => {
      this.onopen?.();
    });
  }

  send(data: string | ArrayBuffer) {
    this.sentMessages.push(data);
  }

  close(code = 1000, reason = "Normal Closure") {
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }
}

// Resolves when the constructor of the index-th socket runs (event driven), bounded by a hard deadline.
function waitForSocket(index = 0, timeoutMs = 2000): Promise<MockWebSocket> {
  const existing = MockWebSocket.instances[index];
  if (existing) return Promise.resolve(existing);
  return new Promise<MockWebSocket>((resolve, reject) => {
    const timer = setTimeout(() => {
      MockWebSocket.creationListeners.delete(listener);
      reject(new Error(`Timed out waiting for WebSocket #${index}`));
    }, timeoutMs);
    const listener = () => {
      const created = MockWebSocket.instances[index];
      if (!created) return;
      clearTimeout(timer);
      MockWebSocket.creationListeners.delete(listener);
      resolve(created);
    };
    MockWebSocket.creationListeners.add(listener);
  });
}

// Deterministically settles queued promise continuations (no wall-clock sleep).
async function drainAsync() {
  for (let i = 0; i < 25; i++) await Promise.resolve();
}

// Helpers for test frames
function makeTestJpeg(width = 640, height = 400): Uint8Array {
  return new Uint8Array([
    0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08,
    (height >> 8) & 0xff, height & 0xff,
    (width >> 8) & 0xff, width & 0xff,
    0x01, 0x01, 0x11, 0x00, 0xff, 0xd9,
  ]);
}

function makeTestFrame(seq: number, streamId = 1, width = 640, height = 400): BrowserFrame {
  const metadata: BrowserFrameMetadata = {
    offsetTop: 0,
    pageScaleFactor: 1,
    deviceWidth: 1280,
    deviceHeight: 800,
    imageWidth: width,
    imageHeight: height,
    scrollOffsetX: 0,
    scrollOffsetY: 0,
    timestamp: 1726560000,
    streamId,
    browserInstanceId: "bi-1",
    browserServiceEpoch: "1",
    desktopEpoch: "1",
    documentGeneration: "1",
    viewportRevision: "1",
    captureRect: { x: 0, y: 0, width: 1280, height: 800 },
    geometrySource: "wkSnapshot",
  };
  return {
    format: "jpeg",
    seq,
    metadata,
    imageBytes: makeTestJpeg(width, height),
  };
}

let createdObjectUrls: string[] = [];
let revokedObjectUrls: string[] = [];

beforeEach(() => {
  MockWebSocket.instances = [];
  createdObjectUrls = [];
  revokedObjectUrls = [];
  Object.defineProperty(document, "hidden", { value: false, configurable: true });
  Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
  vi.stubGlobal("WebSocket", MockWebSocket);

  const OriginalURL = globalThis.URL;
  class MockURL extends OriginalURL {
    static createObjectURL = vi.fn((_blob: Blob) => {
      const url = `blob:mock-url-${createdObjectUrls.length + 1}`;
      createdObjectUrls.push(url);
      return url;
    });
    static revokeObjectURL = vi.fn((url: string) => {
      revokedObjectUrls.push(url);
    });
  }
  vi.stubGlobal("URL", MockURL);

  // Mock ticket fetch
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const urlStr = String(input instanceof Request ? input.url : input);
      if (urlStr.includes("/api/v1/socket-ticket")) {
        return new Response(
          JSON.stringify({ ticket: `ticket-${Math.random().toString(36).slice(2)}` }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response("Not found", { status: 404 });
    }),
  );
});

afterEach(() => {
  cleanup();
  Object.defineProperty(document, "hidden", { value: false, configurable: true });
  Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
  vi.unstubAllGlobals();
  MockWebSocket.instances = [];
});

async function establishStreaming(ws: MockWebSocket, supportedCommands = ["navigate"]) {
  await act(async () => {
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserHello",
        browserId: "b1",
        browserInstanceId: "bi-1",
        browserServiceEpoch: "1",
        desktopEpoch: "1",
        protocolVersion: 1,
        supportedCommands,
      }),
    });
    await drainAsync();
  });

  const subSent = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
  await act(async () => {
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserSubscribed",
        requestId: subSent.requestId,
        subscriptionId: "sub-1",
        streamId: 1,
        browserId: "b1",
        browserInstanceId: "bi-1",
        browserServiceEpoch: "1",
        desktopEpoch: "1",
        documentGeneration: "1",
        options: { format: "jpeg" },
      }),
    });
    await drainAsync();
  });
}

describe("BrowserClient", () => {
  it("connects and receives hello message", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    expect(ws).toBeDefined();

    // Server sends hello
    const hello: BrowserHelloMessage = {
      type: "browserHello",
      browserId: "b1",
      browserInstanceId: "bi-1",
      browserServiceEpoch: "1",
      desktopEpoch: "1",
      protocolVersion: 1,
      supportedCommands: ["navigate", "click", "fill"],
    };

    let receivedHello: BrowserHelloMessage | null = null;
    client.onHello((h) => {
      receivedHello = h;
    });

    await drainAsync();
    ws.onmessage?.({ data: JSON.stringify(hello) });

    expect(receivedHello).toEqual(hello);
  });

  it("subscribes with options and receives subscription confirmation", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    const subPromise = client.subscribe({ format: "jpeg", quality: 70 }, "viewer-1");

    // Check sent message
    expect(ws.sentMessages.length).toBe(1);
    const sent = JSON.parse(ws.sentMessages[0] as string);
    expect(sent.type).toBe("browserSubscribe");
    expect(sent.viewerInstanceId).toBe("viewer-1");
    expect(sent.options.format).toBe("jpeg");

    // Server responds with browserSubscribed
    const subscribed: BrowserSubscribedMessage = {
      type: "browserSubscribed",
      requestId: sent.requestId,
      subscriptionId: "sub-99",
      streamId: 1,
      browserId: "b1",
      browserInstanceId: "bi-1",
      browserServiceEpoch: "1",
      desktopEpoch: "1",
      documentGeneration: "1",
      options: { format: "jpeg", quality: 70 },
    };

    ws.onmessage?.({ data: JSON.stringify(subscribed) });
    const res = await subPromise;
    expect(res).toEqual(subscribed);
  });

  it("enforces NO auto-claim: client does not claim driver automatically", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    client.subscribe({ format: "jpeg" });
    // Sent only browserSubscribe, NO browserDriverClaim
    const types = ws.sentMessages.map((m) => JSON.parse(m as string).type);
    expect(types).not.toContain("browserDriverClaim");
  });

  it("supports explicit claimDriver and releaseDriver", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    const claimPromise = client.claimDriver("b1", "sub-1");
    const claimSent = JSON.parse(ws.sentMessages[0] as string);
    expect(claimSent.type).toBe("browserDriverClaim");

    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserDriverClaimed",
        requestId: claimSent.requestId,
        leaseEpoch: "10",
        expiresAt: Date.now() + 15000,
      }),
    });
    const claimed = await claimPromise;
    expect(claimed.leaseEpoch).toBe("10");

    // Release
    const releasePromise = client.releaseDriver("10");
    const releaseSent = JSON.parse(ws.sentMessages[1] as string);
    expect(releaseSent.type).toBe("browserDriverRelease");

    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserDriverReleased",
        requestId: releaseSent.requestId,
        leaseEpoch: "10",
      }),
    });
    const released = await releasePromise;
    expect(released.leaseEpoch).toBe("10");
  });

  it("sends commands and handles results and errors", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    const cmdPromise = client.sendCommand({
      browserId: "b1",
      leaseEpoch: "10",
      browserInstanceId: "bi-1",
      desktopEpoch: "1",
      documentGeneration: "1",
      command: "navigate",
      params: { url: "https://example.com" },
    });

    const sent = JSON.parse(ws.sentMessages[0] as string);
    expect(sent.type).toBe("browserCommand");
    expect(sent.command).toBe("navigate");

    // Server responds with result
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserResult",
        requestId: sent.requestId,
        result: { ok: true },
      }),
    });

    const res = await cmdPromise;
    expect(res.result).toEqual({ ok: true });
  });

  // RED mutation: delete the `rejectPending(failedRequestId, error)` call in handleIncomingMessage.
  it("rejects the pending request when its reply fails validation (F6)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    const claim = client.claimDriver("b1", "sub-1");
    const sent = JSON.parse(ws.sentMessages[0] as string);
    const rejected = claim.then(
      () => null,
      (err: unknown) => err as Error,
    );
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserError",
        requestId: sent.requestId,
        code: "BROWSER_DRIVER_BUSY",
        message: "busy",
        retryable: false,
        details: { code: "x" }, // invalid: details must carry all four string keys
      }),
    });
    const err = await rejected;
    expect(err).toBeInstanceOf(Error);
    expect((err as Error).message).toMatch(/details/i);
  });

  it("decodes incoming binary frames and dispatches to onFrame", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    let receivedFrame: BrowserFrame | null = null;
    client.onFrame((f) => {
      receivedFrame = f;
    });

    const testFrame = makeTestFrame(1, 1);
    const encoded = encodeFrame(testFrame);
    ws.onmessage?.({ data: encoded.buffer });

    expect(receivedFrame).not.toBeNull();
    const frameResult = receivedFrame as BrowserFrame | null;
    expect(frameResult?.seq).toBe(1);
    expect(frameResult?.metadata.streamId).toBe(1);
  });

  it("never sends binary from client to server", () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    client.ackFrame(1, 5);

    // Everything sent must be a string, never an ArrayBuffer
    for (const msg of ws.sentMessages) {
      expect(typeof msg).toBe("string");
    }
  });

  it("enforces subscribed-barrier and control priority: holds commands behind browserSubscribed confirmation while prioritizing controls (R4-14)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    // 1. Issue subscription (in-flight, not yet confirmed by server)
    const subPromise = client.subscribe({ format: "jpeg" });
    const subSent = JSON.parse(ws.sentMessages[0] as string);
    expect(subSent.type).toBe("browserSubscribe");

    // 2. Dispatch command while subscription is in flight
    const cmdPromise = client.sendCommand({
      browserId: "b1",
      leaseEpoch: "ep1",
      browserInstanceId: "bi1",
      desktopEpoch: "1",
      documentGeneration: "1",
      command: "navigate",
      params: { url: "https://example.com" },
    });

    // Verify command was NOT sent over socket yet because subscription barrier is active!
    const commandsSentBefore = ws.sentMessages.filter((m) => {
      try { return JSON.parse(m as string).type === "browserCommand"; } catch { return false; }
    });
    expect(commandsSentBefore).toHaveLength(0);

    // 3. Control-message priority: send heartbeat while command is waiting behind barrier
    // Heartbeat is dispatched immediately ahead of queued command!
    const hbPromise = client.heartbeat("ep1");
    const hbSent = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
    expect(hbSent.type).toBe("browserHeartbeat");

    // Server responds to heartbeat
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserPong",
        requestId: hbSent.requestId,
      }),
    });
    await hbPromise;

    // Command is STILL held behind subscription barrier!
    const commandsStillHeld = ws.sentMessages.filter((m) => {
      try { return JSON.parse(m as string).type === "browserCommand"; } catch { return false; }
    });
    expect(commandsStillHeld).toHaveLength(0);

    // 4. Subscription confirms -> barrier resolves -> queued command is dispatched
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserSubscribed",
        requestId: subSent.requestId,
        subscriptionId: "sub-barrier",
        streamId: 1,
        browserId: "b1",
        browserInstanceId: "bi1",
        browserServiceEpoch: "1",
        desktopEpoch: "1",
        documentGeneration: "1",
        options: { format: "jpeg", quality: 70 },
      }),
    });
    await subPromise;

    const commandsSentAfter = ws.sentMessages.filter((m) => {
      try { return JSON.parse(m as string).type === "browserCommand"; } catch { return false; }
    });
    expect(commandsSentAfter).toHaveLength(1);

    // Resolve command
    const cmdMsg = JSON.parse(commandsSentAfter[0] as string);
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserResult",
        requestId: cmdMsg.requestId,
        result: { ok: true },
      }),
    });
    await cmdPromise;
  });

  it("enforces bounded queue capacity and rejects with backpressure error on overflow (R4-14)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    await drainAsync();

    // Enqueue messages beyond queue capacity before subscription barrier
    const promises: Promise<any>[] = [];
    for (let i = 0; i < 70; i++) {
      promises.push(
        client.sendCommand(
          {
            browserId: "b1",
            leaseEpoch: "ep1",
            browserInstanceId: "bi1",
            desktopEpoch: "1",
            documentGeneration: "1",
            command: "navigate",
          },
          100
        ).catch((err) => err)
      );
    }

    const results = await Promise.all(promises);
    const hasBackpressureError = results.some(
      (r) => r instanceof Error && /backpressure/i.test(r.message)
    );
    expect(hasBackpressureError).toBe(true);
  });

  it("enforces control-inclusive count and byte budgets for control messages on overflow (R5-14)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    await drainAsync();

    // Enqueue 70 CONTROL messages (claimDriver)
    const promises: Promise<any>[] = [];
    for (let i = 0; i < 70; i++) {
      promises.push(
        client.claimDriver("b1", `ep${i}`, 100).catch((err) => err)
      );
    }

    const results = await Promise.all(promises);
    const hasBackpressureError = results.some(
      (r) => r instanceof Error && /backpressure/i.test(r.message)
    );
    expect(hasBackpressureError).toBe(true);
  });

  it("enforces byte budgets on oversized writer messages (R5-14)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    await drainAsync();

    // Create a message whose text exceeds 1 MiB
    const hugeParams = { data: "x".repeat(1024 * 1024 + 10) };
    await expect(
      client.sendCommand(
        {
          browserId: "b1",
          leaseEpoch: "ep1",
          browserInstanceId: "bi1",
          desktopEpoch: "1",
          documentGeneration: "1",
          command: "test",
          params: hugeParams,
        },
        100
      )
    ).rejects.toThrow(/backpressure/i);
  });

  it("enforces UTF-8 byte accounting on multibyte messages exceeding 1 MiB wire budget (R6-12)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    await drainAsync();

    // 400,000 Korean chars: JS string.length is 400,000 (< 1 MiB), but UTF-8 byte length is 1,200,000 (> 1 MiB)
    const multibyteParams = { title: "가".repeat(400_000) };
    await expect(
      client.sendCommand(
        {
          browserId: "b1",
          leaseEpoch: "ep1",
          browserInstanceId: "bi1",
          desktopEpoch: "1",
          documentGeneration: "1",
          command: "test",
          params: multibyteParams,
        },
        100
      )
    ).rejects.toThrow(/backpressure/i);
  });

  it("consults native bufferedAmount and includes control traffic in backpressure (R6-12)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[MockWebSocket.instances.length - 1];
    await drainAsync();

    // Simulate high native send buffer exceeding budget
    ws.bufferedAmount = 1024 * 1024;

    // Command should be rejected immediately due to backpressure
    await expect(
      client.sendCommand(
        {
          browserId: "b1",
          leaseEpoch: "ep1",
          browserInstanceId: "bi1",
          desktopEpoch: "1",
          documentGeneration: "1",
          command: "navigate",
        },
        100
      )
    ).rejects.toThrow(/backpressure/i);

    // Control requests (claimDriver, pause, resume) must also be rejected by backpressure
    await expect(client.claimDriver("b1", "sub-1", 100)).rejects.toThrow(/backpressure/i);
    expect(() => client.pause("b1", 1)).toThrow(/backpressure/i);
    expect(() => client.resume("b1", 1)).toThrow(/backpressure/i);
  });

  it("executes bounded shutdown/join within specified timeout (R4-14)", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    await drainAsync();

    const closePromise = client.close(100);
    expect(closePromise).toBeInstanceOf(Promise);
    await closePromise;
    expect(ws.readyState).toBe(MockWebSocket.CLOSED);
  });
});

describe("useRemoteBrowser", () => {
  function TestHarness({
    browserId = "b1",
    onStatus,
  }: {
    browserId?: string | null;
    onStatus?: (st: string) => void;
  }) {
    const state = useRemoteBrowser({
      baseUrl: "http://localhost:8080",
      browserId,
      deviceToken: "mock-token",
    });

    onStatus?.(state.status);
    return (
      <div>
        <div data-testid="status">{state.status}</div>
        <div data-testid="subscriptionId">{state.subscriptionId ?? "none"}</div>
        <div data-testid="streamId">{state.frame?.metadata.streamId ?? "none"}</div>
        <div data-testid="seq">{state.frame?.seq ?? "none"}</div>
        <div data-testid="imageUrl">{state.imageUrl ?? "none"}</div>
        <button data-testid="reconnect-btn" onClick={state.reconnect}>
          Reconnect
        </button>
        <button
          data-testid="ack-btn"
          onClick={() => {
            if (state.frame) {
              state.confirmPresented(state.frame.metadata.streamId, state.frame.seq);
            }
          }}
        >
          Confirm ACK
        </button>
      </div>
    );
  }

  it("transitions opening -> ready -> streaming on connection and subscription", async () => {
    let unmount: () => void = () => {};
    await act(async () => {
      const rendered = render(<TestHarness />);
      unmount = rendered.unmount;
    });

    expect(screen.getByTestId("status").textContent).toBe("opening");

    const ws = await waitForSocket(0);
    expect(ws).toBeDefined();

    // Establish streaming
    await establishStreaming(ws);

    expect(screen.getByTestId("status").textContent).toBe("streaming");
    expect(screen.getByTestId("subscriptionId").textContent).toBe("sub-1");

    // When frame arrives, image URL is created. Frame ACK is NOT sent yet (presentation-gated ACK)
    const frame = makeTestFrame(1, 1);
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(frame).buffer });
    });

    expect(screen.getByTestId("seq").textContent).toBe("1");
    expect(createdObjectUrls.length).toBe(1);

    // No premature ACK before presentation
    const acksBeforeConfirm = ws.sentMessages.filter((m) => {
      try {
        return JSON.parse(m as string).type === "browserFrameAck";
      } catch {
        return false;
      }
    });
    expect(acksBeforeConfirm.length).toBe(0);

    // Presentation confirmed via confirmPresented
    await act(async () => {
      fireEvent.click(screen.getByTestId("ack-btn"));
    });

    // Frame ack sent
    const ackMsg = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
    expect(ackMsg.type).toBe("browserFrameAck");
    expect(ackMsg.streamId).toBe(1);
    expect(ackMsg.seq).toBe(1);

    // Clean unmount
    await act(async () => {
      unmount();
    });
    // URL revoked on unmount
    expect(revokedObjectUrls).toContain(createdObjectUrls[0]);
  });

  it("discards stale seq frames (decode order enforcement)", async () => {
    await act(async () => {
      render(<TestHarness />);
    });
    const ws = await waitForSocket(0);

    // Establish streaming
    await establishStreaming(ws);

    // Receive frame seq 5
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(5, 1)).buffer });
    });
    expect(screen.getByTestId("seq").textContent).toBe("5");

    // Receive stale frame seq 3 (should be DISCARDED!)
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(3, 1)).buffer });
    });
    // Still seq 5!
    expect(screen.getByTestId("seq").textContent).toBe("5");

    // Receive newer frame seq 6
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(6, 1)).buffer });
    });
    expect(screen.getByTestId("seq").textContent).toBe("6");
  });

  it("releases previous object URL when new frame replaces it", async () => {
    await act(async () => {
      render(<TestHarness />);
    });
    const ws = await waitForSocket(0);

    // Establish streaming
    await establishStreaming(ws);

    // Frame 1
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(1, 1)).buffer });
    });
    const url1 = createdObjectUrls[0];
    expect(revokedObjectUrls).not.toContain(url1);

    // Frame 2 replaces Frame 1
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(2, 1)).buffer });
    });
    expect(createdObjectUrls.length).toBe(2);
    expect(revokedObjectUrls).toContain(url1);
  });

  it("clears frame buffer on background visibilitychange", async () => {
    await act(async () => {
      render(<TestHarness />);
    });
    const ws = await waitForSocket(0);

    // Establish streaming
    await establishStreaming(ws);

    // Frame 1 arrives
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(1, 1)).buffer });
    });
    expect(screen.getByTestId("imageUrl").textContent).not.toBe("none");

    // Trigger document hidden (background)
    Object.defineProperty(document, "hidden", { value: true, configurable: true });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // Buffer cleared!
    expect(screen.getByTestId("imageUrl").textContent).toBe("none");
    expect(screen.getByTestId("status").textContent).toBe("paused");

    // Reset document visibility back to visible
    Object.defineProperty(document, "hidden", { value: false, configurable: true });
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
  });

  it("reconnect requests a new ticket, creates a new subscription, and DOES NOT auto-replay mutations", async () => {
    await act(async () => {
      render(<TestHarness />);
    });
    const ws1 = await waitForSocket(0);
    await establishStreaming(ws1);
    expect(MockWebSocket.instances.length).toBe(1);

    // Trigger reconnect
    await act(async () => {
      fireEvent.click(screen.getByTestId("reconnect-btn"));
    });

    // New ticket was fetched and new WebSocket was instantiated
    const newWs = await waitForSocket(1);
    expect(MockWebSocket.instances.length).toBe(2);

    // Establish streaming on new connection
    await establishStreaming(newWs);

    // Must issue a new subscription
    const subscribeSent = newWs.sentMessages.filter((m) => {
      try {
        return JSON.parse(m as string).type === "browserSubscribe";
      } catch {
        return false;
      }
    });
    expect(subscribeSent.length).toBe(1);

    // Must NOT have replayed any mutations or commands!
    const allTypes = newWs.sentMessages.map((m) => JSON.parse(m as string).type);
    expect(allTypes).toEqual(["browserSubscribe"]);
  });
});

describe("RemoteBrowser component", () => {
  it("renders controls slot and handles letterbox normalized coordinate clicks", async () => {
    const handlePointClick = vi.fn();
    const testFrame = makeTestFrame(1, 1, 640, 400);

    let unmount: () => void = () => {};
    await act(async () => {
      const res = render(
        <RemoteBrowser
          baseUrl="http://localhost:8080"
          browserId="b1"
          deviceToken="token-1"
          controls={<button data-testid="custom-control">Back</button>}
          onPointClick={handlePointClick}
        />,
      );
      unmount = res.unmount;
    });

    // Custom control is rendered
    expect(screen.getByTestId("custom-control")).toBeDefined();

    // Get socket and establish connection
    const ws = await waitForSocket(0);
    await establishStreaming(ws);

    // Render frame
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(testFrame).buffer });
    });
    await act(async () => {
      fireEvent.load(screen.getByAltText("Remote browser stream"));
    });

    const viewport = screen.getByTestId("remote-browser-viewport");
    expect(viewport).toBeDefined();

    // Mock viewport rect: 800x600 container.
    // Image is 640x400 (aspect 1.6).
    // In 800x600 container:
    // Fits with width 800, height 800 / 1.6 = 500.
    // Top letterbox margin = (600 - 500) / 2 = 50. Left = 0.
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 800,
      bottom: 600,
      width: 800,
      height: 600,
      x: 0,
      y: 0,
      toJSON: () => {},
    });

    // Click inside the image area (e.g. at x=400, y=300):
    // Relative to image: x = 400 (0.5), y = 300 - 50 = 250 (250 / 500 = 0.5).
    await act(async () => {
      fireEvent.click(viewport, { clientX: 400, clientY: 300 });
    });

    expect(handlePointClick).toHaveBeenCalledTimes(1);
    const clickData = handlePointClick.mock.calls[0][0];
    expect(clickData.u).toBeCloseTo(0.5, 2);
    expect(clickData.v).toBeCloseTo(0.5, 2);
    expect(clickData.streamId).toBe(1);
    expect(clickData.seq).toBe(1);
    expect(clickData.geometrySource).toBe("wkSnapshot");
    expect(clickData.captureRect).toBeDefined();
    expect(clickData.x).toBeDefined();
    expect(clickData.y).toBeDefined();

    // Click inside the top letterbox (e.g. at x=400, y=20):
    // y=20 is before the image begins (top margin is 50).
    // Should NOT trigger click on document!
    handlePointClick.mockClear();
    await act(async () => {
      fireEvent.click(viewport, { clientX: 400, clientY: 20 });
    });
    expect(handlePointClick).not.toHaveBeenCalled();

    await act(async () => {
      unmount();
    });
  });

  it("ignores letterbox taps without a refusal banner or tap marker", async () => {
    const onPointClick = vi.fn();
    const mockSession = {
      status: "streaming" as const,
      frame: makeTestFrame(1, 1, 640, 400),
      imageUrl: "blob:mock-url-letterbox",
      browserState: null,
      hello: null,
      error: null,
      client: null,
      reconnect: vi.fn(),
      sendAck: vi.fn(),
      confirmPresented: vi.fn(),
    };
    const { rerender } = render(<RemoteBrowser baseUrl="http://localhost:8080" browserId="b1" deviceToken="t" session={mockSession} onPointClick={onPointClick} />);
    await act(async () => {
      fireEvent.load(screen.getByAltText("Remote browser stream"));
    });
    const viewport = screen.getByTestId("remote-browser-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
      left: 0, top: 0, right: 800, bottom: 600, width: 800, height: 600, x: 0, y: 0, toJSON: () => {},
    });

    await act(async () => {
      fireEvent.click(viewport, { clientX: 400, clientY: 20 });
    });
    expect(onPointClick).not.toHaveBeenCalled();
    expect(screen.queryByTestId("remote-browser-refusal-banner")).toBeNull();
    expect(screen.queryByTestId("remote-browser-tap-marker")).toBeNull();

    await act(async () => {
      fireEvent.click(viewport, { clientX: 400, clientY: 300 });
    });
    expect(onPointClick).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("remote-browser-tap-marker")).toBeDefined();

    // Reconnect sits over the last frame: pressing it must not also click the page.
    rerender(<RemoteBrowser baseUrl="http://localhost:8080" browserId="b1" deviceToken="t" session={{ ...mockSession, status: "closed" }} onPointClick={onPointClick} />);
    fireEvent.click(screen.getByRole("button", { name: "Reconnect" }), { clientX: 400, clientY: 300 });
    expect(mockSession.reconnect).toHaveBeenCalledTimes(1);
    expect(onPointClick).toHaveBeenCalledTimes(1);
  });

  it("focuses the Reconnect button when the connection closes", async () => {
    const mockSession = {
      status: "closed" as const,
      frame: null,
      imageUrl: null,
      browserState: null,
      hello: null,
      error: null,
      client: null,
      reconnect: vi.fn(),
      sendAck: vi.fn(),
      confirmPresented: vi.fn(),
    };
    render(<RemoteBrowser baseUrl="http://localhost:8080" browserId="b1" deviceToken="t" session={mockSession} />);
    const button = screen.getByRole("button", { name: "Reconnect" });
    expect(document.activeElement).toBe(button);
    expect(screen.getAllByRole("status").length).toBeGreaterThan(0);
  });

  it("does not create a duplicate client when session is passed (P1-09 dedup)", () => {
    const mockSession = {
      status: "streaming" as const,
      frame: null,
      imageUrl: null,
      browserState: null,
      hello: null,
      error: null,
      client: null,
      reconnect: vi.fn(),
      sendAck: vi.fn(),
      confirmPresented: vi.fn(),
    };

    render(
      <RemoteBrowser
        baseUrl="http://localhost:8080"
        browserId="b1"
        deviceToken="mock-token"
        session={mockSession}
      />
    );

    // Exactly 0 WebSocket clients created by RemoteBrowser when session is passed
    expect(MockWebSocket.instances.length).toBe(0);
  });

  it("triggers presentation-gated ACK when image onLoad fires (P1-10)", async () => {
    const confirmPresented = vi.fn();
    const testFrame = makeTestFrame(1, 1, 640, 400);
    const mockSession = {
      status: "streaming" as const,
      frame: testFrame,
      imageUrl: "blob:mock-url-1",
      browserState: null,
      hello: null,
      error: null,
      client: null,
      reconnect: vi.fn(),
      sendAck: vi.fn(),
      confirmPresented,
    };

    render(
      <RemoteBrowser
        baseUrl="http://localhost:8080"
        browserId="b1"
        deviceToken="mock-token"
        session={mockSession}
      />
    );

    const img = screen.getByAltText("Remote browser stream");
    expect(img).toBeDefined();
    expect(confirmPresented).not.toHaveBeenCalled();

    // Image load completes presentation
    await act(async () => {
      fireEvent.load(img);
    });

    expect(confirmPresented).toHaveBeenCalledWith(1, 1);
  });

  it("ensures RemoteBrowserWorkspace creates exactly ONE WebSocket connection (P1-09 dedup)", async () => {
    await act(async () => {
      render(
        <RemoteBrowserWorkspace
          baseUrl="http://localhost:8080"
          browserId="b1"
          deviceToken="mock-token"
        />
      );
    });

    const ws = await waitForSocket(0);
    expect(ws).toBeDefined();
    // Exactly 1 WebSocket client created (no duplicate client from RemoteBrowser inside Workspace)
    expect(MockWebSocket.instances.length).toBe(1);
  });

  describe("clicks that wait behind typed text", () => {
    afterEach(() => {
      vi.useRealTimers();
    });

    /** A page this pane drives, with "a" sent and unanswered. */
    async function openTypedPage() {
      render(<RemoteBrowserWorkspace baseUrl="http://localhost:8080" browserId="b1" deviceToken="mock-token" directInput />);
      const ws = await waitForSocket(0);
      await establishStreaming(ws, ["click", "scroll", "insertText", "keypress"]);
      const showFrame = async (frame: BrowserFrame) => {
        await act(async () => {
          ws.onmessage?.({ data: encodeFrame(frame).buffer });
        });
        await act(async () => {
          fireEvent.load(screen.getByAltText("Remote browser stream"));
        });
      };
      await showFrame(makeTestFrame(1));
      const viewport = screen.getByTestId("remote-browser-viewport");
      vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 640, 400));

      const sent = (type: string) =>
        ws.sentMessages.map((message) => JSON.parse(message as string)).filter((message) => message.type === type);
      const commands = () => sent("browserCommand").map(({ command, params }) => params.text ?? command);
      const type = (value: string) =>
        act(async () => {
          fireEvent.input(screen.getByTestId("remote-browser-keyboard"), { target: { value } });
          await drainAsync();
        });
      const click = () =>
        act(async () => {
          fireEvent.click(viewport, { clientX: 320, clientY: 200 });
          await drainAsync();
        });
      const reply = (message: Record<string, unknown>) =>
        act(async () => {
          ws.onmessage?.({ data: JSON.stringify(message) });
          await vi.advanceTimersByTimeAsync(100);
        });
      const answerCommand = () => reply({ type: "browserResult", requestId: sent("browserCommand").slice(-1)[0].requestId, result: { ok: true } });

      vi.useFakeTimers();
      await type("a");
      await reply({
        type: "browserDriverClaimed",
        requestId: sent("browserDriverClaim")[0].requestId,
        leaseEpoch: "10",
        expiresAt: Date.now() + 15000,
      });
      expect(commands()).toEqual(["a"]);
      return { sent, commands, type, click, showFrame, answerCommand };
    }

    it("sends the click between the text typed before and after it, on the newest frame", async () => {
      const page = await openTypedPage();
      await page.type("b");
      await page.click();
      await page.type("c");
      expect(page.commands()).toEqual(["a"]);
      await page.answerCommand();
      expect(page.commands()).toEqual(["a", "b"]);
      await page.showFrame(makeTestFrame(2));
      await page.answerCommand();
      expect(page.commands()).toEqual(["a", "b", "click"]);
      expect(page.sent("browserCommand")[2].params).toMatchObject({ u: 0.5, v: 0.5, streamId: 1, sequenceNumber: 2, seq: 2 });
      await page.answerCommand();
      expect(page.commands()).toEqual(["a", "b", "click", "c"]);
    });

    it.each(["documentGeneration", "viewportRevision"] as const)("refuses the click when %s changed while it waited", async (key) => {
      const page = await openTypedPage();
      await page.click();
      const next = makeTestFrame(2);
      next.metadata[key] = "2";
      await page.showFrame(next);
      await page.answerCommand();
      expect(page.commands()).toEqual(["a"]);
      expect(screen.getByTestId("remote-browser-refusal-banner")).toBeInTheDocument();
    });
  });

  it("validates documentGeneration and viewportRevision in driver mutation commands (P1-10)", async () => {
    const mockClient = {
      sendCommand: vi.fn().mockResolvedValue({ ok: true }),
      onDriverChanged: vi.fn(() => () => {}),
      onError: vi.fn(() => () => {}),
      onClose: vi.fn(() => () => {}),
      heartbeat: vi.fn().mockResolvedValue({}),
      claimDriver: vi.fn().mockResolvedValue({ leaseEpoch: "10" }),
      releaseDriver: vi.fn().mockResolvedValue({}),
    } as unknown as BrowserClient;

    let capturedDriver!: ReturnType<typeof useRemoteBrowserDriver>;
    function DriverTestComponent() {
      const driver = useRemoteBrowserDriver({
        client: mockClient,
        browserId: "b1",
        browserInstanceId: "bi1",
        desktopEpoch: "1",
        documentGeneration: "gen1",
        viewportRevision: "vrev1",
      });
      capturedDriver = driver;

      return <button data-testid="claim" onClick={() => driver.claim()} />;
    }

    render(<DriverTestComponent />);

    // Claim driver first
    await act(async () => {
      await capturedDriver.claim();
    });

    // Valid guards pass through
    await act(async () => {
      await capturedDriver.click({
        u: 0.5,
        v: 0.5,
        documentGeneration: "gen1",
        viewportRevision: "vrev1",
      });
    });
    expect(mockClient.sendCommand).toHaveBeenCalledTimes(1);

    // Stale documentGeneration throws
    await expect(
      capturedDriver.click({
        u: 0.5,
        v: 0.5,
        documentGeneration: "stale_gen",
        viewportRevision: "vrev1",
      })
    ).rejects.toThrow(/stale documentGeneration/i);

    // Stale viewportRevision throws
    await expect(
      capturedDriver.click({
        u: 0.5,
        v: 0.5,
        documentGeneration: "gen1",
        viewportRevision: "stale_vrev",
      })
    ).rejects.toThrow(/stale viewportRevision/i);
  });

  // RED mutation: restore the `releaseDriver` call in the unmount cleanup of useRemoteBrowserDriver.
  it("does not send a release on unmount; the server releases on disconnect (P1-12/F10)", async () => {
    const releaseSpy = vi.fn().mockResolvedValue({});
    const mockClient = {
      sendCommand: vi.fn().mockResolvedValue({ ok: true }),
      onDriverChanged: vi.fn(() => () => {}),
      onError: vi.fn(() => () => {}),
      onClose: vi.fn(() => () => {}),
      heartbeat: vi.fn().mockResolvedValue({}),
      claimDriver: vi.fn().mockResolvedValue({ leaseEpoch: "epoch-99" }),
      releaseDriver: releaseSpy,
    } as unknown as BrowserClient;

    function DriverHarness() {
      const driver = useRemoteBrowserDriver({
        client: mockClient,
        browserId: "b1",
        browserInstanceId: "bi1",
        desktopEpoch: "1",
        documentGeneration: "1",
      });

      return <button data-testid="claim" onClick={() => driver.claim()} />;
    }

    let unmountFn: () => void = () => {};
    await act(async () => {
      const rendered = render(<DriverHarness />);
      unmountFn = rendered.unmount;
    });

    // Claim driver
    await act(async () => {
      fireEvent.click(screen.getByTestId("claim"));
    });

    expect(releaseSpy).not.toHaveBeenCalled();

    // Unmount triggers releaseDriver
    await act(async () => {
      unmountFn();
    });

    // The lease is freed by the server on disconnect; the hook no longer sends a release it cannot deliver.
    expect(releaseSpy).not.toHaveBeenCalled();
  });

  it("invokes browserRemoteReclaim when clicking Reclaim Control (P1-03)", async () => {
    const mockReclaim = vi.fn().mockResolvedValue(1);

    render(
      <RemoteBrowserSharingIndicator
        isSharing={true}
        onReclaim={mockReclaim}
      />
    );

    const indicator = screen.getByTestId("remote-browser-sharing-indicator");
    expect(indicator).toBeDefined();

    const reclaimBtn = screen.getByTestId("reclaim-control-btn");
    await act(async () => {
      fireEvent.click(reclaimBtn);
    });

    expect(mockReclaim).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("reclaim-feedback-msg").textContent).toContain("Control reclaimed");
  });

  // RED mutation: in handleReclaim use `isSharing: internalSessionsCount > 0` again.
  it("reclaim keeps isSharing true while the prop says viewers remain (F9)", async () => {
    const seen: boolean[] = [];
    const listener = (e: Event) => seen.push((e as CustomEvent).detail.isSharing);
    window.addEventListener("remote-browser-sharing", listener);
    try {
      render(<RemoteBrowserSharingIndicator isSharing={true} onReclaim={vi.fn().mockResolvedValue(1)} />);
      await act(async () => {
        fireEvent.click(screen.getByTestId("reclaim-control-btn"));
      });
      expect(seen.length).toBeGreaterThan(0);
      expect(seen[seen.length - 1]).toBe(true);
    } finally {
      window.removeEventListener("remote-browser-sharing", listener);
    }
  });

  // RED mutation: delete the feedback TTL effect -> the message never clears.
  it("clears the reclaim feedback message after its TTL (F9)", async () => {
    vi.useFakeTimers();
    try {
      render(<RemoteBrowserSharingIndicator isSharing={true} onReclaim={vi.fn().mockResolvedValue(1)} />);
      await act(async () => {
        fireEvent.click(screen.getByTestId("reclaim-control-btn"));
      });
      expect(screen.getByTestId("reclaim-feedback-msg")).toBeDefined();
      await act(async () => {
        vi.advanceTimersByTime(5000);
      });
      expect(screen.queryByTestId("reclaim-feedback-msg")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("supports browserDriverRevoked: updates client state to viewing and transitions driver to revoked (R3)", async () => {
    const client = new BrowserClient("ws://localhost:8080/remote");
    const ws = await waitForSocket(0);

    // Initial driver state is viewing
    expect(client.driverState).toBe("viewing");

    // Driver claims
    const claimPromise = client.claimDriver("b1", "sub1");
    const claimReq = JSON.parse(ws.sentMessages[0] as string);
    ws.onmessage?.({
      data: JSON.stringify({
        type: "browserDriverClaimed",
        requestId: claimReq.requestId,
        leaseEpoch: "epoch-100",
        expiresAt: Date.now() + 15000,
      }),
    });
    await claimPromise;
    expect(client.driverState).toBe("driving");

    // Hook listening to driver state
    let capturedDriver!: ReturnType<typeof useRemoteBrowserDriver>;
    function DriverComponent() {
      const d = useRemoteBrowserDriver({
        client,
        browserId: "b1",
        browserInstanceId: "bi1",
        desktopEpoch: "1",
        documentGeneration: "1",
      });
      capturedDriver = d;
      return null;
    }
    render(<DriverComponent />);

    const revokedListener = vi.fn();
    client.onDriverRevoked(revokedListener);

    let commandError: unknown;
    const command = client.sendCommand({
      browserId: "b1",
      leaseEpoch: "epoch-100",
      browserInstanceId: "bi1",
      desktopEpoch: "1",
      documentGeneration: "1",
      command: "getState",
    }).catch((error: unknown) => { commandError = error; });

    // Server sends browserDriverRevoked
    await act(async () => {
      ws.onmessage?.({
        data: JSON.stringify({
          type: "browserDriverRevoked",
          reason: "Desktop owner reclaimed lease",
          leaseEpoch: "epoch-100",
        }),
      });
    });

    expect(revokedListener).toHaveBeenCalledWith(
      expect.objectContaining({
        type: "browserDriverRevoked",
        reason: "Desktop owner reclaimed lease",
        leaseEpoch: "epoch-100",
      }),
    );
    expect(client.driverState).toBe("viewing");
    expect(capturedDriver.driverState).toBe("revoked");
    expect(capturedDriver.leaseEpoch).toBeNull();
    expect(commandError).toMatchObject({ code: "BROWSER_FORBIDDEN", retryable: false });
    await command;
    client.close();
  });

  it("strictly derives point click metadata from displayedFrame committed via img onLoad (R8)", async () => {
    const handlePointClick = vi.fn();
    const frame1 = makeTestFrame(1, 1, 640, 400);
    frame1.metadata.documentGeneration = "101";
    frame1.metadata.viewportRevision = "201";
    const frame2 = makeTestFrame(2, 1, 640, 400);
    frame2.metadata.documentGeneration = "102";
    frame2.metadata.viewportRevision = "202";

    render(
      <RemoteBrowser
        baseUrl="http://localhost:8080"
        browserId="b1"
        deviceToken="tok-1"
        onPointClick={handlePointClick}
      />,
    );

    const ws = await waitForSocket(0);
    await establishStreaming(ws);

    const viewport = screen.getByTestId("remote-browser-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 640,
      bottom: 400,
      width: 640,
      height: 400,
      x: 0,
      y: 0,
      toJSON: () => {},
    });

    // Frame 1 arrives over network
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(frame1).buffer });
    });

    const img = screen.getByAltText("Remote browser stream");

    // Click BEFORE onLoad fires: should NOT invoke onPointClick because displayedFrame is not yet committed!
    await act(async () => {
      fireEvent.click(viewport, { clientX: 320, clientY: 200 });
    });
    expect(handlePointClick).not.toHaveBeenCalled();

    // Now image onLoad fires for Frame 1
    await act(async () => {
      fireEvent.load(img);
    });

    // Click AFTER onLoad: now derived from frame 1
    await act(async () => {
      fireEvent.click(viewport, { clientX: 320, clientY: 200 });
    });
    expect(handlePointClick).toHaveBeenCalledTimes(1);
    expect(handlePointClick.mock.calls[0][0].streamId).toBe(1);
    expect(handlePointClick.mock.calls[0][0].seq).toBe(1);
    expect(handlePointClick.mock.calls[0][0].sequenceNumber).toBe(1);
    expect(handlePointClick.mock.calls[0][0].documentGeneration).toBe("101");
    expect(handlePointClick.mock.calls[0][0].viewportRevision).toBe("201");
    expect(handlePointClick.mock.calls[0][0].browserInstanceId).toBe("bi-1");

    // Frame 2 arrives over network, but has NOT yet loaded
    handlePointClick.mockClear();
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(frame2).buffer });
    });

    // Click before frame 2's onLoad: MUST strictly use displayedFrame (frame 1), NOT uncommitted network frame 2!
    await act(async () => {
      fireEvent.click(viewport, { clientX: 320, clientY: 200 });
    });
    expect(handlePointClick).toHaveBeenCalledTimes(1);
    expect(handlePointClick.mock.calls[0][0].streamId).toBe(1);
    expect(handlePointClick.mock.calls[0][0].seq).toBe(1);
    expect(handlePointClick.mock.calls[0][0].sequenceNumber).toBe(1);
    expect(handlePointClick.mock.calls[0][0].documentGeneration).toBe("101");
    expect(handlePointClick.mock.calls[0][0].viewportRevision).toBe("201");
    expect(handlePointClick.mock.calls[0][0].browserInstanceId).toBe("bi-1");

    // Now onLoad fires for frame 2
    await act(async () => {
      fireEvent.load(img);
    });

    // Click now uses frame 2
    handlePointClick.mockClear();
    await act(async () => {
      fireEvent.click(viewport, { clientX: 320, clientY: 200 });
    });
    expect(handlePointClick).toHaveBeenCalledTimes(1);
    expect(handlePointClick.mock.calls[0][0].streamId).toBe(1);
    expect(handlePointClick.mock.calls[0][0].seq).toBe(2);
    expect(handlePointClick.mock.calls[0][0].sequenceNumber).toBe(2);
    expect(handlePointClick.mock.calls[0][0].documentGeneration).toBe("102");
    expect(handlePointClick.mock.calls[0][0].viewportRevision).toBe("202");
    expect(handlePointClick.mock.calls[0][0].browserInstanceId).toBe("bi-1");
  });

  // RED mutation: restore `reason.toLowerCase().includes("iframe")` in `buildRemoteInputRefusal`
  // (i.e. derive the remediation from the message text) -> the second test below fails because
  // a detail-less error would still show a remediation.
  describe("RemoteInputRefusal from structured details (T27)", () => {
    async function clickOnce(handler: (point: unknown) => Promise<unknown>) {
      render(
        <RemoteBrowser
          baseUrl="http://localhost:8080"
          browserId="b1"
          deviceToken="tok-1"
          onPointClick={handler as never}
        />,
      );
      const ws = await waitForSocket(0);
      await establishStreaming(ws);
      const viewport = screen.getByTestId("remote-browser-viewport");
      vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
        left: 0,
        top: 0,
        right: 640,
        bottom: 400,
        width: 640,
        height: 400,
        x: 0,
        y: 0,
        toJSON: () => {},
      });
      await act(async () => {
        ws.onmessage?.({ data: encodeFrame(makeTestFrame(1, 1, 640, 400)).buffer });
      });
      await act(async () => {
        fireEvent.load(screen.getByAltText("Remote browser stream"));
      });
      await act(async () => {
        fireEvent.click(viewport, { clientX: 320, clientY: 200 });
      });
    }

    it("renders the server's own remediation when the rejection carries details", async () => {
      const details = {
        code: "UNSUPPORTED",
        reason:
          "point input on iframes is unsupported in v1; use reference-based interaction instead",
        inputClass: "iframe_point",
        remediation: "Use the DOM snapshot reference instead of a coordinate click.",
      };
      const rejection = Object.assign(new Error(details.reason), {
        code: "UNSUPPORTED",
        details,
      });

      await clickOnce(() => Promise.reject(rejection));

      expect(screen.getByTestId("remote-browser-refusal-banner")).toBeDefined();
      expect(screen.getByTestId("remote-browser-refusal-message").textContent).toBe(
        "The page can't take that kind of input.",
      );
      expect(screen.getByTestId("remote-browser-refusal-code").closest("details")).not.toBeNull();
      expect(screen.getByTestId("remote-browser-refusal-code").textContent).toBe("UNSUPPORTED");
      expect(screen.getByTestId("remote-browser-refusal-reason").textContent).toBe(details.reason);
      expect(screen.getByTestId("remote-browser-refusal-remediation").textContent).toBe(
        details.remediation,
      );
    });

    it("shows no remediation when the rejection carries no details", async () => {
      // The message mentions an iframe, so a text-matching heuristic would fabricate a
      // remediation here; the structured path must not.
      const rejection = Object.assign(
        new Error("unsupported operation: point input on iframes is unsupported in v1"),
        { code: "UNSUPPORTED" },
      );

      await clickOnce(() => Promise.reject(rejection));

      expect(screen.getByTestId("remote-browser-refusal-banner")).toBeDefined();
      expect(screen.getByTestId("remote-browser-refusal-code").textContent).toBe("UNSUPPORTED");
      expect(screen.getByTestId("remote-browser-refusal-reason").textContent).toBe("That computer's Ferryx version doesn't support this yet. Update Ferryx on it.");
      expect(screen.queryByTestId("remote-browser-refusal-remediation")).toBeNull();
    });
  });

  it("carries snapshotId and mapRevision on fill and click (R9)", async () => {
    const mockClient = {
      sendCommand: vi.fn().mockResolvedValue({ ok: true }),
      onDriverChanged: vi.fn(() => () => {}),
      onDriverRevoked: vi.fn(() => () => {}),
      onError: vi.fn(() => () => {}),
      onClose: vi.fn(() => () => {}),
      heartbeat: vi.fn().mockResolvedValue({}),
      claimDriver: vi.fn().mockResolvedValue({ leaseEpoch: "10" }),
      releaseDriver: vi.fn().mockResolvedValue({}),
    } as unknown as BrowserClient;

    let capturedDriver!: ReturnType<typeof useRemoteBrowserDriver>;
    function DriverTest() {
      const driver = useRemoteBrowserDriver({
        client: mockClient,
        browserId: "b1",
        browserInstanceId: "bi1",
        desktopEpoch: "1",
        documentGeneration: "1",
        snapshotId: "state-snapshot-42",
        mapRevision: "state-map-7",
      });
      capturedDriver = driver;
      return <button data-testid="claim" onClick={() => driver.claim()} />;
    }

    render(<DriverTest />);
    await act(async () => {
      await capturedDriver.claim();
    });

    // 1. click using driver's default snapshotId and mapRevision
    await act(async () => {
      await capturedDriver.click({ reference: "btn-1" });
    });
    expect(mockClient.sendCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        command: "click",
        params: expect.objectContaining({
          reference: "btn-1",
          snapshotId: "state-snapshot-42",
          mapRevision: "state-map-7",
        }),
      }),
    );

    // 2. click with explicit override of snapshotId and mapRevision
    await act(async () => {
      await capturedDriver.click("btn-2", {
        snapshotId: "explicit-snap-99",
        mapRevision: "explicit-map-88",
      });
    });
    expect(mockClient.sendCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        command: "click",
        params: expect.objectContaining({
          selector: "btn-2",
          snapshotId: "explicit-snap-99",
          mapRevision: "explicit-map-88",
        }),
      }),
    );

    // 3. fill using driver's default snapshotId and mapRevision
    await act(async () => {
      await capturedDriver.fill("input-1", "hello");
    });
    expect(mockClient.sendCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        command: "fill",
        params: expect.objectContaining({
          selector: "input-1",
          value: "hello",
          snapshotId: "state-snapshot-42",
          mapRevision: "state-map-7",
        }),
      }),
    );

    // 4. fill with options carrying snapshotId and mapRevision
    await act(async () => {
      await capturedDriver.fill("input-2", "world", {
        snapshotId: "snap-custom",
        mapRevision: "map-custom",
      });
    });
    expect(mockClient.sendCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        command: "fill",
        params: expect.objectContaining({
          selector: "input-2",
          value: "world",
          snapshotId: "snap-custom",
          mapRevision: "map-custom",
        }),
      }),
    );
  });

  it("drops unrendered frames, sends pause protocol in background, does NOT send frame ACKs while hidden, and resumes cleanly (R10)", async () => {
    function BackgroundResumeHarness() {
      const state = useRemoteBrowser({
        baseUrl: "http://localhost:8080",
        browserId: "b1",
        deviceToken: "mock-token",
      });
      return (
        <div>
          <div data-testid="status">{state.status}</div>
          <div data-testid="imageUrl">{state.imageUrl ?? "none"}</div>
        </div>
      );
    }

    render(<BackgroundResumeHarness />);
    const ws = await waitForSocket(0);
    await establishStreaming(ws);

    // Frame 1 arrives and is acknowledged
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(1, 1)).buffer });
    });
    expect(screen.getByTestId("imageUrl").textContent).not.toBe("none");

    const sentBefore = ws.sentMessages.length;

    // Document becomes hidden (background)
    Object.defineProperty(document, "hidden", { value: true, configurable: true });
    Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // Buffer cleared and status paused
    expect(screen.getByTestId("imageUrl").textContent).toBe("none");
    expect(screen.getByTestId("status").textContent).toBe("paused");

    // Background pause protocol signal sent; NO frame ACKs sent while hidden
    const messagesWhileBackgrounding = ws.sentMessages.slice(sentBefore).map((m) => JSON.parse(m as string));
    expect(messagesWhileBackgrounding).toContainEqual(
      expect.objectContaining({ type: "browserPause", browserId: "b1", streamId: 1 }),
    );
    expect(messagesWhileBackgrounding.filter((m) => m.type === "browserFrameAck")).toHaveLength(0);

    // Unrendered frame arrives while hidden: should be dropped, and NO frame ACK sent
    const sentBeforeDrop = ws.sentMessages.length;
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(2, 1)).buffer });
    });
    // Still empty buffer
    expect(screen.getByTestId("imageUrl").textContent).toBe("none");
    const acksForDropped = ws.sentMessages.slice(sentBeforeDrop).map((m) => JSON.parse(m as string));
    expect(acksForDropped.filter((m) => m.type === "browserFrameAck")).toHaveLength(0);

    // Document returns to visible
    const sentBeforeResume = ws.sentMessages.length;
    Object.defineProperty(document, "hidden", { value: false, configurable: true });
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });

    // Cleanly resumes to streaming with resume signal and without duplicate subscribe
    expect(screen.getByTestId("status").textContent).toBe("streaming");
    const messagesWhileResuming = ws.sentMessages.slice(sentBeforeResume).map((m) => JSON.parse(m as string));
    expect(messagesWhileResuming).toContainEqual(
      expect.objectContaining({ type: "browserResume", browserId: "b1", streamId: 1 }),
    );
    const subscribes = ws.sentMessages.filter((m) => {
      try {
        return JSON.parse(m as string).type === "browserSubscribe";
      } catch {
        return false;
      }
    });
    // Only original subscribe, no double subscribe!
    expect(subscribes.length).toBe(1);
  });

  it("client supports takeSnapshot, pause, and resume protocol operations (R9, R10)", async () => {
    const client = new BrowserClient("ws://localhost:8080/ws");
    const ws = MockWebSocket.instances[MockWebSocket.instances.length - 1];
    await drainAsync();

    // 1. client.takeSnapshot
    const snapshotPromise = client.takeSnapshot("b-snap-test");
    const snapReq = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
    expect(snapReq.type).toBe("browserSnapshot");
    expect(snapReq.browserId).toBe("b-snap-test");
    expect(snapReq.requestId).toBeDefined();

    // Server responds with browserSnapshot message
    await act(async () => {
      ws.onmessage?.({
        data: JSON.stringify({
          type: "browserSnapshot",
          requestId: snapReq.requestId,
          snapshotId: "snap-client-1",
          mapRevision: "55",
          root: { tag: "BODY" },
          elements: [{ id: "e1" }],
        }),
      });
    });

    const snapshotResult = await snapshotPromise;
    expect(snapshotResult.snapshotId).toBe("snap-client-1");
    expect(snapshotResult.mapRevision).toBe("55");

    // 2. client.pause
    client.pause("b-snap-test", 42);
    const pauseMsg = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
    expect(pauseMsg).toEqual({
      type: "browserPause",
      browserId: "b-snap-test",
      streamId: 42,
    });

    // 3. client.resume
    client.resume("b-snap-test", 42);
    const resumeMsg = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
    expect(resumeMsg).toEqual({
      type: "browserResume",
      browserId: "b-snap-test",
      streamId: 42,
    });

    client.close();
  });

  it("acquires snapshot before click and fill when needed and cleanly reconciles integer mapRevision (R9)", async () => {
    const mockClient = {
      sendCommand: vi.fn().mockResolvedValue({ ok: true }),
      takeSnapshot: vi.fn().mockResolvedValue({
        type: "browserSnapshot",
        requestId: "req-auto-snap",
        snapshotId: "snap-auto-acquired",
        mapRevision: 77, // integer on the wire
        root: {},
        elements: [],
      }),
      onDriverChanged: vi.fn(() => () => {}),
      onDriverRevoked: vi.fn(() => () => {}),
      onError: vi.fn(() => () => {}),
      onClose: vi.fn(() => () => {}),
      heartbeat: vi.fn().mockResolvedValue({}),
      claimDriver: vi.fn().mockResolvedValue({ leaseEpoch: "10" }),
      releaseDriver: vi.fn().mockResolvedValue({}),
    } as unknown as BrowserClient;

    let capturedDriver!: ReturnType<typeof useRemoteBrowserDriver>;
    function AutoSnapDriverTest() {
      // Driver created WITHOUT snapshotId or mapRevision
      const driver = useRemoteBrowserDriver({
        client: mockClient,
        browserId: "b-auto",
        browserInstanceId: "bi-auto",
        desktopEpoch: "1",
        documentGeneration: "1",
      });
      capturedDriver = driver;
      return <div />;
    }

    render(<AutoSnapDriverTest />);
    await act(async () => {
      await capturedDriver.claim();
    });

    expect(capturedDriver.snapshotId).toBeNull();
    expect(capturedDriver.mapRevision).toBeNull();

    // 1. click on an element reference when snapshotId is missing: should automatically acquire snapshot
    await act(async () => {
      await capturedDriver.click({ reference: "e1" });
    });

    expect(mockClient.takeSnapshot).toHaveBeenCalledWith("b-auto");
    expect(mockClient.sendCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        command: "click",
        params: expect.objectContaining({
          reference: "e1",
          snapshotId: "snap-auto-acquired",
          mapRevision: "77", // Integer 77 cleanly reconciled to decimal string "77"
        }),
      }),
    );
    expect(capturedDriver.snapshotId).toBe("snap-auto-acquired");
    expect(capturedDriver.mapRevision).toBe("77");

    // 2. fill should now carry the stored snapshotId and mapRevision
    await act(async () => {
      await capturedDriver.fill("e2", "typed text");
    });
    expect(mockClient.sendCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        command: "fill",
        params: expect.objectContaining({
          reference: "e2",
          value: "typed text",
          snapshotId: "snap-auto-acquired",
          mapRevision: "77",
        }),
      }),
    );

    // 3. direct call to driver.takeSnapshot
    mockClient.takeSnapshot = vi.fn().mockResolvedValue({
      type: "browserSnapshot",
      requestId: "req-manual-snap",
      snapshotId: "snap-manual-99",
      mapRevision: "88",
    });
    let explicitSnapResult!: any;
    await act(async () => {
      explicitSnapResult = await capturedDriver.takeSnapshot();
    });
    expect(explicitSnapResult.snapshotId).toBe("snap-manual-99");
    expect(explicitSnapResult.mapRevision).toBe("88");
    expect(capturedDriver.snapshotId).toBe("snap-manual-99");
    expect(capturedDriver.mapRevision).toBe("88");
  });

  it("rejects late-loading frame with older seq and preserves committed frame (R8 exact image load binding)", async () => {
    const handlePointClick = vi.fn();
    const frame1 = makeTestFrame(1, 1, 640, 400);
    frame1.metadata.documentGeneration = "101";
    frame1.metadata.viewportRevision = "201";
    const frame2 = makeTestFrame(2, 1, 640, 400);
    frame2.metadata.documentGeneration = "102";
    frame2.metadata.viewportRevision = "202";

    render(
      <RemoteBrowser
        baseUrl="http://localhost:8080"
        browserId="b1"
        deviceToken="tok-1"
        onPointClick={handlePointClick}
      />,
    );

    const ws = await waitForSocket(0);
    await establishStreaming(ws);

    const viewport = screen.getByTestId("remote-browser-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 640,
      bottom: 400,
      width: 640,
      height: 400,
      x: 0,
      y: 0,
      toJSON: () => {},
    });

    // Frame 1 arrives over network
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(frame1).buffer });
    });
    // Frame 2 arrives before frame 1 finishes rendering
    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(frame2).buffer });
    });

    const img = screen.getByAltText("Remote browser stream");
    // Frame 2's onLoad fires first (it loaded faster)
    await act(async () => {
      fireEvent.load(img);
    });

    // Clicks are now derived from frame 2
    await act(async () => {
      fireEvent.click(viewport, { clientX: 320, clientY: 200 });
    });
    expect(handlePointClick).toHaveBeenCalledTimes(1);
    expect(handlePointClick.mock.calls[0][0].seq).toBe(2);
    expect(handlePointClick.mock.calls[0][0].documentGeneration).toBe("102");
    expect(handlePointClick.mock.calls[0][0].viewportRevision).toBe("202");
  });

  it("enforces bounded renderer frame retention with eviction on streaming and load (R4-11)", async () => {
    let updateSession!: (s: any) => void;
    function Wrapper() {
      const [session, setSession] = useState<any>({
        status: "streaming",
        frame: makeTestFrame(1, 1),
        imageUrl: "blob:frame-1",
        browserState: null,
        hello: null,
        error: null,
        client: null,
        reconnect: vi.fn(),
        sendAck: vi.fn(),
        confirmPresented: vi.fn(),
      });
      updateSession = setSession;
      return <RemoteBrowser session={session} />;
    }

    render(<Wrapper />);
    const viewport = screen.getByTestId("remote-browser-viewport");

    // Stream frames 2 through 6 without calling onLoad on each
    for (let i = 2; i <= 6; i++) {
      await act(async () => {
        updateSession({
          status: "streaming",
          frame: makeTestFrame(i, 1),
          imageUrl: `blob:frame-${i}`,
          browserState: null,
          hello: null,
          error: null,
          client: null,
          reconnect: vi.fn(),
          sendAck: vi.fn(),
          confirmPresented: vi.fn(),
        });
      });
    }

    // Prior to R4-11 fix, framesByUrlRef retained all 6 frames indefinitely!
    // With R4-11 fix, retained frames are bounded (<= 2)
    const retained = Number(viewport.getAttribute("data-retained-frames"));
    expect(retained).toBeLessThanOrEqual(2);

    // Image load on frame 6 commits it and evicts older frames
    const img = screen.getByAltText("Remote browser stream");
    await act(async () => {
      fireEvent.load(img);
    });
    expect(Number(viewport.getAttribute("data-retained-frames"))).toBeLessThanOrEqual(2);

    // When imageUrl is cleared (e.g. backgrounded or disconnected), retained frames are fully cleared
    await act(async () => {
      updateSession({
        status: "closed",
        frame: null,
        imageUrl: null,
        browserState: null,
        hello: null,
        error: null,
        client: null,
        reconnect: vi.fn(),
        sendAck: vi.fn(),
        confirmPresented: vi.fn(),
      });
    });
    expect(Number(viewport.getAttribute("data-retained-frames"))).toBe(0);
  });

  it("enforces driver lease expiry via live sweeper without drive events (R4-13)", async () => {
    vi.useFakeTimers();
    try {
      const mockClient = {
        sendCommand: vi.fn().mockResolvedValue({ ok: true }),
        onDriverChanged: vi.fn(() => () => {}),
        onError: vi.fn(() => () => {}),
        onClose: vi.fn(() => () => {}),
        heartbeat: vi.fn().mockReturnValue(new Promise(() => {})), // Hang heartbeat so lease is not refreshed
        claimDriver: vi.fn().mockResolvedValue({ leaseEpoch: "epoch-sweeper" }),
        releaseDriver: vi.fn().mockResolvedValue({}),
      } as unknown as BrowserClient;

      let capturedDriver!: ReturnType<typeof useRemoteBrowserDriver>;
      function DriverHarness() {
        const driver = useRemoteBrowserDriver({
          client: mockClient,
          browserId: "b1",
          browserInstanceId: "bi1",
          desktopEpoch: "1",
          documentGeneration: "1",
        });
        capturedDriver = driver;
        return <button data-testid="claim" onClick={() => driver.claim()} />;
      }

      render(<DriverHarness />);
      await act(async () => {
        await capturedDriver.claim();
      });

      expect(capturedDriver.driverState).toBe("driving");
      expect(capturedDriver.leaseEpoch).toBe("epoch-sweeper");

      // Advance time past 15s lease TTL without any new drive events
      await act(async () => {
        vi.advanceTimersByTime(16000);
      });

      // Prior to R4-13 fix, driverState remained "driving" indefinitely because no sweeper checked expiresAt!
      // With R4-13 fix, live sweeper transitions to revoked and clears epoch
      expect(capturedDriver.driverState).toBe("revoked");
      expect(capturedDriver.leaseEpoch).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("emits viewer heartbeats independently of driver ownership while streaming (R4-13)", async () => {
    vi.useFakeTimers();
    try {
      render(
        <RemoteBrowser
          baseUrl="http://localhost:8080"
          browserId="b-viewer-hb"
          deviceToken="tok"
        />
      );

      // Advance timers for ticket fetch and socket creation
      while (MockWebSocket.instances.length === 0) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(20);
        });
      }
      const ws = MockWebSocket.instances[0];

      // Send browserHello
      await act(async () => {
        ws.onmessage?.({
          data: JSON.stringify({
            type: "browserHello",
            browserId: "b-viewer-hb",
            browserInstanceId: "bi-1",
            browserServiceEpoch: "1",
            desktopEpoch: "1",
            protocolVersion: 1,
            supportedCommands: ["navigate"],
          }),
        });
        await vi.advanceTimersByTimeAsync(20);
      });

      // Send browserSubscribed
      const subSent = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
      await act(async () => {
        ws.onmessage?.({
          data: JSON.stringify({
            type: "browserSubscribed",
            requestId: subSent.requestId,
            subscriptionId: "sub-1",
            streamId: 1,
            browserId: "b-viewer-hb",
            browserInstanceId: "bi-1",
            browserServiceEpoch: "1",
            desktopEpoch: "1",
            documentGeneration: "1",
            options: { format: "jpeg", quality: 70 },
          }),
        });
        await vi.advanceTimersByTimeAsync(20);
      });

      const beforeCount = ws.sentMessages.filter((m) => {
        try { return JSON.parse(m as string).type === "browserHeartbeat"; } catch { return false; }
      }).length;

      // Advance 5.5 seconds
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5500);
      });

      const afterCount = ws.sentMessages.filter((m) => {
        try { return JSON.parse(m as string).type === "browserHeartbeat"; } catch { return false; }
      }).length;

      // Prior to R4-13 fix, viewer sends 0 heartbeats when not driving!
      // With R4-13 fix, viewer heartbeat is emitted
      expect(afterCount).toBeGreaterThan(beforeCount);

      // The host answers that the tab is gone: say so instead of leaving the last frame up as live.
      const heartbeat = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
      ws.close = () => {
        ws.readyState = 3; // like a tunnelled socket: no close event for our own close
      };
      await act(async () => {
        ws.onmessage?.({
          data: JSON.stringify({
            type: "browserError",
            requestId: heartbeat.requestId,
            code: "BROWSER_NOT_FOUND",
            message: "gone",
            retryable: true,
          }),
        });
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(screen.getByRole("button", { name: "Reconnect" })).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("enforces readiness deadline with teardown if connection stalls in ready/opening (R4-13)", async () => {
    vi.useFakeTimers();
    try {
      render(
        <RemoteBrowser
          baseUrl="http://localhost:8080"
          browserId="b-readiness-stall"
          deviceToken="tok"
        />
      );

      // Advance timers to allow socket ticket & connection opening
      while (MockWebSocket.instances.length === 0) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(20);
        });
      }
      const ws = MockWebSocket.instances[0];

      // Server sends hello so status enters "ready", but subscription stalls
      await act(async () => {
        ws.onmessage?.({
          data: JSON.stringify({
            type: "browserHello",
            browserId: "b-readiness-stall",
            browserInstanceId: "bi-1",
            browserServiceEpoch: "1",
            desktopEpoch: "1",
            protocolVersion: 1,
            supportedCommands: ["navigate"],
          }),
        });
        await vi.advanceTimersByTimeAsync(20);
      });

      // Advance past 10s readiness deadline without subscription confirmation
      await act(async () => {
        await vi.advanceTimersByTimeAsync(11000);
      });

      // Readiness deadline fires and tears down socket
      expect(ws.readyState).toBe(MockWebSocket.CLOSED);
      expect(screen.getByText("Something went wrong. Try again.")).toBeDefined();
      // The transport's own text stays in diagnostics, never on screen.
      expect(screen.queryByText(/Readiness deadline expired/i)).toBeNull();
      // The closed overlay is the only copy: no second line sits under it.
      expect(screen.queryByText("The browser disconnected")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("enforces ACK deadline sweeper when frame presentation stalls without drive events (R4-13)", async () => {
    vi.useFakeTimers();
    try {
      render(
        <RemoteBrowser
          baseUrl="http://localhost:8080"
          browserId="b-ack-stall"
          deviceToken="tok"
        />
      );

      while (MockWebSocket.instances.length === 0) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(20);
        });
      }
      const ws = MockWebSocket.instances[0];

      // Establish stream
      await act(async () => {
        ws.onmessage?.({
          data: JSON.stringify({
            type: "browserHello",
            browserId: "b-ack-stall",
            browserInstanceId: "bi-1",
            browserServiceEpoch: "1",
            desktopEpoch: "1",
            protocolVersion: 1,
            supportedCommands: ["navigate"],
          }),
        });
        await vi.advanceTimersByTimeAsync(20);
      });

      const subSent = JSON.parse(ws.sentMessages[ws.sentMessages.length - 1] as string);
      await act(async () => {
        ws.onmessage?.({
          data: JSON.stringify({
            type: "browserSubscribed",
            requestId: subSent.requestId,
            subscriptionId: "sub-1",
            streamId: 1,
            browserId: "b-ack-stall",
            browserInstanceId: "bi-1",
            browserServiceEpoch: "1",
            desktopEpoch: "1",
            documentGeneration: "1",
            options: { format: "jpeg", quality: 70 },
          }),
        });
        await vi.advanceTimersByTimeAsync(20);
      });

      // Frame arrives over network but img onLoad is NEVER triggered (stalled presentation)
      const testFrame = makeTestFrame(1, 1);
      await act(async () => {
        ws.onmessage?.({ data: encodeFrame(testFrame).buffer });
        await vi.advanceTimersByTimeAsync(20);
      });

      // Advance past 10s ACK deadline without presentation confirmation
      await act(async () => {
        await vi.advanceTimersByTimeAsync(11000);
      });

      // ACK sweeper fires, tearing down stalled client
      expect(ws.readyState).toBe(MockWebSocket.CLOSED);
      expect(screen.getByText("Something went wrong. Try again.")).toBeDefined();
      expect(screen.queryByText(/ACK deadline expired/i)).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("resolves viewport clicks with authoritative geometry via buildPointClickParams and rejects letterbox clicks", () => {
    const frame = makeTestFrame(10, 1);
    // Container: 1000x500. Image: 800x600 (aspect 4:3).
    // containerAspect = 2.0 > imageAspect (1.333) -> letterboxed horizontally
    // renderedHeight = 500, renderedWidth = 500 * (4/3) = 666.67, offsetLeft = (1000 - 666.67)/2 = 166.67.

    // 1. Click in left pillarbox margin (x = 50, y = 250) -> null
    const leftMargin = resolveViewportClickParams(50, 250, 1000, 500, frame, 10);
    expect(leftMargin).toBeNull();

    // 2. Click in right pillarbox margin (x = 950, y = 250) -> null
    const rightMargin = resolveViewportClickParams(950, 250, 1000, 500, frame, 10);
    expect(rightMargin).toBeNull();

    // 3. Click in image center (x = 500, y = 250) -> valid fenced click
    const centerClick = resolveViewportClickParams(500, 250, 1000, 500, frame, 10);
    expect(centerClick).not.toBeNull();
    expect(centerClick!.u).toBeCloseTo(0.5, 2);
    expect(centerClick!.v).toBeCloseTo(0.5, 2);
    expect(centerClick!.geometrySource).toBe("wkSnapshot");
    expect(centerClick!.captureRect).toEqual(frame.metadata.captureRect);
    expect(centerClick!.sequenceNumber).toBe(10);
    expect(centerClick!.seq).toBe(10);
    expect(centerClick!.documentGeneration).toBe(frame.metadata.documentGeneration);
    expect(centerClick!.viewportRevision).toBe(frame.metadata.viewportRevision);

    // 4. Stale frame (seq 5 with lastAckedSeq 10) -> throws stale frame error
    const staleFrame = makeTestFrame(5, 1);
    expect(() =>
      resolveViewportClickParams(500, 250, 1000, 500, staleFrame, 10),
    ).toThrow(/stale/i);
  });
});

describe("review-fix regressions (remote browser)", () => {
  function sub(requestId: string, streamId: number) {
    return JSON.stringify({
      type: "browserSubscribed",
      requestId,
      subscriptionId: "sub-1",
      streamId,
      browserId: "b1",
      browserInstanceId: "bi-1",
      browserServiceEpoch: "1",
      desktopEpoch: "1",
      documentGeneration: "1",
      options: { format: "jpeg" },
    });
  }

  it("B5: pause surfaces a typed BackpressureError code, not message text", () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    ws.bufferedAmount = 2 * 1024 * 1024;
    let thrown: unknown;
    try {
      client.pause("b1", 1);
    } catch (err) {
      thrown = err;
    }
    expect(thrown).toBeInstanceOf(BackpressureError);
    expect((thrown as BackpressureError).code).toBe("BACKPRESSURE");
  });

  it("B7: rejects a response whose type does not match the pending request", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    const claim = client.claimDriver("b1", "sub-1");
    const sent = JSON.parse(ws.sentMessages[0] as string);
    ws.onmessage?.({ data: JSON.stringify({ type: "browserPong", requestId: sent.requestId }) });
    await expect(claim).rejects.toThrow(/Unexpected response type/);
  });

  it("B8: socket error message does not leak the ticket query", () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1?ticket=SECRET");
    const ws = MockWebSocket.instances[0];
    const messages: string[] = [];
    client.onError((err) => messages.push(err instanceof Error ? err.message : err.message));
    ws.onerror?.({});
    expect(messages).toHaveLength(1);
    expect(messages[0]).not.toContain("SECRET");
    expect(messages[0]).toContain("ws://localhost:9000/browser/b1");
  });

  it("B4: client drops frames whose streamId differs from the subscription", async () => {
    const client = new BrowserClient("ws://localhost:9000/browser/b1");
    const ws = MockWebSocket.instances[0];
    const seen: number[] = [];
    client.onFrame((f) => seen.push(f.metadata.streamId));
    const subPromise = client.subscribe({ format: "jpeg" });
    const sent = JSON.parse(ws.sentMessages[0] as string);
    ws.onmessage?.({ data: sub(sent.requestId, 1) });
    await subPromise;
    ws.onmessage?.({ data: encodeFrame(makeTestFrame(1, 2)).buffer });
    ws.onmessage?.({ data: encodeFrame(makeTestFrame(2, 1)).buffer });
    expect(seen).toEqual([1]);
  });

  it("B4: useRemoteBrowser drops frames that arrive before the stream id is known", async () => {
    function Harness() {
      const state = useRemoteBrowser({
        baseUrl: "http://localhost:8080",
        browserId: "b1",
        deviceToken: "mock-token",
      });
      return (
        <div>
          <div data-testid="seq">{state.frame?.seq ?? "none"}</div>
          <div data-testid="has-client">{state.client ? "yes" : "no"}</div>
        </div>
      );
    }
    await act(async () => {
      render(<Harness />);
    });
    const ws = await waitForSocket(0);
    await drainAsync();
    // B3: the client is exposed as soon as it exists, without waiting for an unrelated state change.
    expect(screen.getByTestId("has-client").textContent).toBe("yes");

    await act(async () => {
      ws.onmessage?.({ data: encodeFrame(makeTestFrame(1, 1)).buffer });
      await drainAsync();
    });
    expect(screen.getByTestId("seq").textContent).toBe("none");
  });

  it("B1/B2: switching client releases the old lease and clears snapshot identifiers", async () => {
    const makeClient = (releaseDriver: ReturnType<typeof vi.fn>) =>
      ({
        sendCommand: vi.fn().mockResolvedValue({ ok: true }),
        onDriverChanged: vi.fn(() => () => {}),
        onError: vi.fn(() => () => {}),
        onClose: vi.fn(() => () => {}),
        heartbeat: vi.fn().mockResolvedValue({}),
        claimDriver: vi.fn().mockResolvedValue({ leaseEpoch: "epoch-A" }),
        takeSnapshot: vi.fn().mockResolvedValue({ snapshotId: "snap-A", mapRevision: "5" }),
        releaseDriver,
      }) as unknown as BrowserClient;
    const releaseA = vi.fn().mockResolvedValue({});
    const clientA = makeClient(releaseA);
    const clientB = makeClient(vi.fn().mockResolvedValue({}));

    let driver!: ReturnType<typeof useRemoteBrowserDriver>;
    function Harness({ client }: { client: BrowserClient }) {
      driver = useRemoteBrowserDriver({
        client,
        browserId: "b1",
        browserInstanceId: "bi1",
        desktopEpoch: "1",
        documentGeneration: "1",
      });
      return null;
    }

    let rerender!: (ui: React.ReactElement) => void;
    await act(async () => {
      rerender = render(<Harness client={clientA} />).rerender;
    });
    await act(async () => {
      await driver.claim();
      await driver.takeSnapshot();
    });
    expect(driver.snapshotId).toBe("snap-A");
    expect(releaseA).not.toHaveBeenCalled();

    await act(async () => {
      rerender(<Harness client={clientB} />);
    });
    expect(releaseA).toHaveBeenCalledWith("epoch-A");
    expect(driver.snapshotId).toBeNull();
    expect(driver.mapRevision).toBeNull();
    expect(driver.driverState).toBe("viewing");
  });

  it("B1: socket close clears snapshot identifiers", async () => {
    let closeCb: () => void = () => {};
    const mockClient = {
      onDriverChanged: vi.fn(() => () => {}),
      onError: vi.fn(() => () => {}),
      onClose: vi.fn((cb: () => void) => {
        closeCb = cb;
        return () => {};
      }),
      takeSnapshot: vi.fn().mockResolvedValue({ snapshotId: "snap-1", mapRevision: "7" }),
      releaseDriver: vi.fn().mockResolvedValue({}),
    } as unknown as BrowserClient;
    let driver!: ReturnType<typeof useRemoteBrowserDriver>;
    function Harness() {
      driver = useRemoteBrowserDriver({ client: mockClient, browserId: "b1" });
      return null;
    }
    await act(async () => {
      render(<Harness />);
    });
    await act(async () => {
      await driver.takeSnapshot();
    });
    expect(driver.snapshotId).toBe("snap-1");
    await act(async () => {
      closeCb();
    });
    expect(driver.snapshotId).toBeNull();
    expect(driver.mapRevision).toBeNull();
  });
});
