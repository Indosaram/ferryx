// A computer behind the Rust core, in memory: it speaks HTTP and WebSocket over the decrypted
// stream, as the gateway of the daemon does, so the real protocol code of packages/remote-core runs.
import { createHash } from "node:crypto";

import { decodeMuxFrame, encodeMuxFrame, MuxKind, RELAY_MUX_HELLO_OK } from "../../../../../packages/remote-core/src/tunnelMux";

import { FerryxCoreError, type CoreErrorCode, type FerryxTunnel, type NativeByteCarrier, type ProbeRequest, type TunnelParams } from "../../../../modules/ferryx-core/src/core";
import type { TunnelCore } from "../tunnels";

const encode = (text: string) => new TextEncoder().encode(text);

export interface Request {
  method: string;
  path: string;
  headers: Record<string, string>;
  body: string;
  /** The way this request came: a relay session, "direct" or a WebRTC session. */
  via: string;
}

export type Answer = { status: number; body?: unknown; headers?: Record<string, string> } | "hang";

/** The computer's end of one WebSocket. */
export interface ServerSocket {
  path: string;
  via: string;
  received: string[];
  say(text: string): void;
}

/** Two ends of one byte stream. */
function pipe() {
  const inbox: Uint8Array[] = [];
  let waiting: { resolve(bytes: Uint8Array): void; reject(error: Error): void } | null = null;
  let closed = false;
  let failure: Error | null = null;
  const end = (error: Error | null) => {
    if (closed) return;
    closed = true;
    failure = error;
    if (waiting) error ? waiting.reject(error) : waiting.resolve(new Uint8Array());
    waiting = null;
  };
  return {
    push(bytes: Uint8Array) {
      if (closed) return;
      if (waiting) waiting.resolve(bytes);
      else inbox.push(bytes);
      waiting = null;
    },
    end,
    read(): Promise<Uint8Array> {
      const next = inbox.shift();
      if (next) return Promise.resolve(next);
      if (failure) return Promise.reject(failure);
      if (closed) return Promise.resolve(new Uint8Array());
      return new Promise((resolve, reject) => {
        waiting = { resolve, reject };
      });
    },
    get closed() {
      return closed;
    },
  };
}

