import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriCore = vi.hoisted(() => ({ invoke: vi.fn() }));
const tauriEvent = vi.hoisted(() => ({ listen: vi.fn() }));

vi.mock("@tauri-apps/api/core", () => ({ invoke: tauriCore.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: tauriEvent.listen }));

import {
  attachLiveVoicePort,
  chunkPcm16Bytes,
  createPcm16PlaybackQueue,
  desktopLiveVoicePort,
  float32ToPcm16Le,
  getAttachedLiveVoicePort,
  isLiveVoiceConnectionError,
  isLiveVoiceReconnectableClose,
  LIVE_VOICE_IN_SAMPLE_RATE_HZ,
  LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
  liveVoiceClosePlainError,
  liveVoicePlainError,
  mobileNativeLiveVoicePort,
  NATIVE_LIVE_VOICE_EVENT,
  pcm16LeToFloat32,
  remoteLiveVoicePort,
  type LiveVoiceCapabilities,
  type LiveVoiceServerEvent,
  type LiveVoiceSessionStartResponse,
  type LiveVoiceSocketLike,
  type PlaybackAudioBufferSource,
  type PlaybackAudioContextLike,
} from "./liveVoiceClient";
import type { VoiceFetch } from "./voiceCallPort";

const sampleCaps: LiveVoiceCapabilities = {
  available: true,
  defaultProvider: "openai",
  providers: [
    {
      provider: "openai",
      available: true,
      source: "file",
      model: "gpt-realtime",
      defaultVoice: "marin",
      voices: ["marin", "alloy"],
      transports: ["pcm_ws"],
    },
    {
      provider: "gemini",
      available: true,
      source: "file",
      model: "gemini-2.5-flash-native-audio-preview-12-2025",
      defaultVoice: "Kore",
      voices: ["Kore", "Puck", "Charon"],
      transports: ["pcm_ws"],
    },
  ],
  settings: { provider: "auto", voice: null, model: null },
};

const sampleSession: LiveVoiceSessionStartResponse = {
  sessionId: "live-sess-1",
  provider: "openai",
  transport: "pcm_ws",
  model: "gpt-realtime",
  voice: "marin",
  sampleRateInHz: LIVE_VOICE_IN_SAMPLE_RATE_HZ,
  sampleRateOutHz: LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
  threadId: "thread-1",
  pendingDecisionCount: 2,
  wsUrl: "ws://127.0.0.1:43210/api/v1/voice/live/live-sess-1",
};

function makeFakeSocket(initialState = 1) {
  const sent: Array<string | Uint8Array> = [];
  const socket: Omit<LiveVoiceSocketLike, "readyState" | "onopen" | "onmessage" | "onclose"> & {
    readyState: number;
    onopen: ((event: Event) => void) | null;
    onmessage: ((event: MessageEvent) => void) | null;
    onclose: ((event: CloseEvent) => void) | null;
    emitMessage: (data: unknown) => void;
    emitOpen: () => void;
    emitClose: (reason?: string) => void;
    closedCalls: Array<{ code?: number; reason?: string }>;
  } = {
    readyState: initialState,
    binaryType: "blob",
    onopen: null,
    onmessage: null,
    onerror: null,
    onclose: null,
    closedCalls: [],
    send: vi.fn((data: string | ArrayBufferLike | Blob | ArrayBufferView) => {
      if (typeof data === "string") {
        sent.push(data);
      } else if (data instanceof Uint8Array) {
        sent.push(data.slice());
      } else if (ArrayBuffer.isView(data)) {
        sent.push(new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice());
      }
    }) as unknown as LiveVoiceSocketLike["send"],
    close: vi.fn((code?: number, reason?: string) => {
      socket.readyState = 3;
      socket.closedCalls.push({ code, reason });
    }),
    emitOpen() {
      socket.readyState = 1;
      socket.onopen?.(new Event("open"));
    },
    emitMessage(data: unknown) {
      socket.onmessage?.({ data } as MessageEvent);
    },
    emitClose(reason = "") {
      socket.readyState = 3;
      socket.onclose?.({ reason } as CloseEvent);
    },
  };
  return { socket, sent };
}

