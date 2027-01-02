// Live Voice V2 client: shared wire types matching `crates/ferryx-hub/src/live_voice/types.rs`,
// pure PCM16 LE codecs & streaming playback queue with instant barge-in flush, and three
// transport adapters (desktop Tauri IPC + loopback WS, remote HTTP + Noise IK/HTTPS WS, and
// native mobile Tauri Bluetooth/background audio with automatic fallback).
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type { TunnelWebSocket } from "../remote/attachTunnel";
import { isSupervisorConnectionFailure, supervisorActionNeeded } from "./supervisorConnection";
import { errorDetail, plainError, userFacingCode, type PlainError } from "./userFacingError";
import { resample } from "./voiceCall";
import type { VoiceFetch } from "./voiceCallPort";

export const LIVE_VOICE_IN_SAMPLE_RATE_HZ = 16_000;
export const LIVE_VOICE_OUT_SAMPLE_RATE_HZ = 24_000;
export const LIVE_VOICE_CHANNELS = 1;
export const LIVE_VOICE_MAX_PCM_FRAME_BYTES = 64 * 1024;
export const LIVE_VOICE_MAX_TEXT_BYTES = 16 * 1024;

export const DEFAULT_OPENAI_LIVE_MODEL = "gpt-realtime";
export const DEFAULT_OPENAI_LIVE_VOICE = "marin";
export const DEFAULT_GEMINI_LIVE_MODEL = "gemini-2.5-flash-native-audio-preview-12-2025";
export const DEFAULT_GEMINI_LIVE_VOICE = "Kore";
export const DEFAULT_CODEX_LIVE_MODEL = "gpt-realtime-1.5";
export const DEFAULT_CODEX_LIVE_VOICE = "alloy";

export const NATIVE_LIVE_VOICE_EVENT = "ferryx:live-voice-event";

export type LiveVoiceProvider = "openai" | "gemini" | "codex";
export type LiveVoiceProviderPreference = "auto" | "openai" | "gemini" | "codex";
export type LiveVoiceTransport = "pcm_ws" | "openai_webrtc";
export type LiveVoiceKeySource = "file" | "environment" | "codex";
export type LiveVoiceState = "listening" | "thinking" | "speaking" | "waiting";
export type LiveVoiceCaptionRole = "user" | "assistant";

export interface SpeechKeyState {
  readonly saved: boolean;
  readonly source: "file" | "environment" | null;
}

export interface LiveVoiceKeyStates {
  readonly openai: SpeechKeyState;
  readonly gemini: SpeechKeyState;
  readonly codex: boolean;
}

export interface LiveVoiceProviderCapability {
  readonly provider: LiveVoiceProvider;
  readonly available: boolean;
  readonly source: LiveVoiceKeySource | null;
  readonly model: string;
  readonly defaultVoice: string;
  readonly voices: readonly string[];
  readonly transports: readonly LiveVoiceTransport[];
}

export interface LiveVoiceSettingsSnapshot {
  readonly provider: LiveVoiceProviderPreference;
  readonly voice: string | null;
  readonly model: string | null;
}

export interface LiveVoiceCapabilities {
  readonly available: boolean;
  readonly defaultProvider: LiveVoiceProvider | null;
  readonly providers: readonly LiveVoiceProviderCapability[];
  readonly settings: LiveVoiceSettingsSnapshot;
}

export interface LiveVoiceSessionStartRequest {
  readonly provider?: LiveVoiceProviderPreference | null;
  readonly transport?: LiveVoiceTransport;
  readonly threadId?: string | null;
  readonly threadTitle?: string | null;
  readonly activeSessionRef?: string | null;
  readonly activeSessionTitle?: string | null;
  readonly voice?: string | null;
  readonly model?: string | null;
  readonly locale?: string | null;
  readonly sdpOffer?: string | null;
  readonly includePendingDecisions?: boolean;
}

export interface LiveVoiceSessionStartResponse {
  readonly sessionId: string;
  readonly provider: LiveVoiceProvider;
  readonly transport: LiveVoiceTransport;
  readonly model: string;
  readonly voice: string;
  readonly sampleRateInHz: number;
  readonly sampleRateOutHz: number;
  readonly threadId: string | null;
  readonly pendingDecisionCount: number;
  readonly sdpAnswer?: string | null;
  readonly wsUrl?: string;
}

export type LiveVoiceClientEvent =
  | { readonly type: "typed_text"; readonly text: string }
  | { readonly type: "barge_in" }
  | { readonly type: "stop"; readonly reason?: string | null };

