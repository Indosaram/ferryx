import { createHash } from "node:crypto";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HomeRelay } from "../lib/homeRelay";
import {
  createTunnelTransport,
  SOCKET_ANSWER_MS,
  SOCKET_QUIET_MS,
  type TunnelByteStream,
  type TunnelTransport,
  type TunnelWebSocket,
} from "./attachTunnel";
import { openRelayE2ETransport } from "./relayE2E";
import { RemoteTerminal } from "./RemoteTerminal";

const RELAY = "https://relay.example.test";
const NODE = "https://node-1.relay.example.test";
const HOME: HomeRelay = { homeOrigin: NODE, routeEpoch: 7 };
/** The terminal gives up on a dial after this long and discards the socket that arrives later. */
const TERMINAL_DIAL_MS = 10_000;

type WriteFrame = { type: string; data: string; inputSeq: number; clientInstanceId: string };

/**
 * A daemon's terminal socket behind one relay, showing `text`. It answers the upgrade and every
 * ping until `link.mute` is set.
 */
function daemonStream(text: string) {
  const link = { mute: false };
  const chunks: Uint8Array[] = [];
  const writes: WriteFrame[] = [];
  let pending: ((chunk: Uint8Array) => void) | null = null;
  const push = (chunk: Uint8Array) => {
    if (!pending) return void chunks.push(chunk);
    const resolve = pending;
    pending = null;
    resolve(chunk);
  };
  const frame = (value: unknown) => {
    const body = new TextEncoder().encode(JSON.stringify(value));
    const header = body.length < 126 ? [0x81, body.length] : [0x81, 126, body.length >> 8, body.length & 0xff];
    push(Uint8Array.from([...header, ...body]));
  };
  /** One masked client frame; a terminal's input fits the two short length forms. */
  const receive = (bytes: Uint8Array) => {
    const long = (bytes[1] & 0x7f) === 126;
    const maskAt = long ? 4 : 2;
    const payload = bytes.slice(maskAt + 4).map((byte, index) => byte ^ bytes[maskAt + (index % 4)]);
    if ((bytes[0] & 0x0f) === 0x9) return push(Uint8Array.from([0x8a, payload.length, ...payload]));
    if ((bytes[0] & 0x0f) !== 0x1) return;
    const message = JSON.parse(new TextDecoder().decode(payload)) as WriteFrame;
    if (message.type === "remoteWrite") writes.push(message);
  };
  const stream: TunnelByteStream = {
    write: async (bytes) => {
      if (link.mute) return;
      const key = /Sec-WebSocket-Key: (\S+)/i.exec(new TextDecoder().decode(bytes))?.[1];
      if (!key) return receive(bytes);
      const accept = createHash("sha1").update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
      push(new TextEncoder().encode(
        `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
      ));
      frame({
        type: "remoteStatus", state: "connected", generation: "g1",
        capabilities: ["inputAckV1"], ptyIncarnation: "inc-1", inputEpoch: 1,
      });
      frame({
        type: "grid", cols: 80, rows: 20,
        cursor: { x: 0, y: 0, visible: false, blinking: false, wideTail: false, visualStyle: "block" },
        lines: [{ index: 0, runs: [{ text, fg: null, bg: null, attrs: 0 }] }],
      });
    },
    read: () => chunks.length > 0
      ? Promise.resolve(chunks.shift()!)
      : new Promise<Uint8Array>((resolve) => { pending = resolve; }),
    close: () => push(new Uint8Array(0)),
  };
  return { link, writes, frame, stream };
}

describe("a terminal whose home node is silent", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({
      x: 0, y: 0, width: 800, height: 400, top: 0, right: 800, bottom: 400, left: 0, toJSON: () => ({}),
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  // The canonical relay names the node in every answer: only this client gets nothing from it.
  it.each([
    ["drops its packets", "machine-drops", false],
    ["accepts it and then says nothing", "machine-mute", true],
  ])("uses the canonical relay within its first dial when the node %s", async (_name, machineId, accepts) => {
    let dials = 0;
    const sockets: TunnelWebSocket[] = [];
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      route: { current: () => HOME, answered: () => {} },
      machineId,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: {
        fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
          if (new URL(String(input)).origin === NODE && !accepts) {
            return new Promise<Response>((_, reject) => {
              init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
            });
          }
          return Response.json({ sessionId: "s", ...HOME });
        }) as typeof fetch,
        openTunnel: async ({ relayOrigin }) => {
          if (relayOrigin === NODE) return new Promise<never>(() => {});
          const transport: TunnelTransport = {
            fetchLike: vi.fn(),
            openWebSocket: async () => {
              const socket: TunnelWebSocket = {
                send: vi.fn(), close: vi.fn(), readyState: 1, binaryType: "arraybuffer",
                onopen: null, onmessage: null, onerror: null, onclose: null,
              };
              sockets.push(socket);
              return socket;
            },
            close: vi.fn(),
            isClosed: false,
          };
          return { transport, close: vi.fn() };
        },
      },
    });
    render(
      <RemoteTerminal
        sessionId="s"
        token="device-token"
        createWebSocket={(path) => {
          dials += 1;
          return connection.openWebSocket(path) as never;
        }}
      />,
    );
    await act(async () => { await vi.advanceTimersByTimeAsync(TERMINAL_DIAL_MS - 1); });

    expect(dials).toBe(1);
    expect(sockets).toHaveLength(1);
    // The terminal listens to a socket it keeps, and closes one that came too late.
    expect(sockets[0].onmessage).not.toBeNull();
    expect(sockets[0].close).not.toHaveBeenCalled();
    connection.close();
  });

  it("moves an open terminal to the canonical relay when the node goes silent, and repeats no input the host took", async () => {
    const daemons: { origin: string; daemon: ReturnType<typeof daemonStream> }[] = [];
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      route: { current: () => HOME, answered: () => {} },
      machineId: "machine-goes-silent",
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: {
        // The node still gives sessions: only its open connections are dead.
        fetch: (async () => Response.json({ sessionId: "s", ...HOME })) as typeof fetch,
        openTunnel: async ({ relayOrigin, onSilent }) => {
          const daemon = daemonStream(`via-${relayOrigin === NODE ? "node" : "canonical"}`);
          daemons.push({ origin: relayOrigin, daemon });
          const transport = createTunnelTransport(daemon.stream, onSilent);
          return { transport, close: () => transport.close() };
        },
      },
    });
    render(
      <RemoteTerminal
        sessionId="s"
        token="device-token"
        createWebSocket={(path) => connection.openWebSocket(path) as never}
      />,
    );
    const grid = () => screen.getByTestId("remote-terminal-grid");
    // The upgrade is checked with real cryptography, so these waits are for its result. React holds
    // every render back until an act ends, so each look comes after an act and never inside one.
    const until = (check: () => void) => vi.waitFor(async () => {
      await act(async () => {});
      check();
    }, { timeout: 10_000 });

    await until(() => expect(grid().textContent).toContain("via-node"));
    const node = daemons[0].daemon;
    fireEvent.keyDown(grid(), { key: "a" });
    await until(() => expect(node.writes).toHaveLength(1));
    const [{ clientInstanceId }] = node.writes;

    // A healthy terminal stays on the node, however long it has nothing to say.
    await act(async () => { await vi.advanceTimersByTimeAsync(10 * 60_000); });
    expect(daemons.map(({ origin }) => origin)).toEqual([NODE]);

    await act(async () => {
      node.frame({ type: "inputAck", clientInstanceId, ptyIncarnation: "inc-1", inputEpoch: 1, acceptedSeq: 1, committedSeq: 1 });
      await vi.advanceTimersByTimeAsync(0);
    });
    node.link.mute = true;
    const silentSince = Date.now();
    await act(async () => { await vi.advanceTimersByTimeAsync(SOCKET_QUIET_MS + SOCKET_ANSWER_MS); });
    await until(() => expect(grid().textContent).toContain("via-canonical"));
    expect(daemons.map(({ origin }) => origin)).toEqual([NODE, RELAY]);
    const canonical = daemons[1].daemon;
    fireEvent.keyDown(grid(), { key: "b" });
    await until(() => expect(canonical.writes).toHaveLength(1));
    expect(Date.now() - silentSince).toBeLessThan(60_000);
    expect(canonical.writes[0]).toMatchObject({ data: "b", inputSeq: 2, clientInstanceId });
    expect(node.writes.map(({ data }) => data)).toEqual(["a"]);
    connection.close();
  });
});
