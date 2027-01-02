// The device checks of todo 4, run against test-peer/. Every line goes to the console and, through
// a tunnel, to the peer's log. Never part of an app build.
import * as Crypto from "expo-crypto";
import { useEffect, useState } from "react";
import { AppState, Platform, ScrollView, Text } from "react-native";
import { RTCPeerConnection } from "react-native-webrtc";

import { createTunnelTransport } from "../../../../packages/remote-core/src/tunnelTransport";
import {
  negotiateWebRtcCarrier,
  tunnelOfferSignal,
  type CreatePeerConnection,
  type PeerConfiguration,
} from "../../../../packages/remote-core/src/webrtcCarrier";
import type { FerryxCore, FerryxTunnel } from "../src";
import { rustInitFailure } from "../src/initFailure";
import { byteCarrier, nativeDirectProbe, tunnelByteStream, tunnelCryptoPort } from "../src/remoteCore";
import config from "./config.json";

const MB = 1024 * 1024;
const TIMEOUT = 15_000;
// Loaded by run(), after it has seen that Rust started: importing the module needs the library.
let core: FerryxCore;
const crypto = tunnelCryptoPort({
  getRandomBytes: (length) => Crypto.getRandomBytes(length),
  sha1: (data) => Crypto.digest(Crypto.CryptoDigestAlgorithm.SHA1, data as Uint8Array<ArrayBuffer>),
});

const direct = (machineId = "test-peer", key: string = config.peerKey, port = config.directPort) => ({
  machineId,
  sessionId: "direct",
  enrollmentEpoch: "1",
  pinnedMachineAttachPublicKey: key,
  directWsUrl: `ws://${config.host}:${port}`,
});
const open = (params = direct(), signal?: AbortSignal) => core.openTunnel(params, { timeoutMs: TIMEOUT, signal });
const text = (value: string) => new TextEncoder().encode(value);

async function readExactly(tunnel: FerryxTunnel, length: number, progress?: { read: number }): Promise<Uint8Array> {
  const bytes = new Uint8Array(length);
  let have = 0;
  while (have < length) {
    const next = await tunnel.read();
    if (next.length === 0) throw new Error(`the stream ended after ${have} of ${length} bytes`);
    bytes.set(next, have);
    have += next.length;
    if (progress) progress.read = have;
  }
  return bytes;
}

async function roundTrip(tunnel: FerryxTunnel, value: string): Promise<string> {
  await tunnel.write(text(value));
  return new TextDecoder().decode(await readExactly(tunnel, text(value).length));
}

