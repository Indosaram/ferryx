import { bytesToBase64 } from "../src/bytes";
import type { TunnelCryptoPort } from "../src/ports";
import { openTunnelMux, RELAY_MUX_HELLO_OK } from "../src/tunnelMux";
import { createTunnelTransport } from "../src/tunnelTransport";
import { manualClock } from "./manualClock";
import { ScriptedStream } from "./scriptedStream";

const text = (bytes: Uint8Array) => new TextDecoder().decode(bytes);

function fakeCrypto() {
  const hashed: string[] = [];
  const crypto: TunnelCryptoPort = {
    randomBytes: (length) => new Uint8Array(length).fill(7),
    sha1: async (data) => {
      hashed.push(text(data));
      return new Uint8Array(20).fill(3);
    },
  };
  return { crypto, hashed };
}

const ACCEPT = bytesToBase64(new Uint8Array(20).fill(3));

describe("tunnel transport ports", () => {
  it("takes the upgrade key, the accept hash and the frame mask from the crypto port", async () => {
    const stream = new ScriptedStream();
    const { crypto, hashed } = fakeCrypto();
    const opening = createTunnelTransport(stream, { crypto, clock: manualClock() }).openWebSocket("/socket");
    const key = bytesToBase64(new Uint8Array(16).fill(7));
    expect(text(await stream.nextWrite())).toContain(`Sec-WebSocket-Key: ${key}\r\n`);
    stream.push(`HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: ${ACCEPT}\r\n\r\n`);
    const socket = await opening;
    expect(hashed).toEqual([`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`]);

    socket.send(new Uint8Array([1, 2]));
    expect([...(await stream.nextWrite())]).toEqual([0x82, 0x82, 7, 7, 7, 7, 1 ^ 7, 2 ^ 7]);
  });

  it("refuses an upgrade whose accept header does not match, and closes the stream", async () => {
    const stream = new ScriptedStream();
    const opening = createTunnelTransport(stream, { crypto: fakeCrypto().crypto, clock: manualClock() }).openWebSocket("/socket");
    await stream.nextWrite();
    stream.push("HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: forged\r\n\r\n");
    await expect(opening).rejects.toMatchObject({ code: "WEBSOCKET_ACCEPT_MISMATCH" });
    expect(stream.isClosed).toBe(true);
  });

  it("tells how long a refused upgrade asks to wait", async () => {
    const stream = new ScriptedStream();
    const opening = createTunnelTransport(stream, { crypto: fakeCrypto().crypto, clock: manualClock() }).openWebSocket("/socket");
    await stream.nextWrite();
    stream.push("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nContent-Length: 0\r\n\r\n");
    await expect(opening).rejects.toMatchObject({ status: 429, retryAfterSeconds: 42 });
  });

  it("ends a request on the injected clock and never reuses its stream", async () => {
    const stream = new ScriptedStream();
    const clock = manualClock();
    const transport = createTunnelTransport(stream, { crypto: fakeCrypto().crypto, clock });
    const request = transport.fetchLike("/slow", { timeoutMs: 50 });
    await stream.nextWrite();
    clock.advance(50);
    await expect(request).rejects.toMatchObject({ code: "HTTP_TIMEOUT" });
    expect(transport.isClosed).toBe(true);
    await expect(transport.fetchLike("/next")).rejects.toMatchObject({ code: "STREAM_CLOSED" });
  });
});

describe("tunnel mux ports", () => {
  it("refuses a host that does not answer the hello in time", async () => {
    const stream = new ScriptedStream();
    const clock = manualClock();
    const opening = openTunnelMux(stream, { clock, helloTimeoutMs: 100 });
    await stream.nextWrite();
    clock.advance(100);
    await expect(opening).rejects.toMatchObject({ code: "MUX_UNSUPPORTED" });
    expect(stream.isClosed).toBe(true);
  });

  it("ends a session that heard nothing within the silence limit", async () => {
    const stream = new ScriptedStream();
    const clock = manualClock();
    stream.push(RELAY_MUX_HELLO_OK);
    const mux = await openTunnelMux(stream, { clock, pingIntervalMs: 10, silenceLimitMs: 30 });
    clock.advance(20);
    expect(mux.isClosed).toBe(false);
    clock.advance(10);
    expect(await mux.closed).toMatchObject({ code: "MUX_SILENT" });
  });
});