export type LiveVoiceServerEvent =
  | {
      readonly type: "ready";
      readonly sessionId: string;
      readonly provider: LiveVoiceProvider;
      readonly sampleRateInHz: number;
      readonly sampleRateOutHz: number;
      readonly pendingDecisionCount: number;
    }
  | { readonly type: "state_changed"; readonly state: LiveVoiceState }
  | { readonly type: "caption_delta"; readonly role: LiveVoiceCaptionRole; readonly itemId: string; readonly delta: string }
  | { readonly type: "caption_done"; readonly role: LiveVoiceCaptionRole; readonly itemId: string; readonly text: string }
  | { readonly type: "barge_in_ack" }
  | { readonly type: "tool_status"; readonly name: string; readonly summary: string }
  | { readonly type: "decision_resolved"; readonly sessionRef: string; readonly promptId: string; readonly optionIndex: number }
  | { readonly type: "error"; readonly code: string; readonly message: string }
  | { readonly type: "closed"; readonly reason: string };

export interface LiveVoiceChannelCallbacks {
  readonly onEvent: (event: LiveVoiceServerEvent) => void;
  readonly onError?: (message: string, code?: string) => void;
  readonly onClose?: (reason: string) => void;
  readonly onAudioChunk?: (pcm16Le: Uint8Array) => void;
}

export interface LiveVoiceError extends Error {
  readonly code: string;
  readonly status?: number;
}

function createLiveVoiceError(code: string, message: string, status?: number): LiveVoiceError {
  const error = new Error(message) as LiveVoiceError & { code: string; status?: number };
  error.code = code;
  if (status !== undefined) error.status = status;
  return error;
}

const LIVE_VOICE_CONNECTION_DROP_CODES: ReadonlySet<string> = new Set([
  "TRANSPORT_ERROR",
  "STREAM_CLOSED",
  "SOCKET_CLOSED",
  "TUNNEL_CLOSED",
  "UPSTREAM_STREAM_ERROR",
  "UPSTREAM_SEND_FAILED",
  "NETWORK",
  "NETWORK_ERROR",
  "TIMEOUT",
  "RELAY_TIMEOUT",
  "RELAY_UNREACHABLE",
  "MACHINE_OFFLINE",
]);

const LIVE_VOICE_NORMAL_CLOSE_REASONS: ReadonlySet<string> = new Set([
  "",
  "client_stop",
  "client_stopped",
  "normal",
  "stopped",
  "cancelled",
  "user_hangup",
]);

const LIVE_VOICE_NON_RETRYABLE_CLOSE_REASONS: ReadonlySet<string> = new Set([
  "device_revoked",
  "unauthorized",
  "auth_expired",
  "forbidden",
  "repair_required",
  "machine_key_changed",
  "update_required",
  "daemon_update_required",
  "daemon_upgrade_required",
  "plan_limit",
  "insufficient_quota",
  "e2e_required",
  "e2e_unsupported",
  "host_unknown",
]);

const LIVE_VOICE_NON_RETRYABLE_CODES: ReadonlySet<string> = new Set([
  "UNAUTHORIZED",
  "FORBIDDEN",
  "MACHINE_KEY_CHANGED",
  "REPAIR_REQUIRED",
  "DEVICE_REVOKED",
  "E2E_REQUIRED",
  "E2E_UNSUPPORTED",
  "DAEMON_UPDATE_REQUIRED",
  "DAEMON_UPGRADE_REQUIRED",
  "UPDATE_REQUIRED",
  "UNSUPPORTED",
  "HOST_UNKNOWN",
  "MISSING_MACHINE",
  "PLAN_LIMIT",
  "SUPERVISOR_HOLDER_OUTDATED",
  "SUPERVISOR_HOLDER_REPAIR_REQUIRED",
]);

/** Whether a caught error or error code represents a transient connection drop the client can retry. */
export function isLiveVoiceConnectionError(error: unknown): boolean {
  if (supervisorActionNeeded(error) !== null) return false;
  const rawCode =
    error && typeof error === "object" && typeof (error as { code?: unknown }).code === "string"
      ? (error as { code: string }).code
      : null;
  if (rawCode && LIVE_VOICE_NON_RETRYABLE_CODES.has(rawCode)) return false;
  const mapped = userFacingCode(error);
  if (mapped && LIVE_VOICE_NON_RETRYABLE_CODES.has(mapped)) return false;
  if (isSupervisorConnectionFailure(error)) return true;
  if (rawCode && LIVE_VOICE_CONNECTION_DROP_CODES.has(rawCode)) return true;
  return mapped !== null && LIVE_VOICE_CONNECTION_DROP_CODES.has(mapped);
}

/** Whether a live voice close reason represents a normal or intentional stop. */
export function isLiveVoiceNormalCloseReason(reason: string | null | undefined): boolean {
  return LIVE_VOICE_NORMAL_CLOSE_REASONS.has((reason ?? "").trim());
}

/** Whether a live voice close reason represents a connection drop that the client should retry. */
export function isLiveVoiceReconnectableClose(reason: string | null | undefined): boolean {
  const normalized = (reason ?? "").trim();
  if (LIVE_VOICE_NORMAL_CLOSE_REASONS.has(normalized)) return false;
  if (LIVE_VOICE_NON_RETRYABLE_CLOSE_REASONS.has(normalized)) return false;
  return true;
}