async function sha256(bytes: Uint8Array): Promise<string> {
  const digest = await Crypto.digest(Crypto.CryptoDigestAlgorithm.SHA256, bytes as Uint8Array<ArrayBuffer>);
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** 10 MB up and the same 10 MB back, at once. `atFirstMegabyte` runs once, mid-transfer. */
async function exchange(
  tunnel: FerryxTunnel,
  { pauseSeconds, atFirstMegabyte }: { pauseSeconds?: number; atFirstMegabyte?: () => void } = {},
): Promise<string> {
  const payload = new Uint8Array(10 * MB);
  for (let at = 0; at < payload.length; at += 1) payload[at] = (at * 31 + (at >>> 11)) & 0xff;
  await tunnel.write(text(pauseSeconds ? `ECHO ${pauseSeconds}\n` : "ECHO\n"));
  const started = performance.now();
  let midway = atFirstMegabyte;
  let read = 0;
  const progress = {
    written: 0,
    get read() {
      return read;
    },
    set read(value: number) {
      read = value;
      if (value >= MB) {
        midway?.();
        midway = undefined;
      }
    },
  };
  const writing = (async () => {
    for (let at = 0; at < payload.length; at += 256 * 1024) {
      await tunnel.write(payload.subarray(at, at + 256 * 1024));
      progress.written = Math.min(at + 256 * 1024, payload.length);
    }
  })();
  const [echoed] = await Promise.all([readExactly(tunnel, payload.length, progress), writing]).catch((error: unknown) => {
    const millis = Math.round(performance.now() - started);
    throw new Error(`${String(error)} after ${millis} ms, written ${progress.written}, read ${progress.read}`);
  });
  const millis = Math.round(performance.now() - started);
  const [sent, received] = await Promise.all([sha256(payload), sha256(echoed)]);
  if (sent !== received) throw new Error(`hash differs: ${sent} ${received}`);
  return `${payload.length} bytes each way in ${millis} ms, sha256 ${sent}`;
}

async function codeOf(work: Promise<unknown>): Promise<string> {
  try {
    await work;
    return "no error";
  } catch (error) {
    return (error as { code?: string }).code ?? String(error);
  }
}

function expect(actual: string, wanted: string): string {
  if (actual !== wanted) throw new Error(`expected ${wanted}, got ${actual}`);
  return actual;
}

async function run(line: (value: string) => void) {
  const failed = rustInitFailure();
  if (failed) throw new Error(failed);
  core = (require("../src") as typeof import("../src")).core;
  const control = await open();
  const http = createTunnelTransport(tunnelByteStream(control), { crypto });
  const post = async (path: string, body: string) =>
    new TextDecoder().decode((await http.fetchLike(path, { method: "POST", body, timeoutMs: 60_000 })).body);
  const report = async (value: string) => {
    line(value);
    await post("/report", value);
  };
  let failures = 0;
  const check = async (name: string, work: () => Promise<string>) => {
    try {
      await report(`PASS ${name}: ${await work()}`);
    } catch (error) {
      failures += 1;
      await report(`FAIL ${name}: ${error instanceof Error ? error.message : String(error)}`);
    }
  };
  const sample = async (tag: string) => {
    const answer = await post("/sample", tag);
    await report(`SAMPLE ${tag}: ${(JSON.parse(answer) as { sample: string }).sample}`);
  };

  await check("noise handshake and round trip", async () => {
    const tunnel = await open();
    await tunnel.write(text("ECHO\n"));
    const echoed = await roundTrip(tunnel, "안녕 ferryx");
    await tunnel.close();
    return expect(echoed, "안녕 ferryx");
  });
  await check("direct probe port", async () => {
    const answer = await nativeDirectProbe(core)(
      {
        origin: `http://${config.host}:${config.directPort}`,
        machineId: "test-peer",
        enrollmentEpoch: "1",
        machineAttachPublicKey: config.peerKey,
        timeoutMs: TIMEOUT,
      },
      new AbortController().signal,
    );
    return expect(String(answer.ok), "true") + ` ${JSON.stringify(answer)}`;
  });
  await check("x25519 refuses a low-order key", async () => {
    try {
      core.x25519(crypto.randomBytes(32), new Uint8Array(32));
    } catch (error) {
      return (error as Error).message;
    }
    throw new Error("accepted");
  });
  await check("wrong pin: another key than the pinned one", async () =>
    expect(await codeOf(open(direct("test-peer", config.wrongKey))), "MACHINE_KEY_CHANGED"),
  );
  await check("wrong pin: a machine that does not hold the pinned key", async () =>
    expect(await codeOf(open(direct("impostor", config.wrongKey, config.impostorPort))), "MACHINE_KEY_CHANGED"),
  );
  await check("wrong pin: the real responder cannot open message 1", async () =>
    expect(await codeOf(open(direct("first-contact", config.wrongKey))), "UNREACHABLE"),
  );
  await check("10 MB direct", async () => {
    const tunnel = await open();
    const result = await exchange(tunnel);
    await tunnel.close();
    return result;
  });

  /** Many writes in flight at once must arrive in the order of the calls. */
  const overlapping = async (tunnel: FerryxTunnel) => {
    await tunnel.write(text("ECHO\n"));
    const pieces = Array.from({ length: 512 }, (_, index) => new Uint8Array(4096).fill(index % 251));
    const writes = pieces.map((piece) => tunnel.write(piece));
    const [echoed] = await Promise.all([readExactly(tunnel, 512 * 4096), ...writes]);
    const wrong = pieces.findIndex((piece, index) =>
      echoed.subarray(index * 4096, (index + 1) * 4096).some((byte) => byte !== piece[0]),
    );
    await tunnel.close();
    if (wrong >= 0) throw new Error(`write ${wrong} arrived out of order`);
    return "512 writes in call order";
  };
  /** The most bytes a data channel had waiting right after a send. */
  const waiting = { peak: 0 };
  const watched = (configuration: PeerConfiguration) => {
    const peer = new RTCPeerConnection(configuration);
    const create = peer.createDataChannel.bind(peer);
    peer.createDataChannel = (...args: Parameters<typeof create>) => {
      const channel = create(...args);
      const send = channel.send.bind(channel);
      channel.send = ((data: ArrayBuffer) => {
        send(data);
        waiting.peak = Math.max(waiting.peak, channel.bufferedAmount);
      }) as typeof channel.send;
      return channel;
    };
    return peer;
  };
  const overDataChannel = async (signalling = http, port = config.directPort) => {
    const webrtc = await negotiateWebRtcCarrier({
      iceServers: [],
      signal: tunnelOfferSignal(signalling, "qa"),
      createPeerConnection: watched as unknown as CreatePeerConnection,
      random: crypto,
    });
    void webrtc.closed.then((reason) => report(`CARRIER closed: ${reason}`));
    const params = { ...direct("test-peer", config.peerKey, port), sessionId: webrtc.sessionId, directWsUrl: undefined };
    return { webrtc, params };
  };
  const overNewChannel = async (options?: Parameters<typeof exchange>[1]) => {
    const { webrtc, params } = await overDataChannel();
    const tunnel = await core.openTunnelOver(params, byteCarrier(webrtc.carrier), { timeoutMs: TIMEOUT });
    const result = await exchange(tunnel, options);
    await tunnel.close();
    return `${result}, carrier ${await webrtc.closed}`;
  };
  await check("overlapping writes, direct", async () => overlapping(await open()));
  await check("overlapping writes, data channel", async () => {
    const { webrtc, params } = await overDataChannel();
    return overlapping(await core.openTunnelOver(params, byteCarrier(webrtc.carrier), { timeoutMs: TIMEOUT }));
  });
  for (let run = 1; run <= 20; run += 1) {
    await check(`10 MB over a WebRTC data channel, run ${run} of 20`, () => overNewChannel());
  }
  await check("10 MB over a data channel, the peer not reading for 30 s", () => overNewChannel({ pauseSeconds: 30 }));
  await check("10 MB over a data channel, the app in the background for 20 s", async () => {
    const states: string[] = [];
    const watching = AppState.addEventListener("change", (state) => {
      states.push(state);
      void report(`APPSTATE ${state}`);
    });
    try {
      const result = await overNewChannel({ atFirstMegabyte: () => void report("BACKGROUND NOW") });
      return `${result}, app states until the end: ${states.join(",") || "none"}`;
    } finally {
      watching.remove();
    }
  });

  /** 40 MB up to a peer that reads at 2 MiB a second; its hash of what arrived comes back. */
  const upload = async (tunnel: FerryxTunnel) => {
    const payload = new Uint8Array(40 * MB);
    for (let at = 0; at < payload.length; at += 1) payload[at] = (at * 31 + (at >>> 11)) & 0xff;
    const started = performance.now();
    await tunnel.write(text(`SINK ${2 * MB} ${payload.length}\n`));
    for (let at = 0; at < payload.length; at += 256 * 1024) await tunnel.write(payload.subarray(at, at + 256 * 1024));
    const arrived = new TextDecoder().decode(await readExactly(tunnel, 65)).trim();
    const millis = Math.round(performance.now() - started);
    await tunnel.close();
    expect(arrived, await sha256(payload));
    return `${payload.length} bytes in ${millis} ms, sha256 ${arrived}`;
  };
  await check("40 MB upload to a slow reader, direct", async () => upload(await open()));
  await check("40 MB upload to a slow reader, data channel", async () => {
    const { webrtc, params } = await overDataChannel();
    waiting.peak = 0;
    const result = await upload(await core.openTunnelOver(params, byteCarrier(webrtc.carrier), { timeoutMs: TIMEOUT }));
    // Nothing counted means the patch is gone; more than 2 MiB means the sender is not held back.
    if (waiting.peak === 0 || waiting.peak > 2 * MB) throw new Error(`largest waiting amount ${waiting.peak} bytes`);
    return `${result}, largest waiting amount ${waiting.peak} bytes`;
  });

  /** The machine is killed in the middle of an upload: the tunnel must fail, and soon. */
  const killed = async (openVictim: () => Promise<FerryxTunnel>) => {
    const tunnel = await openVictim();
    const chunk = new Uint8Array(256 * 1024);
    await tunnel.write(text(`SINK ${2 * MB} ${40 * MB}\n`));
    for (let at = 0; at < 8 * MB; at += chunk.length) await tunnel.write(chunk);
    // Waiting from before the kill, as a screen's read would be.
    const outcome = tunnel.read().then(
      (bytes) => `read ${bytes.length} bytes as if nothing failed`,
      (error: { code?: string }) => `error ${error.code}`,
    );
    const writing = (async () => {
      for (let at = 8 * MB; at < 40 * MB; at += chunk.length) await tunnel.write(chunk);
    })().catch(() => {});
    expect(await post("/api/v1/victim/kill", ""), '{"killed":true}');
    const started = performance.now();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const limit = new Promise<string>((resolve) => {
      timer = setTimeout(() => resolve("no error within 60 s"), 60_000);
    });
    const result = await Promise.race([outcome, limit]);
    clearTimeout(timer);
    await tunnel.close();
    await writing;
    const millis = Math.round(performance.now() - started);
    expect(result, "error UNREACHABLE");
    return `${result} ${millis} ms after the kill`;
  };
  await check("the machine killed mid-transfer, direct", async () => {
    await post("/api/v1/victim/start", "");
    return killed(() => open(direct("test-peer", config.peerKey, config.directPort + 2)));
  });
  await check("the machine killed mid-transfer, data channel", async () => {
    await post("/api/v1/victim/start", "");
    const signalling = await open(direct("test-peer", config.peerKey, config.directPort + 2));
    const victim = createTunnelTransport(tunnelByteStream(signalling), { crypto });
    const { webrtc, params } = await overDataChannel(victim, config.directPort + 2);
    return killed(() => core.openTunnelOver(params, byteCarrier(webrtc.carrier), { timeoutMs: TIMEOUT }));
  });

  await check("20 tunnels and a data channel opening while JavaScript is blocked 5 s", async () => {
    const { webrtc, params } = await overDataChannel();
    const opening = Array.from({ length: 20 }, () => open());
    opening.push(core.openTunnelOver(params, byteCarrier(webrtc.carrier), { timeoutMs: TIMEOUT }));
    const until = Date.now() + 5_000;
    while (Date.now() < until) {
      // Holding the thread is what is under test.
    }
    const tunnels = await Promise.all(opening);
    await Promise.all(
      tunnels.map(async (tunnel) => {
        await tunnel.write(text("ECHO\n"));
        expect(await roundTrip(tunnel, "after"), "after");
        await tunnel.close();
      }),
    );
    return `${tunnels.length} opened, used and closed`;
  });

  await check("a tunnel dropped without close", async () => {
    await (async () => {
      const dropped = await open();
      await dropped.write(text("ECHO\n"));
      await roundTrip(dropped, "dropped");
    })();
    const collect = (globalThis as { gc?: () => void }).gc;
    for (let round = 0; round < 200; round += 1) {
      // Garbage for Hermes to collect, so that the dropped object's turn comes.
      Array.from({ length: 1_000 }, () => new Uint8Array(1024));
      if (round % 20 === 0) await Promise.resolve();
    }
    collect?.();
    const next = await open();
    await next.write(text("ECHO\n"));
    const echoed = await roundTrip(next, "alive");
    await next.close();
    return `${expect(echoed, "alive")}, gc() ${collect ? "called" : "not available"}`;
  });

  const cycle = async (index: number) => {
    if (index % 5 === 0) {
      // Cancelled while it opens.
      const abort = new AbortController();
      const opening = codeOf(open(direct(), abort.signal));
      abort.abort();
      expect(await opening, "ABORTED");
      return;
    }
    const tunnel = await open();
    await tunnel.write(text("ECHO\n"));
    if (index % 3 === 0) {
      // Closed under a read that is waiting.
      const read = tunnel.read();
      await tunnel.close();
      expect(String((await read).length), "0");
    } else {
      await roundTrip(tunnel, "cycle");
      await Promise.all([tunnel.close(), tunnel.close()]);
    }
    await tunnel.close();
  };
  await check("100 open and close cycles, three times", async () => {
    for (let index = 1; index <= 10; index += 1) await cycle(index);
    await sample("before");
    for (let round = 1; round <= 3; round += 1) {
      for (let index = 1; index <= 100; index += 1) await cycle(index);
      await sample(`after-${round * 100}`);
    }
    return "300 cycles";
  });

  await report(`DONE ${Platform.OS} failures=${failures}`);
  await control.close();
}

export function Checks() {
  const [lines, setLines] = useState<string[]>(["running"]);
  useEffect(() => {
    const line = (value: string) => {
      console.log(`ferryx-qa ${value}`);
      setLines((all) => [...all, value]);
    };
    run(line).catch((error: unknown) => line(`ABORTED ${error instanceof Error ? error.message : String(error)}`));
  }, []);
  return (
    <ScrollView contentContainerStyle={{ padding: 40 }}>
      {lines.map((value, index) => (
        <Text key={index}>{value}</Text>
      ))}
    </ScrollView>
  );
}