function makeFakePlaybackContext() {
  const started: Array<{ when?: number; source: PlaybackAudioBufferSource; samples: Float32Array }> = [];
  const stopped: PlaybackAudioBufferSource[] = [];
  let closed = false;
  let currentTime = 1.0;

  const ctx: PlaybackAudioContextLike = {
    get currentTime() {
      return currentTime;
    },
    state: "running",
    destination: { kind: "dest" },
    close: vi.fn(async () => {
      closed = true;
    }),
    createBuffer: (_channels: number, length: number) => {
      const channelData = new Float32Array(length);
      return {
        getChannelData: () => channelData,
      };
    },
    createBufferSource: () => {
      let assignedSamples = new Float32Array(0);
      const source: PlaybackAudioBufferSource = {
        get buffer() {
          return assignedSamples;
        },
        set buffer(value: unknown) {
          const buf = value as { getChannelData: (ch: number) => Float32Array };
          assignedSamples = buf.getChannelData(0).slice();
        },
        onended: null,
        connect: vi.fn(),
        start: vi.fn((when?: number) => {
          started.push({ when, source, samples: assignedSamples });
        }),
        stop: vi.fn(() => {
          stopped.push(source);
        }),
        disconnect: vi.fn(),
      };
      return source;
    },
  };

  return {
    ctx,
    started,
    stopped,
    isClosed: () => closed,
    setTime: (t: number) => {
      currentTime = t;
    },
  };
}