function liveVoiceCodeText(code: string): string | null {
  switch (code) {
    case "VOICE_MIC_REFUSED":
      return "The microphone was refused. Allow it in system settings, or type below.";
    case "VOICE_MIC_UNSUPPORTED":
      return "This device can't access a microphone here. Type below instead.";
    case "VOICE_AUDIO_UNSUPPORTED":
      return "This device can't capture audio here. Type below instead.";
    case "VOICE_PLAYBACK_FAILED":
      return "Couldn't play the spoken reply.";
    case "VOICE_TRANSPORT_UNAVAILABLE":
      return "Live voice isn't available here. Type below instead.";
    case "VOICE_PROVIDER_FAILED":
      return "Couldn't reach the voice service. Try again in a moment.";
    case "GEMINI_LIVE_ERROR":
    case "UPSTREAM_RESPONSE_FAILED":
      return "The voice service couldn't answer. Try again.";
    case "FRAME_TOO_LARGE":
    case "TEXT_TOO_LARGE":
      return "That message is too long for live voice. Shorten it and try again.";
    case "INVALID_EVENT":
      return "Couldn't send that to live voice. Try again.";
    case "invalid_api_key":
    case "authentication_error":
      return "The voice service rejected the saved API key. Check your voice settings.";
    case "rate_limit_exceeded":
      return "Too many voice requests. Wait a minute and try again.";
    case "insufficient_quota":
      return "The voice provider's quota has been reached. Check your provider account.";
    case "session_expired":
      return "The voice session expired. Start the call again.";
    default:
      return null;
  }
}

/** Maps any caught voice error or `{ code, message }` event to a plain sentence, keeping original detail behind Details. */
export function liveVoicePlainError(error: unknown, lead: string): PlainError {
  const rawCode =
    error && typeof error === "object" && typeof (error as { code?: unknown }).code === "string"
      ? (error as { code: string }).code
      : null;
  if (rawCode) {
    const specific = liveVoiceCodeText(rawCode);
    if (specific) return { text: specific, detail: errorDetail(error) };
  }
  return plainError(error, lead);
}

/** Maps a non-retryable live voice close reason to a plain sentence. */
export function liveVoiceClosePlainError(reason: string): PlainError {
  if (reason === "device_revoked") {
    return {
      text: "This device's access was revoked. Pair it again.",
      detail: reason,
    };
  }
  return {
    text: "The voice call ended unexpectedly. Try starting it again.",
    detail: reason || null,
  };
}

export interface LiveVoiceAudioChannel {
  /** Sends a typed message into the active live session; returns false if unsupported by the channel. */
  readonly sendTypedText: (text: string) => Promise<boolean>;
  /** Cuts any queued downlink playback immediately and signals a barge-in to the host. */
  readonly bargeIn: () => Promise<void>;
  /** Flushes local queued downlink playback immediately (e.g. on `barge_in_ack`). */
  readonly cutPlayback: () => void;
  /** Mutes or unmutes uplink microphone audio. */
  readonly setMuted: (muted: boolean) => Promise<void>;
  /** Tears down capture, playback, and the underlying transport cleanly. */
  readonly close: (reason?: string) => Promise<void>;
}

export interface LiveVoicePort {
  readonly capabilities: () => Promise<LiveVoiceCapabilities>;
  readonly startSession: (request?: LiveVoiceSessionStartRequest) => Promise<LiveVoiceSessionStartResponse>;
  readonly stopSession: (sessionId: string) => Promise<void>;
  readonly openAudioChannel: (
    session: LiveVoiceSessionStartResponse,
    callbacks: LiveVoiceChannelCallbacks,
  ) => Promise<LiveVoiceAudioChannel>;
}

export type LiveVoiceSocketLike = Pick<
  WebSocket | TunnelWebSocket,
  "send" | "close" | "readyState" | "binaryType" | "onopen" | "onmessage" | "onerror" | "onclose"
>;

export type LiveVoiceWebSocketOpener = (pathAndQuery: string) => Promise<LiveVoiceSocketLike>;

export function liveVoiceProviderLabel(provider: LiveVoiceProvider): string {
  switch (provider) {
    case "openai":
      return "GPT Live";
    case "gemini":
      return "Gemini Live";
    case "codex":
      return "Codex Live";
  }
}

export function liveVoiceSettingsProviderLabel(provider: LiveVoiceProvider): string {
  switch (provider) {
    case "openai":
      return "GPT Live";
    case "gemini":
      return "Gemini Live";
    case "codex":
      return "Codex Realtime";
  }
}

export function emptyLiveVoiceCapabilities(): LiveVoiceCapabilities {
  return {
    available: false,
    defaultProvider: null,
    providers: [],
    settings: { provider: "auto", voice: null, model: null },
  };
}