export function fakeMachine() {
  const requests: Request[] = [];
  const sockets: ServerSocket[] = [];
  const opened: TunnelParams[] = [];
  const probed: ProbeRequest[] = [];
  /** What the pin file of the core holds. */
  const pins = new Map<string, { epoch: string; key: string }>();
  const streams = new Set<{ via: string; break(): void; finish(): void }>();
  let handler: (request: Request) => Answer | Promise<Answer> = () => ({ status: 200, body: {} });
  let refuseTunnel: (params: TunnelParams) => CoreErrorCode | null = () => null;
  let probe: (request: ProbeRequest) => number | CoreErrorCode = () => "UNREACHABLE";

  /** Serves one gateway connection: what is written to it is a request or a WebSocket frame. */
  function serve(via: string, reply: (bytes: Uint8Array) => void) {
    let buffer = Buffer.alloc(0);
    let socket: ServerSocket | null = null;
    return (bytes: Uint8Array) => {
      buffer = Buffer.concat([buffer, bytes]);
      for (;;) {
        if (socket) {
          if (buffer.length < 2) return;
          const short = buffer[1]! & 0x7f;
          const at = short === 126 ? 4 : 2;
          if (buffer.length < at) return;
          const length = short === 126 ? buffer.readUInt16BE(2) : short;
          if (buffer.length < at + 4 + length) return;
          const mask = buffer.subarray(at, at + 4);
          const payload = Buffer.from(buffer.subarray(at + 4, at + 4 + length)).map((byte, index) => byte ^ mask[index % 4]!);
          const opcode = buffer[0]! & 0x0f;
          buffer = buffer.subarray(at + 4 + length);
          if (opcode === 1) socket.received.push(Buffer.from(payload).toString());
          if (opcode === 9) reply(Buffer.concat([Buffer.from([0x8a, payload.length]), payload]));
          continue;
        }
        const end = buffer.indexOf("\r\n\r\n");
        if (end < 0) return;
        const [line = "", ...lines] = buffer.subarray(0, end).toString().split("\r\n");
        const headers = Object.fromEntries(lines.map((text) => [text.slice(0, text.indexOf(":")).toLowerCase(), text.slice(text.indexOf(":") + 1).trim()]));
        const size = Number(headers["content-length"] ?? 0);
        if (buffer.length < end + 4 + size) return;
        const [method = "", path = ""] = line.split(" ");
        const request = { method, path, headers, body: buffer.subarray(end + 4, end + 4 + size).toString(), via };
        buffer = buffer.subarray(end + 4 + size);
        requests.push(request);
        if (headers.upgrade) {
          const accept = createHash("sha1").update(`${headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
          reply(encode(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`));
          socket = {
            path,
            via,
            received: [],
            say: (text) => reply(Buffer.concat([Buffer.from([0x81, encode(text).length]), encode(text)])),
          };
          sockets.push(socket);
          continue;
        }
        void Promise.resolve(handler(request)).then((answer) => {
          if (answer === "hang") return;
          const body = encode(JSON.stringify(answer.body ?? {}));
          reply(Buffer.concat([encode(`HTTP/1.1 ${answer.status} X\r\nContent-Type: application/json\r\nContent-Length: ${body.length}\r\n${Object.entries(answer.headers ?? {}).map(([name, value]) => `${name}: ${value}\r\n`).join("")}\r\n`), body]));
        });
      }
    };
  }

  /** Serves a whole tunnel, which may start with FXMUX1. */
  function serveTunnel(via: string, reply: (bytes: Uint8Array) => void) {
    let take: ((bytes: Uint8Array) => void) | null = null;
    return (bytes: Uint8Array) => {
      if (take) return take(bytes);
      if (!Buffer.from(bytes).toString().startsWith("FXMUX1")) {
        take = serve(via, reply);
        return take(bytes);
      }
      const channels = new Map<number, (bytes: Uint8Array) => void>();
      take = (frame) => {
        const { channel, kind, payload } = decodeMuxFrame(frame)!;
        if (kind === MuxKind.Open) channels.set(channel, serve(via, (data) => reply(encodeMuxFrame(channel, MuxKind.Data, data))));
        if (kind === MuxKind.Data) channels.get(channel)?.(payload);
        if (kind === MuxKind.Ping) reply(encodeMuxFrame(0, MuxKind.Pong, payload));
      };
      reply(RELAY_MUX_HELLO_OK);
    };
  }

  /** The rule of the Rust pin file: another key only with a later enrollment. */
  function checkPin(machineId: string, epoch: string, key: string): void {
    const pin = pins.get(machineId);
    if (pin && pin.key !== key && Number(epoch) <= Number(pin.epoch)) throw new FerryxCoreError("MACHINE_KEY_CHANGED", "pin");
  }

  function tunnel(params: TunnelParams): FerryxTunnel {
    checkPin(params.machineId, params.enrollmentEpoch, params.pinnedMachineAttachPublicKey);
    opened.push(params);
    const refused = refuseTunnel(params);
    if (refused) {
      opened.pop();
      throw new FerryxCoreError(refused, refused);
    }
    pins.set(params.machineId, { epoch: params.enrollmentEpoch, key: params.pinnedMachineAttachPublicKey });
    const down = pipe();
    const write = serveTunnel(params.sessionId, (bytes) => down.push(new Uint8Array(bytes)));
    const stream = { via: params.sessionId, break: () => over(new FerryxCoreError("UNREACHABLE", "cut")), finish: () => over(null) };
    function over(error: Error | null) {
      streams.delete(stream);
      down.end(error);
    }
    streams.add(stream);
    return {
      read: () => down.read(),
      async write(bytes) {
        if (down.closed) throw new FerryxCoreError("UNREACHABLE", "closed");
        write(bytes);
      },
      async close() {
        streams.delete(stream);
        down.end(null);
      },
      get isClosed() {
        return down.closed;
      },
    };
  }

  const core: TunnelCore & { carriers: NativeByteCarrier[] } = {
    carriers: [],
    openTunnel: async (params) => tunnel(params),
    async openTunnelOver(params, carrier) {
      const open = tunnel(params);
      core.carriers.push(carrier);
      return open;
    },
    async probeDirectRoute(request) {
      checkPin(request.machineId, request.enrollmentEpoch, request.machineAttachPublicKey);
      probed.push(request);
      const answer = probe(request);
      if (typeof answer === "string") throw new FerryxCoreError(answer, answer);
      return { rttMs: answer, machineAttachPublicKey: request.machineAttachPublicKey };
    },
    attachPublicKey: async () => "phone-key",
    forgetMachineKey: async (machineId) => void pins.delete(machineId),
  };

  return {
    core,
    requests,
    sockets,
    opened,
    probed,
    pins,
    answer: (next: typeof handler) => void (handler = next),
    refuse: (next: typeof refuseTunnel) => void (refuseTunnel = next),
    probes: (next: typeof probe) => void (probe = next),
    /** `finish` ends every open tunnel that matches as a relay does with an idle one; `cut` breaks it. */
    finish(via: RegExp) {
      for (const stream of [...streams]) if (via.test(stream.via)) stream.finish();
    },
    cut(via: RegExp) {
      for (const stream of [...streams]) if (via.test(stream.via)) stream.break();
    },
    open: () => [...streams].map(({ via }) => via),
  };
}

/** A WebRTC stack whose channel opens as soon as the answer is there. */
export function fakePeer() {
  const channels: { end(): void }[] = [];
  const create = () => {
    const on = new Map<string, Set<(event: { type: string }) => void>>();
    const emitter = () => ({
      addEventListener(type: string, listener: (event: never) => void) {
        on.set(type, (on.get(type) ?? new Set()).add(listener as never));
      },
      removeEventListener(type: string, listener: (event: never) => void) {
        on.get(type)?.delete(listener as never);
      },
    });
    const emit = (type: string) => on.get(type)?.forEach((listener) => listener({ type }));
    const channel = {
      ...emitter(),
      binaryType: "",
      bufferedAmountLowThreshold: 0,
      bufferedAmount: 0,
      readyState: "connecting",
      send() {},
      close() {
        if (channel.readyState === "closed") return;
        channel.readyState = "closed";
        emit("close");
      },
    };
    channels.push({ end: () => channel.close() });
    return {
      ...emitter(),
      iceConnectionState: "new",
      connectionState: "new",
      iceGatheringState: "complete",
      localDescription: { sdp: "offer" },
      createDataChannel: () => channel,
      createOffer: async () => ({ type: "offer" as const, sdp: "offer" }),
      setLocalDescription: async () => {},
      async setRemoteDescription() {
        channel.readyState = "open";
        emit("open");
      },
      close() {},
    };
  };
  return { create, channels };
}