beforeEach(() => {
  tauriCore.invoke.mockReset();
  tauriEvent.listen.mockReset();
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("PCM16 LE codecs & chunking", () => {
  it("converts Float32 samples to PCM16 LE and back with clamping", () => {
    const input = new Float32Array([-1.5, -1, -0.5, 0, 0.5, 1, 2.5, Number.NaN]);
    const bytes = float32ToPcm16Le(input);
    expect(bytes.byteLength).toBe(input.length * 2);

    const view = new DataView(bytes.buffer);
    expect(view.getInt16(0, true)).toBe(-32768);
    expect(view.getInt16(2, true)).toBe(-32768);
    expect(view.getInt16(6, true)).toBe(0);
    expect(view.getInt16(10, true)).toBe(32767);
    expect(view.getInt16(12, true)).toBe(32767);
    expect(view.getInt16(14, true)).toBe(0);

    const roundtrip = pcm16LeToFloat32(bytes);
    expect(roundtrip[0]).toBeCloseTo(-1, 3);
    expect(roundtrip[2]).toBeCloseTo(-0.5, 3);
    expect(roundtrip[3]).toBe(0);
    expect(roundtrip[4]).toBeCloseTo(0.5, 3);
    expect(roundtrip[5]).toBeCloseTo(1, 3);
  });

  it("splits PCM16 buffers on 2-byte sample boundaries", () => {
    const payload = new Uint8Array(11);
    const chunks = chunkPcm16Bytes(payload, 5);
    expect(chunks.map((c) => c.byteLength)).toEqual([4, 4, 2]);
  });
});

describe("Pcm16PlaybackQueue", () => {
  it("schedules gapless chunks and flushes immediately on cutPlayback barge-in", () => {
    const fake = makeFakePlaybackContext();
    const queue = createPcm16PlaybackQueue({
      sampleRate: 24_000,
      createContext: () => fake.ctx,
    });

    // Two 100ms chunks (2400 samples = 4800 bytes each)
    const chunkA = float32ToPcm16Le(new Float32Array(2400).fill(0.25));
    const chunkB = float32ToPcm16Le(new Float32Array(2400).fill(-0.25));

    queue.enqueuePcm16(chunkA);
    queue.enqueuePcm16(chunkB);

    expect(fake.started).toHaveLength(2);
    expect(fake.started[0]?.when).toBeCloseTo(1.0, 4);
    expect(fake.started[1]?.when).toBeCloseTo(1.1, 4);
    expect(queue.activeCount()).toBe(2);

    queue.cutPlayback();
    expect(fake.stopped).toHaveLength(2);
    expect(queue.activeCount()).toBe(0);

    // Scheduling after barge-in resumes from currentTime cleanly.
    fake.setTime(2.5);
    queue.enqueuePcm16(chunkA);
    expect(fake.started[2]?.when).toBeCloseTo(2.5, 4);

    queue.close();
    expect(fake.isClosed()).toBe(true);
    expect(queue.activeCount()).toBe(0);
  });
});

describe("desktopLiveVoicePort", () => {
  it("drives cmd_voice_live_* IPC, loopback WS PCM16 uplink/downlink, barge-in, typed text, and mute", async () => {
    tauriCore.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_voice_live_capabilities") return sampleCaps;
      if (command === "cmd_voice_live_start") return sampleSession;
      if (command === "cmd_voice_live_stop") return undefined;
      throw new Error(`unexpected command ${command}`);
    });

    const { socket, sent } = makeFakeSocket(0);
    const fakeAudio = makeFakePlaybackContext();
    let emitMicChunk = null as ((pcm: Uint8Array) => void) | null;
    let checkMuted = null as (() => boolean) | null;
    const stopMic = vi.fn();

    const port = desktopLiveVoicePort({
      createWebSocket: () => {
        queueMicrotask(() => socket.emitOpen());
        return socket;
      },
      createPlaybackQueue: (rate) => createPcm16PlaybackQueue({ sampleRate: rate, createContext: () => fakeAudio.ctx }),
      startMicCapture: async ({ onPcm16, isMuted }) => {
        emitMicChunk = onPcm16;
        checkMuted = isMuted;
        return stopMic;
      },
    });

    await expect(port.capabilities()).resolves.toEqual(sampleCaps);
    const session = await port.startSession({
      threadId: "thread-1",
      activeSessionRef: "local:sess-9",
      activeSessionTitle: "Auth refactor",
    });
    expect(tauriCore.invoke).toHaveBeenCalledWith("cmd_voice_live_start", {
      request: {
        includePendingDecisions: true,
        threadId: "thread-1",
        activeSessionRef: "local:sess-9",
        activeSessionTitle: "Auth refactor",
      },
    });

    const events: LiveVoiceServerEvent[] = [];
    const channel = await port.openAudioChannel(session, {
      onEvent: (event) => events.push(event),
    });

    // Uplink PCM16 sent as binary frame
    const upChunk = float32ToPcm16Le(new Float32Array([0.2, -0.2]));
    emitMicChunk?.(upChunk);
    expect(sent[0]).toBeInstanceOf(Uint8Array);
    expect((sent[0] as Uint8Array).byteLength).toBe(4);

    // Mute suppresses uplink frames
    await channel.setMuted(true);
    expect(checkMuted?.()).toBe(true);
    emitMicChunk?.(upChunk);
    expect(sent).toHaveLength(1);

    // Downlink 24kHz PCM16 scheduled onto playback queue
    const downChunk = float32ToPcm16Le(new Float32Array(240).fill(0.4));
    socket.emitMessage(downChunk.buffer);
    expect(fakeAudio.started).toHaveLength(1);

    // Barge-in flushes playback immediately and sends JSON event
    await channel.bargeIn();
    expect(fakeAudio.stopped).toHaveLength(1);
    expect(sent[1]).toBe(JSON.stringify({ type: "barge_in" }));

    // Typed text sends typed_text JSON event
    await expect(channel.sendTypedText("approve option 1")).resolves.toBe(true);
    expect(sent[2]).toBe(JSON.stringify({ type: "typed_text", text: "approve option 1" }));

    // Server events & barge_in_ack flush playback
    socket.emitMessage(downChunk.buffer);
    expect(fakeAudio.started).toHaveLength(2);
    socket.emitMessage(JSON.stringify({ type: "barge_in_ack" }));
    expect(fakeAudio.stopped).toHaveLength(2);
    expect(events).toEqual([{ type: "barge_in_ack" }]);

    await channel.close("user_hangup");
    expect(stopMic).toHaveBeenCalledOnce();
    expect(sent[3]).toBe(JSON.stringify({ type: "stop", reason: "user_hangup" }));
    expect(socket.closedCalls).toHaveLength(1);

    await port.stopSession(session.sessionId);
    expect(tauriCore.invoke).toHaveBeenCalledWith("cmd_voice_live_stop", { sessionId: "live-sess-1" });
  });
});