/** Converts normalized Float32 PCM samples [-1, 1] to little-endian signed 16-bit PCM bytes. */
export function float32ToPcm16Le(samples: Float32Array): Uint8Array {
  const bytes = new Uint8Array(samples.length * 2);
  const view = new DataView(bytes.buffer);
  for (let index = 0; index < samples.length; index += 1) {
    const raw = samples[index] ?? 0;
    const clamped = Number.isFinite(raw) ? Math.max(-1, Math.min(1, raw)) : 0;
    const int16 = clamped < 0 ? Math.max(-32768, Math.round(clamped * 32768)) : Math.min(32767, Math.round(clamped * 32767));
    view.setInt16(index * 2, int16, true);
  }
  return bytes;
}

/** Converts little-endian signed 16-bit PCM bytes to normalized Float32 samples [-1, 1]. */
export function pcm16LeToFloat32(bytes: Uint8Array): Float32Array {
  const sampleCount = Math.floor(bytes.byteLength / 2);
  const out = new Float32Array(sampleCount);
  const view = new DataView(bytes.buffer, bytes.byteOffset, sampleCount * 2);
  for (let index = 0; index < sampleCount; index += 1) {
    const sample = view.getInt16(index * 2, true);
    out[index] = sample < 0 ? sample / 32768 : sample / 32767;
  }
  return out;
}

/** Splits PCM16 LE bytes into 2-byte aligned chunks no larger than `maxBytes`. */
export function chunkPcm16Bytes(
  bytes: Uint8Array,
  maxBytes: number = LIVE_VOICE_MAX_PCM_FRAME_BYTES,
): Uint8Array[] {
  const alignedMax = Math.max(2, maxBytes - (maxBytes % 2));
  const alignedLength = bytes.byteLength - (bytes.byteLength % 2);
  if (alignedLength <= 0) return [];
  if (alignedLength <= alignedMax) return [bytes.subarray(0, alignedLength)];
  const chunks: Uint8Array[] = [];
  for (let offset = 0; offset < alignedLength; offset += alignedMax) {
    const end = Math.min(offset + alignedMax, alignedLength);
    chunks.push(bytes.subarray(offset, end));
  }
  return chunks;
}

export interface PlaybackAudioBufferSource {
  buffer: unknown;
  onended: (() => void) | null;
  connect: (destination: unknown) => void;
  start: (when?: number) => void;
  stop: () => void;
  disconnect: () => void;
}

export interface PlaybackAudioContextLike {
  readonly currentTime: number;
  readonly state: string;
  readonly destination: unknown;
  resume?: () => Promise<void>;
  close?: () => Promise<void>;
  createBuffer: (channels: number, length: number, sampleRate: number) => {
    getChannelData: (channel: number) => Float32Array;
  };
  createBufferSource: () => PlaybackAudioBufferSource;
}

export interface Pcm16PlaybackQueue {
  readonly enqueuePcm16: (pcm16Le: Uint8Array) => void;
  /** Immediately stops and drops all playing and scheduled buffers (barge-in flush). */
  readonly cutPlayback: () => void;
  readonly close: () => void;
  readonly activeCount: () => number;
}

function audioContextCtor(): (new (options?: AudioContextOptions) => AudioContext) | null {
  const scope = globalThis as {
    AudioContext?: new (options?: AudioContextOptions) => AudioContext;
    webkitAudioContext?: new (options?: AudioContextOptions) => AudioContext;
  };
  return scope.AudioContext ?? scope.webkitAudioContext ?? null;
}

/**
 * Gapless 24 kHz mono PCM16 LE streaming playback queue with instant barge-in flush.
 */
export function createPcm16PlaybackQueue(options?: {
  readonly sampleRate?: number;
  readonly createContext?: () => PlaybackAudioContextLike | null;
}): Pcm16PlaybackQueue {
  const sampleRate = options?.sampleRate ?? LIVE_VOICE_OUT_SAMPLE_RATE_HZ;
  let ctx: PlaybackAudioContextLike | null = null;
  let nextStartTime = 0;
  const active = new Set<PlaybackAudioBufferSource>();
  let closed = false;

  const ensureContext = (): PlaybackAudioContextLike | null => {
    if (closed) return null;
    if (ctx) return ctx;
    if (options?.createContext) {
      ctx = options.createContext();
      return ctx;
    }
    const Ctor = audioContextCtor();
    if (!Ctor) return null;
    try {
      ctx = new Ctor({ sampleRate }) as unknown as PlaybackAudioContextLike;
    } catch {
      ctx = new Ctor() as unknown as PlaybackAudioContextLike;
    }
    return ctx;
  };

  const cutPlayback = () => {
    for (const source of Array.from(active)) {
      source.onended = null;
      try {
        source.stop();
      } catch {
        // Already stopped.
      }
      try {
        source.disconnect();
      } catch {
        // Already disconnected.
      }
    }
    active.clear();
    nextStartTime = 0;
  };

  return {
    enqueuePcm16(pcm16Le: Uint8Array) {
      if (closed || pcm16Le.byteLength < 2) return;
      const context = ensureContext();
      if (!context) return;
      if (context.state === "suspended" && context.resume) {
        void context.resume().catch(() => undefined);
      }
      const samples = pcm16LeToFloat32(pcm16Le);
      if (samples.length === 0) return;
      const buffer = context.createBuffer(LIVE_VOICE_CHANNELS, samples.length, sampleRate);
      buffer.getChannelData(0).set(samples);
      const source = context.createBufferSource();
      source.buffer = buffer;
      source.connect(context.destination);
      const startAt = Math.max(context.currentTime, nextStartTime);
      nextStartTime = startAt + samples.length / sampleRate;
      active.add(source);
      source.onended = () => {
        active.delete(source);
        try {
          source.disconnect();
        } catch {
          // Ignore disconnect errors after end.
        }
      };
      source.start(startAt);
    },

    cutPlayback,

    close() {
      if (closed) return;
      closed = true;
      cutPlayback();
      const target = ctx;
      ctx = null;
      if (target?.close) void target.close().catch(() => undefined);
    },

    activeCount() {
      return active.size;
    },
  };
}

export interface LiveVoiceMediaOptions {
  readonly createPlaybackQueue?: (sampleRate: number) => Pcm16PlaybackQueue;
  readonly startMicCapture?: (input: {
    readonly targetSampleRate: number;
    readonly onPcm16: (pcm16Le: Uint8Array) => void;
    readonly isMuted: () => boolean;
  }) => Promise<() => void>;
}

const CAPTURE_FRAME_SIZE = 2048;

async function defaultStartMicCapture(input: {
  readonly targetSampleRate: number;
  readonly onPcm16: (pcm16Le: Uint8Array) => void;
  readonly isMuted: () => boolean;
}): Promise<() => void> {
  const Ctor = audioContextCtor();
  if (!Ctor) throw createLiveVoiceError("VOICE_AUDIO_UNSUPPORTED", "This WebView has no audio capture support.");
  if (typeof navigator === "undefined" || !navigator.mediaDevices?.getUserMedia) {
    throw createLiveVoiceError("VOICE_MIC_UNSUPPORTED", "This WebView has no microphone API.");
  }
  let stream: MediaStream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        channelCount: LIVE_VOICE_CHANNELS,
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true,
      },
    });
  } catch {
    throw createLiveVoiceError(
      "VOICE_MIC_REFUSED",
      "The microphone was refused. Allow it in system settings, or type below.",
    );
  }

  const ctx = new Ctor();
  if (ctx.state === "suspended") await ctx.resume().catch(() => undefined);
  const sourceRate = ctx.sampleRate;
  const source = ctx.createMediaStreamSource(stream);
  const processor = ctx.createScriptProcessor(CAPTURE_FRAME_SIZE, 1, 1);
  const mutedGain = ctx.createGain();
  mutedGain.gain.value = 0;

  let stopped = false;
  processor.onaudioprocess = (event) => {
    if (stopped || input.isMuted()) return;
    const raw = new Float32Array(event.inputBuffer.getChannelData(0));
    const resampled = resample(raw, sourceRate, input.targetSampleRate);
    const bytes = float32ToPcm16Le(resampled);
    for (const chunk of chunkPcm16Bytes(bytes)) {
      input.onPcm16(chunk);
    }
  };

  source.connect(processor);
  processor.connect(mutedGain);
  mutedGain.connect(ctx.destination);

  return () => {
    if (stopped) return;
    stopped = true;
    processor.onaudioprocess = null;
    try {
      source.disconnect();
      processor.disconnect();
      mutedGain.disconnect();
    } catch {
      // Already disconnected.
    }
    stream.getTracks().forEach((track) => track.stop());
    void ctx.close().catch(() => undefined);
  };
}

function parseServerEvent(raw: string): LiveVoiceServerEvent | null {
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || typeof (parsed as { type?: unknown }).type !== "string") {
      return null;
    }
    return parsed as LiveVoiceServerEvent;
  } catch {
    return null;
  }
}