describe("remoteLiveVoicePort", () => {
  it("calls /api/v1/voice/live/* HTTP routes and streams over an open TunnelWebSocket", async () => {
    const calls: Array<{ path: string; method?: string; body?: string }> = [];
    const fetchLike: VoiceFetch = async (path, init) => {
      calls.push({ path, method: init?.method, body: init?.body });
      if (path === "/api/v1/voice/live/capabilities") {
        return { status: 200, body: JSON.stringify(sampleCaps) };
      }
      if (path === "/api/v1/voice/live/sessions") {
        return { status: 200, body: JSON.stringify({ ...sampleSession, wsUrl: undefined }) };
      }
      if (path === "/api/v1/voice/live/live-sess-1/stop") {
        return { status: 200, body: JSON.stringify({ stopped: true }) };
      }
      return { status: 404, body: JSON.stringify({ error: { message: "not found" } }) };
    };

    const { socket, sent } = makeFakeSocket(1); // TunnelWebSocket is already OPEN
    const openedPaths: string[] = [];
    const port = remoteLiveVoicePort(
      fetchLike,
      async (path) => {
        openedPaths.push(path);
        return socket;
      },
      {
        startMicCapture: async () => () => undefined,
        createPlaybackQueue: () => createPcm16PlaybackQueue({ createContext: () => makeFakePlaybackContext().ctx }),
      },
    );

    const caps = await port.capabilities();
    expect(caps.defaultProvider).toBe("openai");

    const session = await port.startSession({ provider: "gemini" });
    expect(calls[1]).toEqual({
      path: "/api/v1/voice/live/sessions",
      method: "POST",
      body: JSON.stringify({ includePendingDecisions: true, provider: "gemini" }),
    });

    const received: LiveVoiceServerEvent[] = [];
    const channel = await port.openAudioChannel(session, {
      onEvent: (event) => received.push(event),
    });
    expect(openedPaths).toEqual(["/api/v1/voice/live/live-sess-1"]);

    socket.emitMessage(
      JSON.stringify({ type: "caption_delta", role: "assistant", itemId: "item-1", delta: "Approving now." }),
    );
    expect(received).toEqual([
      { type: "caption_delta", role: "assistant", itemId: "item-1", delta: "Approving now." },
    ]);

    await channel.sendTypedText("status");
    expect(sent[0]).toBe(JSON.stringify({ type: "typed_text", text: "status" }));

    await channel.close();
    await port.stopSession(session.sessionId);
    expect(calls[2]).toEqual({
      path: "/api/v1/voice/live/live-sess-1/stop",
      method: "POST",
      body: JSON.stringify({}),
    });
  });
});