async function openWebSocketAudioChannel(input: {
  readonly session: LiveVoiceSessionStartResponse;
  readonly socket: LiveVoiceSocketLike;
  readonly callbacks: LiveVoiceChannelCallbacks;
  readonly media?: LiveVoiceMediaOptions;
}): Promise<LiveVoiceAudioChannel> {
  const { session, socket, callbacks, media } = input;
  socket.binaryType = "arraybuffer";

  const playback = (media?.createPlaybackQueue ?? ((rate) => createPcm16PlaybackQueue({ sampleRate: rate })))(
    session.sampleRateOutHz || LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
  );

  let muted = false;
  let closed = false;
  let stopMic: (() => void) | null = null;
  let openSettled = false;

  const handleBinary = (pcm: Uint8Array) => {
    if (closed || pcm.byteLength < 2) return;
    playback.enqueuePcm16(pcm);
    callbacks.onAudioChunk?.(pcm);
  };

  const handleMessage = (event: { data: unknown }) => {
    if (closed) return;
    const data = event.data;
    if (typeof data === "string") {
      const parsed = parseServerEvent(data);
      if (!parsed) return;
      if (parsed.type === "barge_in_ack") {
        playback.cutPlayback();
      }
      callbacks.onEvent(parsed);
      return;
    }
    if (data instanceof Uint8Array) {
      handleBinary(data);
      return;
    }
    if (data instanceof ArrayBuffer) {
      handleBinary(new Uint8Array(data));
      return;
    }
    if (typeof Blob !== "undefined" && data instanceof Blob) {
      void data.arrayBuffer().then((buf) => handleBinary(new Uint8Array(buf))).catch(() => undefined);
    }
  };

  socket.onmessage = handleMessage;

  if (socket.readyState === 0) {
    await new Promise<void>((resolve, reject) => {
      socket.onopen = () => {
        openSettled = true;
        resolve();
      };
      socket.onerror = () => {
        if (!openSettled) {
          openSettled = true;
          reject(createLiveVoiceError("TRANSPORT_ERROR", "Live voice WebSocket failed to connect."));
        }
      };
      socket.onclose = () => {
        if (!openSettled) {
          openSettled = true;
          reject(createLiveVoiceError("SOCKET_CLOSED", "Live voice WebSocket closed before opening."));
        }
      };
    });
  } else {
    openSettled = true;
  }

  const cleanupLocal = () => {
    if (stopMic) {
      const stop = stopMic;
      stopMic = null;
      stop();
    }
    playback.close();
  };

  socket.onerror = () => {
    if (!closed) callbacks.onError?.("Live voice stream encountered a transport error.", "TRANSPORT_ERROR");
  };

  socket.onclose = (event: { reason?: string } | Event) => {
    if (closed) return;
    closed = true;
    cleanupLocal();
    const reason = typeof (event as { reason?: unknown })?.reason === "string" ? (event as { reason: string }).reason : "";
    callbacks.onClose?.(reason);
  };

  const sendJson = (payload: LiveVoiceClientEvent): boolean => {
    if (closed || socket.readyState !== 1) return false;
    socket.send(JSON.stringify(payload));
    return true;
  };

  const startCapture = media?.startMicCapture ?? defaultStartMicCapture;
  try {
    stopMic = await startCapture({
      targetSampleRate: session.sampleRateInHz || LIVE_VOICE_IN_SAMPLE_RATE_HZ,
      isMuted: () => muted || closed,
      onPcm16: (chunk) => {
        if (closed || muted || socket.readyState !== 1) return;
        socket.send(chunk);
      },
    });
  } catch (error) {
    const code =
      error && typeof error === "object" && typeof (error as { code?: unknown }).code === "string"
        ? (error as { code: string }).code
        : undefined;
    const message = error instanceof Error ? error.message : String(error);
    callbacks.onError?.(message, code);
  }

  return {
    async sendTypedText(text: string): Promise<boolean> {
      const trimmed = text.trim();
      if (!trimmed) return false;
      return sendJson({ type: "typed_text", text: trimmed });
    },

    async bargeIn(): Promise<void> {
      playback.cutPlayback();
      sendJson({ type: "barge_in" });
    },

    cutPlayback(): void {
      playback.cutPlayback();
    },

    async setMuted(nextMuted: boolean): Promise<void> {
      muted = nextMuted;
      if (nextMuted) playback.cutPlayback();
    },

    async close(reason = "client_stop"): Promise<void> {
      if (closed) return;
      sendJson({ type: "stop", reason });
      closed = true;
      cleanupLocal();
      try {
        socket.close(1000, reason);
      } catch {
        // Ignore already-closed socket.
      }
    },
  };
}

function decodeJson(body: Uint8Array | string): unknown {
  const text = typeof body === "string" ? body : new TextDecoder().decode(body);
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function failureInfo(
  body: Uint8Array | string,
  status: number,
  fallback: string,
): { code: string; message: string } {
  const data = decodeJson(body) as { error?: { code?: unknown; message?: unknown }; code?: unknown; message?: unknown } | null;
  const rawCode = data?.error?.code ?? data?.code;
  const code = typeof rawCode === "string" && rawCode.trim() ? rawCode.trim() : `HTTP_${status}`;
  const rawMessage = data?.error?.message ?? data?.message;
  const message = typeof rawMessage === "string" && rawMessage.trim() ? rawMessage : fallback;
  return { code, message };
}

/**
 * Desktop Live Voice adapter: invokes host Tauri IPC `cmd_voice_live_*` commands
 * and streams full-duplex PCM16 over the session's loopback WebSocket.
 */
export function desktopLiveVoicePort(
  options?: LiveVoiceMediaOptions & {
    readonly createWebSocket?: (url: string) => LiveVoiceSocketLike;
  },
): LiveVoicePort {
  return {
    capabilities: () => invoke<LiveVoiceCapabilities>("cmd_voice_live_capabilities"),

    startSession: (request = {}) =>
      invoke<LiveVoiceSessionStartResponse>("cmd_voice_live_start", {
        request: { includePendingDecisions: true, ...request },
      }),

    stopSession: async (sessionId: string) => {
      await invoke("cmd_voice_live_stop", { sessionId });
    },

    openAudioChannel: async (session, callbacks) => {
      if (!session.wsUrl) {
        throw createLiveVoiceError(
          "VOICE_TRANSPORT_UNAVAILABLE",
          "Desktop live voice session did not return a WebSocket URL.",
        );
      }
      const socket = options?.createWebSocket
        ? options.createWebSocket(session.wsUrl)
        : (new WebSocket(session.wsUrl) as LiveVoiceSocketLike);
      return openWebSocketAudioChannel({ session, socket, callbacks, media: options });
    },
  };
}

/**
 * Remote Live Voice adapter: speaks `/api/v1/voice/live/*` over the existing Noise IK tunnel
 * or Direct HTTPS fetch + WebSocket opener.
 */
export function remoteLiveVoicePort(
  fetchLike: VoiceFetch,
  openWebSocket: LiveVoiceWebSocketOpener,
  options?: LiveVoiceMediaOptions,
): LiveVoicePort {
  const callJson = async (path: string, init?: { method?: string; body?: string }, fallback = "Live voice didn't start.") => {
    const headers = init?.body === undefined ? undefined : { "Content-Type": "application/json" };
    const response = await fetchLike(
      path,
      init?.method || init?.body !== undefined ? { method: init?.method ?? "GET", headers, body: init?.body } : undefined,
    );
    if (response.status < 200 || response.status >= 300) {
      const info = failureInfo(response.body, response.status, fallback);
      throw createLiveVoiceError(info.code, info.message, response.status);
    }
    return decodeJson(response.body);
  };

  return {
    capabilities: async () => {
      const data = await callJson("/api/v1/voice/live/capabilities", undefined, "Live voice capabilities unavailable.");
      if (!data || typeof data !== "object") {
        throw createLiveVoiceError("INVALID_RESPONSE", "Live voice capabilities response was not readable.");
      }
      return data as LiveVoiceCapabilities;
    },

    startSession: async (request = {}) => {
      const data = await callJson(
        "/api/v1/voice/live/sessions",
        { method: "POST", body: JSON.stringify({ includePendingDecisions: true, ...request }) },
        "Could not start live voice session.",
      );
      if (!data || typeof data !== "object" || typeof (data as { sessionId?: unknown }).sessionId !== "string") {
        throw createLiveVoiceError("INVALID_RESPONSE", "Live voice session response was not readable.");
      }
      return data as LiveVoiceSessionStartResponse;
    },

    stopSession: async (sessionId: string) => {
      await callJson(
        `/api/v1/voice/live/${encodeURIComponent(sessionId)}/stop`,
        { method: "POST", body: JSON.stringify({}) },
        "Could not stop live voice session.",
      );
    },

    openAudioChannel: async (session, callbacks) => {
      const socket = await openWebSocket(`/api/v1/voice/live/${encodeURIComponent(session.sessionId)}`);
      return openWebSocketAudioChannel({ session, socket, callbacks, media: options });
    },
  };
}

function detectMobileTauriShell(): boolean {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return false;
  const nav = typeof navigator !== "undefined" ? navigator : null;
  const ua = nav?.userAgent ?? "";
  const platform = nav?.platform ?? "";
  return /iPhone|iPad|iPod|Android/i.test(ua) || /iPhone|iPad|iPod|Android/i.test(platform);
}

function nativeErrorCode(error: unknown): string | null {
  if (!error || typeof error !== "object") return null;
  const raw = (error as { code?: unknown }).code;
  return typeof raw === "string" && raw.trim() ? raw.trim().toUpperCase() : null;
}

function isNativeBridgeUnavailableError(error: unknown): boolean {
  const code = nativeErrorCode(error);
  if (code) {
    return code === "LIVE_UNAVAILABLE" || code === "NOT_SIGNED_IN" || code === "STORE_FAILED";
  }
  const message =
    error instanceof Error
      ? error.message
      : typeof error === "string"
        ? error
        : typeof error === "object" && error !== null && "message" in error
          ? String((error as { message?: unknown }).message ?? "")
          : "";
  return /unknown command|command .* not found|not implemented|live_unavailable|not available/i.test(message);
}

/**
 * Mobile native Live Voice adapter: when running inside the iOS or Android Tauri shell,
 * delegates audio capture/playback to `native_live_audio_*` so screen-off & car Bluetooth HFP
 * stay alive, listening to `"ferryx:live-voice-event"`. Automatically falls back to `fallback`
 * (`remoteLiveVoicePort`) outside the mobile Tauri shell or when the native bridge is unavailable.
 */
export function mobileNativeLiveVoicePort(
  fallback: LiveVoicePort | null = null,
  options?: {
    readonly isMobileShell?: () => boolean;
    readonly listenEvents?: (
      eventName: string,
      handler: (event: { payload: LiveVoiceServerEvent }) => void,
    ) => Promise<UnlistenFn>;
  },
): LiveVoicePort {
  const isMobileShell = options?.isMobileShell ?? detectMobileTauriShell;
  const listenEvents = options?.listenEvents ?? ((name, handler) => listen<LiveVoiceServerEvent>(name, handler));

  interface NativeSessionState {
    unlisten: UnlistenFn | null;
    buffered: LiveVoiceServerEvent[];
    callbacks: LiveVoiceChannelCallbacks | null;
    closed: boolean;
  }

  const nativeSessions = new Map<string, NativeSessionState>();

  const teardownNative = (sessionId: string) => {
    const state = nativeSessions.get(sessionId);
    if (!state) return;
    state.closed = true;
    state.callbacks = null;
    if (state.unlisten) {
      const unlisten = state.unlisten;
      state.unlisten = null;
      unlisten();
    }
    nativeSessions.delete(sessionId);
  };

  return {
    capabilities: async () => {
      if (fallback) return fallback.capabilities();
      return emptyLiveVoiceCapabilities();
    },

    startSession: async (request = {}) => {
      const payload = { includePendingDecisions: true, ...request };
      if (!isMobileShell()) {
        if (!fallback) throw createLiveVoiceError("VOICE_TRANSPORT_UNAVAILABLE", "Live voice transport is not available.");
        return fallback.startSession(payload);
      }

      const buffered: LiveVoiceServerEvent[] = [];
      let attachedSessionId: string | null = null;
      let unlisten: UnlistenFn | null = null;

      try {
        unlisten = await listenEvents(NATIVE_LIVE_VOICE_EVENT, (event) => {
          const serverEvent = event.payload;
          if (!serverEvent || typeof serverEvent !== "object") return;
          if (!attachedSessionId) {
            buffered.push(serverEvent);
            return;
          }
          const state = nativeSessions.get(attachedSessionId);
          if (!state || state.closed) return;
          if (state.callbacks) {
            state.callbacks.onEvent(serverEvent);
          } else {
            state.buffered.push(serverEvent);
          }
        });

        const response = await invoke<LiveVoiceSessionStartResponse>("native_live_audio_start", {
          request: payload,
        });
        attachedSessionId = response.sessionId;
        nativeSessions.set(response.sessionId, {
          unlisten,
          buffered,
          callbacks: null,
          closed: false,
        });
        return response;
      } catch (nativeError) {
        if (unlisten) unlisten();
        const code = nativeErrorCode(nativeError);
        if (code === "TIMEOUT") {
          void invoke("native_live_audio_stop", { sessionId: "" }).catch(() => undefined);
          throw nativeError;
        }
        if (fallback && isNativeBridgeUnavailableError(nativeError)) {
          return fallback.startSession(payload);
        }
        throw nativeError;
      }
    },

    stopSession: async (sessionId: string) => {
      if (nativeSessions.has(sessionId)) {
        teardownNative(sessionId);
        await invoke("native_live_audio_stop", { sessionId });
        return;
      }
      if (fallback) await fallback.stopSession(sessionId);
    },

    openAudioChannel: async (session, callbacks) => {
      const state = nativeSessions.get(session.sessionId);
      if (!state) {
        if (!fallback) throw createLiveVoiceError("VOICE_TRANSPORT_UNAVAILABLE", "Live voice audio channel is not available.");
        return fallback.openAudioChannel(session, callbacks);
      }

      state.callbacks = callbacks;
      while (state.buffered.length > 0 && !state.closed) {
        const next = state.buffered.shift();
        if (next) callbacks.onEvent(next);
      }

      return {
        // Native mobile bridge manages Bluetooth audio directly and does not expose a typed-text command.
        sendTypedText: async () => false,

        bargeIn: async () => {
          await invoke("native_live_audio_barge_in", { sessionId: session.sessionId });
        },

        cutPlayback: () => undefined,

        setMuted: async (muted: boolean) => {
          await invoke("native_live_audio_set_muted", { sessionId: session.sessionId, muted });
        },

        close: async () => {
          if (!nativeSessions.has(session.sessionId)) return;
          teardownNative(session.sessionId);
          await invoke("native_live_audio_stop", { sessionId: session.sessionId }).catch(() => undefined);
        },
      };
    },
  };
}

const attachedLivePorts = new WeakMap<object, LiveVoicePort>();

/** Associates a `LiveVoicePort` with an existing `VoiceCallPort` without changing its public shape. */
export function attachLiveVoicePort<T extends object>(voicePort: T, livePort: LiveVoicePort): T {
  attachedLivePorts.set(voicePort, livePort);
  return voicePort;
}

/** Retrieves a `LiveVoicePort` previously attached to a `VoiceCallPort`, if any. */
export function getAttachedLiveVoicePort(voicePort: object | null | undefined): LiveVoicePort | null {
  return voicePort ? attachedLivePorts.get(voicePort) ?? null : null;
}