describe("mobileNativeLiveVoicePort", () => {
  it("delegates to native_live_audio_* commands and buffers early Tauri events inside the mobile shell", async () => {
    let listener = null as ((event: { payload: LiveVoiceServerEvent }) => void) | null;
    const unlisten = vi.fn();

    tauriCore.invoke.mockImplementation(async (command: string) => {
      if (command === "native_live_audio_start") {
        // Simulate an early `ready` event emitted before openAudioChannel attaches.
        listener?.({
          payload: {
            type: "ready",
            sessionId: "native-1",
            provider: "gemini",
            sampleRateInHz: 16_000,
            sampleRateOutHz: 24_000,
            pendingDecisionCount: 1,
          },
        });
        return { ...sampleSession, sessionId: "native-1", provider: "gemini", wsUrl: undefined };
      }
      if (
        command === "native_live_audio_barge_in" ||
        command === "native_live_audio_set_muted" ||
        command === "native_live_audio_stop"
      ) {
        return undefined;
      }
      throw new Error(`unexpected command ${command}`);
    });

    const fallback = {
      capabilities: vi.fn(async () => sampleCaps),
      startSession: vi.fn(),
      stopSession: vi.fn(),
      openAudioChannel: vi.fn(),
    };

    const port = mobileNativeLiveVoicePort(fallback, {
      isMobileShell: () => true,
      listenEvents: async (name, handler) => {
        expect(name).toBe(NATIVE_LIVE_VOICE_EVENT);
        listener = handler;
        return unlisten;
      },
    });

    await expect(port.capabilities()).resolves.toEqual(sampleCaps);
    const session = await port.startSession({ provider: "gemini" });
    expect(fallback.startSession).not.toHaveBeenCalled();

    const received: LiveVoiceServerEvent[] = [];
    const channel = await port.openAudioChannel(session, {
      onEvent: (event) => received.push(event),
    });

    // Early buffered event was replayed immediately upon attach.
    expect(received).toHaveLength(1);
    expect(received[0]?.type).toBe("ready");

    // Subsequent events stream live.
    listener?.({ payload: { type: "tool_status", name: "approve", summary: "Approving…" } });
    expect(received[1]).toEqual({ type: "tool_status", name: "approve", summary: "Approving…" });

    await expect(channel.sendTypedText("hello")).resolves.toBe(false);
    await channel.bargeIn();
    expect(tauriCore.invoke).toHaveBeenCalledWith("native_live_audio_barge_in", { sessionId: "native-1" });

    // Local cutPlayback does not loop back into native_live_audio_barge_in.
    tauriCore.invoke.mockClear();
    channel.cutPlayback();
    expect(tauriCore.invoke).not.toHaveBeenCalled();

    await channel.setMuted(true);
    expect(tauriCore.invoke).toHaveBeenCalledWith("native_live_audio_set_muted", { sessionId: "native-1", muted: true });

    await channel.close();
    expect(unlisten).toHaveBeenCalledOnce();
    expect(tauriCore.invoke).toHaveBeenCalledWith("native_live_audio_stop", { sessionId: "native-1" });
  });

  it("falls back to remoteLiveVoicePort when outside the mobile shell or when native_live_audio_start fails", async () => {
    const fallbackChannel = {
      sendTypedText: vi.fn(async () => true),
      bargeIn: vi.fn(async () => undefined),
      cutPlayback: vi.fn(),
      setMuted: vi.fn(async () => undefined),
      close: vi.fn(async () => undefined),
    };
    const fallback = {
      capabilities: vi.fn(async () => sampleCaps),
      startSession: vi.fn(async () => sampleSession),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async () => fallbackChannel),
    };

    // Outside mobile shell -> direct delegation
    const browserPort = mobileNativeLiveVoicePort(fallback, { isMobileShell: () => false });
    const browserSession = await browserPort.startSession();
    expect(fallback.startSession).toHaveBeenCalledTimes(1);
    await browserPort.openAudioChannel(browserSession, { onEvent: () => undefined });
    await browserPort.stopSession(browserSession.sessionId);
    expect(fallback.stopSession).toHaveBeenCalledWith(sampleSession.sessionId);

    // Inside mobile shell, iOS WebView returns structured CarError LIVE_UNAVAILABLE -> seamless fallback
    const unlisten = vi.fn();
    tauriCore.invoke.mockRejectedValueOnce({
      code: "LIVE_UNAVAILABLE",
      message: "Native iOS WebView live audio bridge is unavailable; falling back to WebView audio.",
    });
    const nativeFailPort = mobileNativeLiveVoicePort(fallback, {
      isMobileShell: () => true,
      listenEvents: async () => unlisten,
    });
    const fallbackSession = await nativeFailPort.startSession();
    expect(unlisten).toHaveBeenCalledOnce();
    expect(fallback.startSession).toHaveBeenCalledTimes(2);
    expect(fallbackSession.sessionId).toBe(sampleSession.sessionId);

    // TIMEOUT must stop the Android foreground service and NOT open a competing WebView session
    const unlistenTimeout = vi.fn();
    tauriCore.invoke.mockRejectedValueOnce({ code: "TIMEOUT", message: "timed out" });
    tauriCore.invoke.mockResolvedValueOnce(undefined);
    const timeoutPort = mobileNativeLiveVoicePort(fallback, {
      isMobileShell: () => true,
      listenEvents: async () => unlistenTimeout,
    });
    await expect(timeoutPort.startSession()).rejects.toEqual({ code: "TIMEOUT", message: "timed out" });
    expect(unlistenTimeout).toHaveBeenCalledOnce();
    expect(tauriCore.invoke).toHaveBeenCalledWith("native_live_audio_stop", { sessionId: "" });
    expect(fallback.startSession).toHaveBeenCalledTimes(2);

    // Permanent permission refusal must NOT silently double-start over HTTP
    const unlistenDenied = vi.fn();
    tauriCore.invoke.mockRejectedValueOnce({ code: "NOT_PERMITTED", message: "denied" });
    const deniedPort = mobileNativeLiveVoicePort(fallback, {
      isMobileShell: () => true,
      listenEvents: async () => unlistenDenied,
    });
    await expect(deniedPort.startSession()).rejects.toEqual({ code: "NOT_PERMITTED", message: "denied" });
    expect(fallback.startSession).toHaveBeenCalledTimes(2);
  });

  it("attaches and retrieves LiveVoicePort via WeakMap without mutating target shape", () => {
    const voicePort = { status: vi.fn() };
    const livePort = mobileNativeLiveVoicePort(null, { isMobileShell: () => false });
    expect(getAttachedLiveVoicePort(voicePort)).toBeNull();
    attachLiveVoicePort(voicePort, livePort);
    expect(getAttachedLiveVoicePort(voicePort)).toBe(livePort);
    expect(Object.keys(voicePort)).toEqual(["status"]);
  });

  it("maps live voice errors and close reasons by code without leaking raw backend prose", () => {
    const apiKeyErr = liveVoicePlainError(
      { code: "invalid_api_key", message: "Incorrect API key provided: sk-***" },
      "Couldn't start live voice.",
    );
    expect(apiKeyErr.text).toBe("The voice service rejected the saved API key. Check your voice settings.");
    expect(apiKeyErr.detail).toContain("invalid_api_key");

    expect(isLiveVoiceConnectionError({ code: "TRANSPORT_ERROR" })).toBe(true);
    expect(isLiveVoiceConnectionError({ code: "UPSTREAM_STREAM_ERROR" })).toBe(true);
    expect(isLiveVoiceConnectionError({ code: "invalid_api_key" })).toBe(false);
    expect(isLiveVoiceConnectionError({ code: "SUPERVISOR_HOLDER_OUTDATED" })).toBe(false);
    expect(isLiveVoiceConnectionError({ code: "SUPERVISOR_HOLDER_REPAIR_REQUIRED" })).toBe(false);
    expect(isLiveVoiceConnectionError({ code: "UNAUTHORIZED" })).toBe(false);
    expect(isLiveVoiceConnectionError({ code: "MACHINE_KEY_CHANGED" })).toBe(false);
    expect(isLiveVoiceConnectionError({ code: "PLAN_LIMIT" })).toBe(false);

    expect(isLiveVoiceReconnectableClose("upstream_closed")).toBe(true);
    expect(isLiveVoiceReconnectableClose("client_stop")).toBe(false);
    expect(isLiveVoiceReconnectableClose("device_revoked")).toBe(false);
    expect(isLiveVoiceReconnectableClose("unauthorized")).toBe(false);
    expect(isLiveVoiceReconnectableClose("repair_required")).toBe(false);
    expect(isLiveVoiceReconnectableClose("update_required")).toBe(false);
    expect(isLiveVoiceReconnectableClose("plan_limit")).toBe(false);

    const revoked = liveVoiceClosePlainError("device_revoked");
    expect(revoked.text).toBe("This device's access was revoked. Pair it again.");
    expect(revoked.detail).toBe("device_revoked");
  });
});
