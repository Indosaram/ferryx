import { useEffect, useState, useSyncExternalStore } from "react";
import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { RD_IME_MODE_STORAGE_KEY, RD_REMAP_CMD_TO_CTRL_STORAGE_KEY } from "./storageKeys";
import { toIpcError } from "./tauri";
import type { StructuredIpcError } from "./types";
import { userFacingError } from "./userFacingError";

/** Remote desktop (ferryx-rd) bridge. Every command exists only in builds with the
 * `remote-desktop` feature except `cmd_rd_supported`, which callers check first. */

export const RD_FRAME_KIND_VIDEO = 0x01;
export const RD_FRAME_KIND_STATUS = 0x02;
export const RD_FRAME_KIND_META = 0x03;
export const RD_FRAME_KIND_AUDIO = 0x04;
export const RD_FRAME_KIND_CLIPBOARD = 0x05;
/**
 * Remote cursor update; the payload after the kind byte is JSON:
 * `{ x, y, cursorType, visible, shapeId?, rgbaBase64?, width?, height?, hotspotX?, hotspotY? }`.
 */
export const RD_FRAME_KIND_CURSOR = 0x06;
/**
 * Native presentation notification. The canonical wire format is EXACTLY 9 bytes, little endian,
 * with no JSON and no image payload:
 *
 * ```text
 * byte 0        kind = 0x07
 * bytes 1..4    u32 LE width
 * bytes 5..8    u32 LE height
 * ```
 *
 * It reuses the `RD_FRAME_KIND_VIDEO` header convention so the host emits the same u32 pair.
 * Wave 3 Todo 7 must write exactly these 9 bytes; anything shorter is rejected by
 * `parseRdFrameMessage`, and trailing bytes are ignored.
 */
export const RD_FRAME_KIND_NATIVE_PRESENTED = 0x07;
/** `0x08` then raw PNG bytes of a received remote clipboard image. */
export const RD_FRAME_KIND_CLIPBOARD_IMAGE = 0x08;
/** `0x09` then UTF-8 JSON `{ level: "error" | "info", message: string }`. */
export const RD_FRAME_KIND_NOTICE = 0x09;
/** kind(1) + width(4) + height(4) + frameId(8). */
export const RD_VIDEO_HEADER_BYTES = 17;
/** kind(1) + sampleRate(4) + channels(2). */
export const RD_AUDIO_HEADER_BYTES = 7;
/** Maximum UTF-8 byte length for remote desktop clipboard text transfers. */
export const RD_MAX_CLIPBOARD_TEXT_BYTES = 4096;
/** Maximum UTF-16 code units per remote desktop Unicode text chunk. */
export const RD_UNICODE_CHUNK_UNITS = 64;
/** Maximum total UTF-16 code units accepted for a single Unicode text send. */
export const RD_MAX_UNICODE_TEXT_UNITS = 4096;

/**
 * Slices `text` into non-empty chunks of at most `maxUnits` UTF-16 code units without splitting
 * UTF-16 surrogate pairs. Returns `[]` for empty `text` or non-positive `maxUnits`.
 */
export function splitUnicodeTextChunks(text: string, maxUnits = RD_UNICODE_CHUNK_UNITS): string[] {
  const limit = Math.floor(maxUnits);
  if (!text || !(limit > 0)) return [];
  const chunks: string[] = [];
  let start = 0;
  while (start < text.length) {
    let end = Math.min(text.length, start + limit);
    if (end < text.length) {
      const code = text.charCodeAt(end - 1);
      if (code >= 0xd800 && code <= 0xdbff && end - 1 > start) {
        end -= 1;
      }
    }
    chunks.push(text.slice(start, end));
    start = end;
  }
  return chunks;
}

export type RdConnectionState = "connecting" | "connected" | "reconnecting" | "ended";

export type RdRouteKind = "direct" | "relay";

export type RdDisplayInfo = {
  index: number;
  name: string;
  width: number;
  height: number;
  primary: boolean;
};

/** One host display mode; `width`/`height` are backing pixels, logical differs for HiDPI modes. */
export type RdDisplayMode = {
  width: number;
  height: number;
  logicalWidth: number;
  logicalHeight: number;
  refreshMillihertz: number;
};

/** Modes a host display can switch to; only hosts that can change display modes send these. */
export type RdDisplayModes = {
  displayIndex: number;
  customAllowed: boolean;
  /** A remote client changed this display and the host still holds its original mode. */
  changed: boolean;
  current: RdDisplayMode;
  modes: RdDisplayMode[];
};

/** Who may send input. At most one viewer owns it; `ownerId` is null while nobody does. */
export type RdControlOwner = { ownerId: string | null; isYou: boolean };

export type RdSessionMeta = {
  route: string;
  /** Named reason for `route` (a fallback or an upgrade); absent from a backend that gives none. */
  routeReason?: string | null;
  hostName: string;
  hostOs?: "macos" | "windows" | "linux" | null;
  displays: RdDisplayInfo[];
  activeDisplay: number;
  supportsStreamOptions: boolean;
  width: number;
  height: number;
  codec: string | null;
  targetFps: number;
  scalePermille: number;
  jpegQuality: number;
  maxPresentFps: number;
  fps: number;
  rttMs: number | null;
  packetLossRatio: number | null;
  clipboardAllowed: boolean;
  /** False while the host refuses this viewer's keyboard or mouse. */
  inputAllowed?: boolean;
  /** The host cannot inject input at all, so allowing it there would change nothing. */
  inputUnavailable?: boolean;
  /** The host's latest `ControlOwnerChanged`; null or missing when it never sent one. */
  controlOwner?: RdControlOwner | null;
  audioAvailable: boolean;
  audioMuted: boolean;
  displayModes: RdDisplayModes[];
  /** The host's refusal of the latest display mode request. */
  displayModeError: string | null;
};

export type RdStreamOptions = {
  displayIndex?: number;
  scalePermille?: number;
  fps?: number;
  bitrate?: number;
  jpegQuality?: number;
  maxPresentFps?: number;
};

export type RdSpecialKeyAction =
  | "ctrlAltDel"
  | "altTab"
  | "cmdTab"
  | "meta"
  | "cmdW"
  | "cmdT"
  | "cmdN"
  | "ctrlW"
  | "altF4"
  | "escape"
  | "printScreen";

export type RdQualityPresetId = "game" | "sharp" | "balanced" | "fast";

export type RdQualityPreset = {
  id: RdQualityPresetId;
  label: string;
  description: string;
  options: RdStreamOptions;
};

export const RD_QUALITY_PRESETS: readonly RdQualityPreset[] = [
  {
    id: "game",
    label: "Game",
    description: "Native scale · 50 Mbps pinned · display refresh",
    options: { scalePermille: 1000, fps: 60, bitrate: 50_000_000, jpegQuality: 85, maxPresentFps: 0 },
  },
  {
    id: "sharp",
    label: "Sharp",
    description: "Native scale · up to 60 fps",
    options: { scalePermille: 1000, fps: 60, bitrate: 0, jpegQuality: 85, maxPresentFps: 60 },
  },
  {
    id: "balanced",
    label: "Balanced",
    description: "Native scale · 30 fps",
    options: { scalePermille: 1000, fps: 60, bitrate: 0, jpegQuality: 72, maxPresentFps: 30 },
  },
  {
    id: "fast",
    label: "Fast",
    description: "75% scale · lower bandwidth",
    options: { scalePermille: 750, fps: 30, bitrate: 4_000_000, jpegQuality: 55, maxPresentFps: 30 },
  },
];

export type RdVideoFrame = {
  kind: "video";
  width: number;
  height: number;
  frameId: number;
  jpeg: Uint8Array;
};

export type RdStatusFrame = {
  kind: "status";
  state: RdConnectionState;
  reason: string | null;
};

export type RdCursorFrame = {
  kind: "cursor";
  x: number;
  y: number;
  cursorType: number;
  visible: boolean;
  shapeId: number | null;
  rgbaBase64: string | null;
  width: number | null;
  height: number | null;
  hotspotX: number | null;
  hotspotY: number | null;
};

export type RdNativePresentedFrame = { kind: "nativePresented"; width: number; height: number };

export type RdMetaFrame = {
  kind: "meta";
  meta: RdSessionMeta;
};

export type RdAudioFrame = {
  kind: "audio";
  sampleRate: number;
  channels: number;
  pcm: Uint8Array;
};

export type RdClipboardFrame = {
  kind: "clipboard";
  text: string;
};

export type RdClipboardImageFrame = {
  kind: "clipboardImage";
  png: Uint8Array;
};

export type RdNoticeFrame = {
  kind: "notice";
  level: "error" | "info";
  message: string;
};

export type RdFrameMessage =
  | RdVideoFrame
  | RdStatusFrame
  | RdCursorFrame
  | RdNativePresentedFrame
  | RdMetaFrame
  | RdAudioFrame
  | RdClipboardFrame
  | RdClipboardImageFrame
  | RdNoticeFrame;

export type RdPlayoutMode = "immediate" | "latest_wins" | "adaptive";
export type RdScaleMode = "fit" | "native100" | "scale75" | "scale50";
export type RdLatencyStats = { frames: number; p50Us: number; p95Us: number; p99Us: number; maxUs: number };
export type RdSessionStats = {
  rdSessionId: string;
  targetFps: number;
  presentFps: number;
  droppedFrames: number;
  codec: string;
  hwAccel: string;
  presentBackend: string;
  transportMode: string;
  playoutMode: string;
  frameWidth: number;
  frameHeight: number;
  scalePermille: number;
  audioActive: boolean;
  audioUnderruns: number;
  audioDrops: number;
  decodeUs: RdLatencyStats | null;
  presentUs: RdLatencyStats | null;
  totalClientUs: RdLatencyStats | null;
  udpReceiveBps: number | null;
  packetLossRatio: number | null;
  abrTargetBitrate: number | null;
  hostEncodeUs: RdLatencyStats | null;
  networkUs: RdLatencyStats | null;
  captureToPresentUs: RdLatencyStats | null;
  inputToDrawSubmitUs: RdLatencyStats | null;
  audioVideoSourceOffsetUs: number | null;
};
export type RdDisplayRefreshInfo = { refreshHz: number; millihertz: number; monitorName: string | null; source: string };
export type RdDisplayRefreshChange = { windowLabel: string; refreshHz: number; millihertz: number };
export type RdConnectOptions = {
  playoutMode?: RdPlayoutMode;
  scaleMode?: RdScaleMode;
  viewportWidth?: number;
  viewportHeight?: number;
  audioMuted?: boolean;
  audioVolume?: number;
  /** The joined share to open, in place of this device's own Machine grant. */
  shareGrantId?: string;
};
export type RdStreamOptionsUpdate = {
  playoutMode?: RdPlayoutMode;
  scaleMode?: RdScaleMode;
  viewportWidth?: number;
  viewportHeight?: number;
  codec?: "auto" | "hevc" | "h264";
  clipboardEnabled?: boolean;
  canvasPresentation?: boolean;
  /** The native surface fills its bounds instead of aspect-fitting; ignored by older hosts. */
  stretchPresentation?: boolean;
  retryRenderer?: boolean;
};
export type RdLogicalBounds = { x: number; y: number; width: number; height: number; scaleFactor: number };
export type RdSurfaceAttachResponse = { backend: "wgpu" | "canvas2d"; reason: string | null };

export type RdInputEvent =
  | { kind: "mouseMove"; x: number; y: number }
  | { kind: "relativeMove"; dx: number; dy: number }
  | { kind: "mouseButton"; button: 0 | 1 | 2; down: boolean }
  | { kind: "wheel"; dx: number; dy: number; discrete?: boolean }
  | { kind: "key"; code: string; down: boolean; modifiers?: number }
  | { kind: "unicodeText"; text: string };

export type RdUploadedFile = {
  remotePath: string;
  byteLength: number;
};

export type RdDownloadedFile = {
  localPath: string;
  remotePath: string;
  byteLength: number;
};

export type RdHostSession = { sessionId: string; clientName: string };
export type RdHostPending = { requestId: string; clientName: string };

/** Readiness of the host's virtual microphone ("Ferryx Microphone"). */
export type RdHostMicSink = "ready" | "notInstalled" | "unsupported" | "failed" | "needsUpdate";

export type RdHostMicState = {
  sink: RdHostMicSink;
  /** Device names of the guests talking into the microphone now. */
  activeGuests: string[];
  installedVersion: number | null;
  bundledVersion: number | null;
  /** Host settings can install, update or remove the driver from this build. */
  installable: boolean;
  /** Why the driver cannot be managed here, when it cannot. */
  notice: string | null;
  /** The background service predates microphones and must be updated first. */
  daemonOutdated: boolean;
};

export type RdAgentLeaseSummary = {
  controllerId: string;
  label: string;
  sourceMachineId?: string | null;
  claimedAtMs: number;
  expiresAtMs: number;
};

export type RdHandoffStatus = "idle" | "pending" | "completed" | "cancelled";

export type RdHandoffRecord = {
  requestId: string;
  status: RdHandoffStatus;
  reason?: string | null;
  controllerId?: string | null;
  requestedAtMs: number;
  updatedAtMs: number;
  resolvedBy?: string | null;
};

export type RdHostState = {
  enabled: boolean;
  running: boolean;
  allowInput: boolean;
  allowClipboard: boolean;
  /** On by default; absent from an older backend predating `remoteDesktopAgentV1`. */
  allowAgentControl?: boolean;
  sessions: RdHostSession[];
  pending: RdHostPending[];
  error: string | null;
  /** Absent from an older backend predating `remoteDesktopMicV1`. */
  allowMicrophone?: boolean;
  mic?: RdHostMicState | null;
  agentLease?: RdAgentLeaseSummary | null;
  agentHandoff?: RdHandoffRecord | null;
};

export type RdHostSettings = {
  enabled: boolean;
  allowInput: boolean;
  allowClipboard: boolean;
  allowMicrophone: boolean;
  allowAgentControl?: boolean;
};

export type RdHostMicDriverAction = "install" | "uninstall";

export type RdHostConsentRequest = { requestId: string; clientName: string };

export const RD_HOST_CONSENT_EVENT = "rd-host-consent";
export const RD_HOST_STATE_CHANGED_EVENT = "rd-host-state-changed";
export const RD_HOST_HANDOFF_CHANGED_EVENT = "rd-host-handoff-changed";
/** `{activeGuests: string[]}` whenever the guests talking into the virtual microphone change. */
export const RD_HOST_MIC_EVENT = "rd-host-mic";

const CONNECTION_STATES: readonly RdConnectionState[] = ["connecting", "connected", "reconnecting", "ended"];

function toBytes(frame: ArrayBuffer | Uint8Array | number[]): Uint8Array {
  if (frame instanceof Uint8Array) return frame;
  if (Array.isArray(frame)) return Uint8Array.from(frame);
  return new Uint8Array(frame);
}

/** Decodes one `frames` Channel message (little endian, see the integration contract). */
function parseDisplayMode(raw: unknown): RdDisplayMode | null {
  if (!raw || typeof raw !== "object") return null;
  const m = raw as Record<string, unknown>;
  const num = (value: unknown) => (typeof value === "number" && Number.isFinite(value) ? value : 0);
  const mode = {
    width: num(m.width),
    height: num(m.height),
    logicalWidth: num(m.logicalWidth),
    logicalHeight: num(m.logicalHeight),
    refreshMillihertz: num(m.refreshMillihertz),
  };
  return mode.width > 0 && mode.height > 0 ? mode : null;
}

function parseDisplayModes(raw: unknown): RdDisplayModes[] {
  if (!Array.isArray(raw)) return [];
  return raw.flatMap((entry) => {
    if (!entry || typeof entry !== "object") return [];
    const e = entry as Record<string, unknown>;
    const current = parseDisplayMode(e.current);
    if (typeof e.displayIndex !== "number" || !current) return [];
    const modes = Array.isArray(e.modes)
      ? e.modes.map(parseDisplayMode).filter((mode): mode is RdDisplayMode => mode !== null)
      : [];
    return [{ displayIndex: e.displayIndex, customAllowed: e.customAllowed === true, changed: e.changed === true, current, modes }];
  });
}

/** Custom size bounds the host enforces (`ferryx-rd-host` display_mode.rs). */
const RD_CUSTOM_MODE_MIN = { width: 640, height: 360 };
const RD_CUSTOM_MODE_MAX = { width: 7680, height: 4320 };

/**
 * The host mode closest to a viewer window of `viewportWidth`x`viewportHeight` physical pixels:
 * the exact size where the host takes custom sizes, else the largest listed mode that fits the
 * window (at the current refresh rate when one is listed), else the smallest listed mode.
 */
export function rdModeForViewport(
  modes: RdDisplayModes,
  viewportWidth: number,
  viewportHeight: number,
): RdDisplayMode | null {
  if (modes.customAllowed) {
    const even = (value: number, min: number, max: number) => Math.min(max, Math.max(min, Math.floor(value / 2) * 2));
    const width = even(viewportWidth, RD_CUSTOM_MODE_MIN.width, RD_CUSTOM_MODE_MAX.width);
    const height = even(viewportHeight, RD_CUSTOM_MODE_MIN.height, RD_CUSTOM_MODE_MAX.height);
    const listed = modes.modes.find((mode) => mode.width === width && mode.height === height);
    return listed ?? { width, height, logicalWidth: width, logicalHeight: height, refreshMillihertz: modes.current.refreshMillihertz };
  }
  if (modes.modes.length === 0) return null;
  const area = (mode: RdDisplayMode) => mode.width * mode.height;
  const sameRefresh = (mode: RdDisplayMode) => mode.refreshMillihertz === modes.current.refreshMillihertz;
  // Prefer native (1:1 logical) modes, so a HiDPI host is not switched to a scaled look-alike.
  const rank = (mode: RdDisplayMode) =>
    area(mode) * 4 + (sameRefresh(mode) ? 2 : 0) + (mode.logicalWidth === mode.width ? 1 : 0);
  const fitting = modes.modes.filter((mode) => mode.width <= viewportWidth && mode.height <= viewportHeight);
  if (fitting.length > 0) return fitting.reduce((best, mode) => (rank(mode) > rank(best) ? mode : best));
  return modes.modes.reduce((best, mode) => (area(mode) < area(best) ? mode : best));
}

/** `2560×1440 @ 60 Hz`, with the logical size for scaled (HiDPI) modes. */
export function formatRdDisplayMode(mode: RdDisplayMode): string {
  const size = `${mode.width}×${mode.height}`;
  const scaled = mode.logicalWidth > 0 && mode.logicalWidth !== mode.width ? ` (looks like ${mode.logicalWidth}×${mode.logicalHeight})` : "";
  const hz = mode.refreshMillihertz > 0 ? ` @ ${Math.round(mode.refreshMillihertz / 100) / 10} Hz` : "";
  return size + hz + scaled;
}

export function rdDisplayModesEqual(a: RdDisplayMode, b: RdDisplayMode): boolean {
  return (
    a.width === b.width &&
    a.height === b.height &&
    a.logicalWidth === b.logicalWidth &&
    a.logicalHeight === b.logicalHeight &&
    a.refreshMillihertz === b.refreshMillihertz
  );
}

const utf8Decoder = new TextDecoder();

/**
 * Wraps a byte view in a `Blob` without copying when backed by a standard `ArrayBuffer`.
 * Falls back to `.slice()` only when the view is backed by a `SharedArrayBuffer`, which
 * the `Blob` constructor rejects per the File API spec.
 */
export function uint8ArrayToBlob(bytes: Uint8Array, type: string): Blob {
  const part: BlobPart =
    bytes.buffer instanceof ArrayBuffer
      ? (bytes as Uint8Array<ArrayBuffer>)
      : bytes.slice();
  return new Blob([part], { type });
}

function parseControlOwner(value: unknown): RdControlOwner | null {
  if (!value || typeof value !== "object") return null;
  const { ownerId, isYou } = value as Record<string, unknown>;
  if (typeof isYou !== "boolean") return null;
  return { ownerId: typeof ownerId === "string" && ownerId !== "" ? ownerId : null, isYou };
}

export function parseRdFrameMessage(frame: ArrayBuffer | Uint8Array | number[]): RdFrameMessage {
  const bytes = toBytes(frame);
  if (bytes.byteLength < 1) throw new Error("remote desktop frame is empty");
  const kind = bytes[0];
  if (kind === RD_FRAME_KIND_VIDEO) {
    if (bytes.byteLength < RD_VIDEO_HEADER_BYTES) {
      throw new Error(`remote desktop video frame is too short: ${bytes.byteLength}`);
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    return {
      kind: "video",
      width: view.getUint32(1, true),
      height: view.getUint32(5, true),
      frameId: Number(view.getBigUint64(9, true)),
      jpeg: bytes.subarray(RD_VIDEO_HEADER_BYTES),
    };
  }
  if (kind === RD_FRAME_KIND_STATUS) {
    const parsed: unknown = JSON.parse(utf8Decoder.decode(bytes.subarray(1)));
    if (!parsed || typeof parsed !== "object") throw new Error("remote desktop status frame is not an object");
    const record = parsed as { state?: unknown; reason?: unknown };
    const state = CONNECTION_STATES.find((candidate) => candidate === record.state);
    if (!state) throw new Error(`unknown remote desktop state: ${String(record.state)}`);
    return { kind: "status", state, reason: typeof record.reason === "string" ? record.reason : null };
  }
  if (kind === RD_FRAME_KIND_CURSOR) {
    const parsed: unknown = JSON.parse(utf8Decoder.decode(bytes.subarray(1)));
    if (!parsed || typeof parsed !== "object") throw new Error("remote desktop cursor frame is not an object");
    const record = parsed as Record<string, unknown>;
    const x = record.x;
    const y = record.y;
    const cursorType = record.cursorType;
    const visible = record.visible;
    if (typeof x !== "number" || !Number.isFinite(x)
      || typeof y !== "number" || !Number.isFinite(y)
      || typeof cursorType !== "number" || typeof visible !== "boolean") {
      throw new Error("remote desktop cursor frame has invalid fields");
    }
    const shapeId = record.shapeId;
    const rgbaBase64 = record.rgbaBase64;
    const width = record.width;
    const height = record.height;
    const hotspotX = record.hotspotX;
    const hotspotY = record.hotspotY;
    return {
      kind: "cursor",
      x,
      y,
      cursorType,
      visible,
      shapeId: typeof shapeId === "number" ? shapeId : null,
      rgbaBase64: typeof rgbaBase64 === "string" ? rgbaBase64 : null,
      width: typeof width === "number" ? width : null,
      height: typeof height === "number" ? height : null,
      hotspotX: typeof hotspotX === "number" ? hotspotX : null,
      hotspotY: typeof hotspotY === "number" ? hotspotY : null,
    };
  }
  if (kind === RD_FRAME_KIND_NATIVE_PRESENTED) {
    if (bytes.byteLength < 9) throw new Error(`remote desktop native-presented frame is too short: ${bytes.byteLength}`);
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    return { kind: "nativePresented", width: view.getUint32(1, true), height: view.getUint32(5, true) };
  }
  if (kind === RD_FRAME_KIND_META) {
    const parsed: unknown = JSON.parse(utf8Decoder.decode(bytes.subarray(1)));
    if (!parsed || typeof parsed !== "object") throw new Error("remote desktop meta frame is not an object");
    const r = parsed as Record<string, unknown>;
    const rawDisplays = Array.isArray(r.displays) ? r.displays : [];
    const displays: RdDisplayInfo[] = rawDisplays
      .filter((d): d is Record<string, unknown> => Boolean(d && typeof d === "object"))
      .map((d) => ({
        index: typeof d.index === "number" ? d.index : 0,
        name: typeof d.name === "string" ? d.name : "",
        width: typeof d.width === "number" ? d.width : 0,
        height: typeof d.height === "number" ? d.height : 0,
        primary: d.primary === true,
      }));
    const hostOs =
      r.hostOs === "macos" || r.hostOs === "windows" || r.hostOs === "linux" ? r.hostOs : null;
    return {
      kind: "meta",
      meta: {
        route: typeof r.route === "string" ? r.route : "relay",
        routeReason: typeof r.routeReason === "string" ? r.routeReason : null,
        hostName: typeof r.hostName === "string" ? r.hostName : "",
        hostOs,
        displays,
        activeDisplay: typeof r.activeDisplay === "number" ? r.activeDisplay : 0,
        supportsStreamOptions: r.supportsStreamOptions === true,
        width: typeof r.width === "number" ? r.width : 0,
        height: typeof r.height === "number" ? r.height : 0,
        codec: typeof r.codec === "string" ? r.codec : null,
        targetFps: typeof r.targetFps === "number" ? r.targetFps : 60,
        scalePermille: typeof r.scalePermille === "number" ? r.scalePermille : 1000,
        jpegQuality: typeof r.jpegQuality === "number" ? r.jpegQuality : 72,
        maxPresentFps: typeof r.maxPresentFps === "number" ? r.maxPresentFps : 30,
        fps: typeof r.fps === "number" ? r.fps : 0,
        rttMs: typeof r.rttMs === "number" && Number.isFinite(r.rttMs) ? r.rttMs : null,
        packetLossRatio:
          typeof r.packetLossRatio === "number" && Number.isFinite(r.packetLossRatio)
            ? r.packetLossRatio
            : null,
        clipboardAllowed: r.clipboardAllowed === true,
        inputAllowed: r.inputAllowed !== false,
        inputUnavailable: r.inputUnavailable === true,
        controlOwner: parseControlOwner(r.controlOwner),
        audioAvailable: r.audioAvailable === true,
        audioMuted: r.audioMuted === true,
        displayModes: parseDisplayModes(r.displayModes),
        displayModeError: typeof r.displayModeError === "string" ? r.displayModeError : null,
      },
    };
  }
  if (kind === RD_FRAME_KIND_AUDIO) {
    if (bytes.byteLength < RD_AUDIO_HEADER_BYTES) {
      throw new Error(`remote desktop audio frame is too short: ${bytes.byteLength}`);
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    return {
      kind: "audio",
      sampleRate: view.getUint32(1, true),
      channels: view.getUint16(5, true),
      pcm: bytes.subarray(RD_AUDIO_HEADER_BYTES),
    };
  }
  if (kind === RD_FRAME_KIND_CLIPBOARD) {
    const parsed: unknown = JSON.parse(utf8Decoder.decode(bytes.subarray(1)));
    if (!parsed || typeof parsed !== "object") throw new Error("remote desktop clipboard frame is not an object");
    const record = parsed as { text?: unknown };
    if (typeof record.text !== "string") throw new Error("remote desktop clipboard frame missing text");
    return { kind: "clipboard", text: record.text };
  }
  if (kind === RD_FRAME_KIND_CLIPBOARD_IMAGE) {
    if (bytes.byteLength <= 1) throw new Error("remote desktop clipboard image frame is empty");
    return { kind: "clipboardImage", png: bytes.subarray(1) };
  }
  if (kind === RD_FRAME_KIND_NOTICE) {
    const parsed: unknown = JSON.parse(utf8Decoder.decode(bytes.subarray(1)));
    if (!parsed || typeof parsed !== "object") throw new Error("remote desktop notice frame is not an object");
    const record = parsed as { level?: unknown; message?: unknown };
    const level = record.level === "error" || record.level === "info" ? record.level : null;
    if (!level || typeof record.message !== "string") {
      throw new Error("remote desktop notice frame has invalid fields");
    }
    return { kind: "notice", level, message: record.message };
  }
  throw new Error(`unknown remote desktop frame kind: ${String(kind)}`);
}

export type FramePoint = { x: number; y: number };
export type RdFitMode = "fit" | "actual" | "stretch";

function rdDisplaysEqual(a: RdDisplayInfo[], b: RdDisplayInfo[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    const ai = a[i];
    const bi = b[i];
    if (
      ai !== bi &&
      (ai.index !== bi.index ||
        ai.name !== bi.name ||
        ai.width !== bi.width ||
        ai.height !== bi.height ||
        ai.primary !== bi.primary)
    ) {
      return false;
    }
  }
  return true;
}

function rdDisplayModeListsEqual(a: RdDisplayModes[], b: RdDisplayModes[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    const ai = a[i];
    const bi = b[i];
    if (ai === bi) continue;
    if (
      ai.displayIndex !== bi.displayIndex ||
      ai.customAllowed !== bi.customAllowed ||
      ai.changed !== bi.changed ||
      !rdDisplayModesEqual(ai.current, bi.current) ||
      ai.modes.length !== bi.modes.length
    ) {
      return false;
    }
    if (ai.modes !== bi.modes) {
      for (let j = 0; j < ai.modes.length; j += 1) {
        if (!rdDisplayModesEqual(ai.modes[j], bi.modes[j])) return false;
      }
    }
  }
  return true;
}

/**
 * True when `next` would render the pane exactly as `prev` does, so the periodic meta refresh can
 * skip a re-render. RTT is shown rounded and the loss ratio is not shown, so jitter in either is
 * not a change.
 */
export function rdMetaRendersSame(prev: RdSessionMeta | null, next: RdSessionMeta): boolean {
  if (!prev) return false;
  if (prev === next) return true;
  const prevRtt = prev.rttMs === null ? null : Math.round(prev.rttMs);
  const nextRtt = next.rttMs === null ? null : Math.round(next.rttMs);
  return (
    prev.route === next.route &&
    prev.hostName === next.hostName &&
    prev.hostOs === next.hostOs &&
    prev.activeDisplay === next.activeDisplay &&
    prev.supportsStreamOptions === next.supportsStreamOptions &&
    prev.width === next.width &&
    prev.height === next.height &&
    prev.codec === next.codec &&
    prev.targetFps === next.targetFps &&
    prev.scalePermille === next.scalePermille &&
    prev.jpegQuality === next.jpegQuality &&
    prev.maxPresentFps === next.maxPresentFps &&
    prev.fps === next.fps &&
    prevRtt === nextRtt &&
    prev.clipboardAllowed === next.clipboardAllowed &&
    prev.inputAllowed === next.inputAllowed &&
    prev.inputUnavailable === next.inputUnavailable &&
    prev.controlOwner?.ownerId === next.controlOwner?.ownerId &&
    prev.controlOwner?.isYou === next.controlOwner?.isYou &&
    prev.audioAvailable === next.audioAvailable &&
    prev.audioMuted === next.audioMuted &&
    prev.displayModeError === next.displayModeError &&
    rdDisplaysEqual(prev.displays, next.displays) &&
    rdDisplayModeListsEqual(prev.displayModes, next.displayModes)
  );
}

/**
 * Maps a client point to normalized 0..1 coordinates of a frame drawn either aspect-fit
 * (centered, letterboxed) or 1:1 actual size inside `rect`. Points outside return null.
 */
export function mapClientPointToFrame(
  clientX: number,
  clientY: number,
  rect: { left: number; top: number; width: number; height: number },
  frameWidth: number,
  frameHeight: number,
  fitMode: RdFitMode = "fit",
): FramePoint | null {
  if (rect.width <= 0 || rect.height <= 0 || frameWidth <= 0 || frameHeight <= 0) return null;
  if (fitMode === "actual" || fitMode === "stretch") {
    const x = (clientX - rect.left) / rect.width;
    const y = (clientY - rect.top) / rect.height;
    if (x < 0 || x > 1 || y < 0 || y > 1) return null;
    return { x, y };
  }
  const scale = Math.min(rect.width / frameWidth, rect.height / frameHeight);
  const drawnWidth = frameWidth * scale;
  const drawnHeight = frameHeight * scale;
  const offsetX = rect.left + (rect.width - drawnWidth) / 2;
  const offsetY = rect.top + (rect.height - drawnHeight) / 2;
  const x = (clientX - offsetX) / drawnWidth;
  const y = (clientY - offsetY) / drawnHeight;
  if (x < 0 || x > 1 || y < 0 || y > 1) return null;
  return { x, y };
}

/** DOM `MouseEvent.button` (0 left, 1 middle, 2 right) to the RD button id; others are ignored. */
export function rdMouseButton(button: number): 0 | 1 | 2 | null {
  return button === 0 || button === 1 || button === 2 ? button : null;
}

/** `MouseEvent.buttons` bit for an RD button id (the bitmask orders right before middle). */
export function rdButtonMask(button: 0 | 1 | 2): number {
  return button === 0 ? 1 : button === 1 ? 4 : 2;
}

const WHEEL_LINE_PX = 16;
const WHEEL_LINE_NOTCH_PX = 100 / 3;

/** Modifiers bitmask matching `ferryx_rd_proto::Modifiers`. */
export const RD_MOD_SHIFT = 1 << 0;
export const RD_MOD_CTRL = 1 << 1;
export const RD_MOD_ALT = 1 << 2;
export const RD_MOD_META = 1 << 3;
export const RD_MOD_CAPS_LOCK = 1 << 4;

/** Converts DOM keyboard modifier flags into the `ferryx_rd_proto::Modifiers` bitmask. */
export function domEventModifiersMask(event: {
  shiftKey: boolean;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  getModifierState?: (key: "CapsLock") => boolean;
}): number {
  let mask = 0;
  if (event.shiftKey) mask |= RD_MOD_SHIFT;
  if (event.ctrlKey) mask |= RD_MOD_CTRL;
  if (event.altKey) mask |= RD_MOD_ALT;
  if (event.metaKey) mask |= RD_MOD_META;
  if (event.getModifierState?.("CapsLock")) mask |= RD_MOD_CAPS_LOCK;
  return mask;
}

/** True when cross-OS Cmd ↔ Ctrl remapping applies between viewer OS and remote host OS. */
export function isCrossOsRemapApplicable(
  viewerIsMac: boolean,
  hostOs: string | null | undefined,
): boolean {
  return viewerIsMac ? hostOs === "windows" || hostOs === "linux" : hostOs === "macos";
}

function isDiscretePixelWheelDelta(delta: number): boolean {
  const abs = Math.abs(delta);
  if (abs === 0 || !Number.isInteger(abs)) return false;
  return abs % 100 === 0 || abs % 120 === 0;
}

/**
 * Classifies and normalizes a DOM `WheelEvent` for remote desktop scroll injection.
 *
 * - `DOM_DELTA_LINE` (1) and `DOM_DELTA_PAGE` (2) are discrete wheel steps normalized to
 *   the host's 100 px-per-notch convention (at least 100 px for a 1-line tick).
 * - `DOM_DELTA_PIXEL` (0) marks exact integer single-axis multiples of 100/120 as discrete
 *   mouse-wheel notches, while smooth/trackpad deltas stay pixel-mode without dropping small values.
 * - Shift+Wheel double-swap guard: when `shiftKey` is held and the browser already swapped vertical
 *   wheel motion into `deltaX` (`deltaY === 0 && deltaX !== 0`), the horizontal delta is preserved
 *   without swapping axes again; when a browser leaves vertical motion on `deltaY` under Shift, it
 *   is likewise kept intact so the remote OS applies Shift+Wheel once.
 */
export function classifyWheelEvent(
  event: { deltaX: number; deltaY: number; deltaMode: number; shiftKey: boolean },
  pageHeight: number,
  sensitivity: number,
  _isMacViewer: boolean,
): { dx: number; dy: number; discrete: boolean } {
  const scale = Number.isFinite(sensitivity) && sensitivity > 0 ? sensitivity : 1;
  const page = Number.isFinite(pageHeight) && pageHeight > 0 ? pageHeight : 800;
  const rawX = Number.isFinite(event.deltaX) ? event.deltaX : 0;
  const rawY = Number.isFinite(event.deltaY) ? event.deltaY : 0;

  if (event.deltaMode === 1) {
    const normalizeLine = (delta: number) =>
      delta === 0 ? 0 : Math.sign(delta) * Math.max(100, Math.round(Math.abs(delta) * WHEEL_LINE_NOTCH_PX)) * scale;
    return { dx: normalizeLine(rawX), dy: normalizeLine(rawY), discrete: true };
  }
  if (event.deltaMode === 2) {
    const normalizePage = (delta: number) => (delta === 0 ? 0 : delta * page * scale);
    return { dx: normalizePage(rawX), dy: normalizePage(rawY), discrete: true };
  }

  const singleAxis = (rawX === 0 && rawY !== 0) || (rawY === 0 && rawX !== 0);
  const discrete = singleAxis && (isDiscretePixelWheelDelta(rawX) || isDiscretePixelWheelDelta(rawY));
  return {
    dx: rawX === 0 ? 0 : rawX * scale,
    dy: rawY === 0 ? 0 : rawY * scale,
    discrete,
  };
}

export type RdImeMode = "local" | "remote";

export { RD_IME_MODE_STORAGE_KEY, RD_REMAP_CMD_TO_CTRL_STORAGE_KEY };

export type RdInputPreferences = {
  remapCmdToCtrl: boolean;
  imeMode: RdImeMode;
};

export function readRdInputPreferences(): RdInputPreferences {
  try {
    const storage = typeof window !== "undefined" ? window.localStorage : null;
    const rawRemap = storage?.getItem(RD_REMAP_CMD_TO_CTRL_STORAGE_KEY) ?? null;
    const rawIme = storage?.getItem(RD_IME_MODE_STORAGE_KEY) ?? null;
    return {
      remapCmdToCtrl: rawRemap === "false" || rawRemap === "0" ? false : true,
      imeMode: rawIme === "remote" ? "remote" : "local",
    };
  } catch {
    return { remapCmdToCtrl: true, imeMode: "local" };
  }
}

export function writeRdInputPreference<K extends keyof RdInputPreferences>(
  key: K,
  value: RdInputPreferences[K],
): void {
  try {
    const storage = typeof window !== "undefined" ? window.localStorage : null;
    if (!storage) return;
    const storageKey =
      key === "remapCmdToCtrl" ? RD_REMAP_CMD_TO_CTRL_STORAGE_KEY : RD_IME_MODE_STORAGE_KEY;
    storage.setItem(storageKey, String(value));
  } catch {
    // Quota or disabled storage: the preference still applies for this session.
  }
}

/** Converts a WheelEvent delta to pixels regardless of its deltaMode. */
export function wheelDeltaPixels(delta: number, deltaMode: number, pagePx: number): number {
  if (deltaMode === 1) return delta * WHEEL_LINE_PX;
  if (deltaMode === 2) return delta * pagePx;
  return delta;
}

async function rdInvoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    throw toIpcError(error);
  }
}

let supportedPromise: Promise<boolean> | null = null;

/** True only in a desktop build compiled with the remote-desktop feature. Never throws. */
export function rdSupported(): Promise<boolean> {
  if (!isTauri()) return Promise.resolve(false);
  supportedPromise ??= invoke<boolean>("cmd_rd_supported").then(
    (value) => value === true,
    () => false,
  );
  return supportedPromise;
}

export function __resetRdSupportedForTests(): void {
  supportedPromise = null;
}

export function useRemoteDesktopSupported(): boolean {
  const [supported, setSupported] = useState(false);
  useEffect(() => {
    let active = true;
    void rdSupported().then((value) => {
      if (active) setSupported(value);
    });
    return () => {
      active = false;
    };
  }, []);
  return supported;
}

export type RdFrameHandler = (message: RdFrameMessage) => void;

/** Opens a viewer session; `onFrame` receives every decoded Channel message. */
export async function rdConnect(
  hostId: string,
  onFrame: RdFrameHandler,
  onFrameError?: (error: unknown) => void,
  options?: RdConnectOptions,
): Promise<{ rdSessionId: string }> {
  const frames = new Channel<ArrayBuffer | Uint8Array | number[]>((payload) => {
    let message: RdFrameMessage;
    try {
      message = parseRdFrameMessage(payload);
    } catch (error) {
      onFrameError?.(error);
      return;
    }
    onFrame(message);
  });
  return rdInvoke<{ rdSessionId: string }>("cmd_rd_connect", { hostId, frames, ...(options !== undefined ? { options } : {}) });
}

export function rdStats(rdSessionId: string): Promise<RdSessionStats> {
  return rdInvoke<RdSessionStats>("cmd_rd_stats", { rdSessionId });
}

export function rdDisplayRefresh(): Promise<RdDisplayRefreshInfo> {
  return rdInvoke<RdDisplayRefreshInfo>("cmd_rd_display_refresh");
}

export async function onRdDisplayRefreshChanged(handler: (change: RdDisplayRefreshChange) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<RdDisplayRefreshChange>("rd-display-refresh-changed", (event) => handler(event.payload));
}

export function rdSetOptions(rdSessionId: string, options: RdStreamOptionsUpdate): Promise<void> {
  return rdInvoke<void>("cmd_rd_set_options", { rdSessionId, options });
}

export function rdSetAudio(rdSessionId: string, muted: boolean, volume: number): Promise<void> {
  return rdInvoke<void>("cmd_rd_set_audio", { rdSessionId, muted, volume });
}

export function rdClipboardSend(rdSessionId: string, text: string): Promise<void> {
  return rdInvoke<void>("cmd_rd_clipboard_send", { rdSessionId, text });
}

/** The last attach or detach of each session that has not finished yet. */
const pendingSurfaceCalls = new Map<string, Promise<unknown>>();

/**
 * Runs a session's attach and detach calls one after another. The backend creates the video window
 * before it stores it, so a detach that overtakes its attach would find nothing to remove.
 */
function surfaceCallInOrder<T>(rdSessionId: string, call: () => Promise<T>): Promise<T> {
  const previous = pendingSurfaceCalls.get(rdSessionId);
  const next = previous ? previous.then(call, call) : call();
  pendingSurfaceCalls.set(rdSessionId, next);
  const forget = () => {
    if (pendingSurfaceCalls.get(rdSessionId) === next) pendingSurfaceCalls.delete(rdSessionId);
  };
  void next.then(forget, forget);
  return next;
}

export function rdSurfaceAttach(rdSessionId: string, bounds: RdLogicalBounds): Promise<RdSurfaceAttachResponse> {
  return surfaceCallInOrder(rdSessionId, () =>
    rdInvoke<RdSurfaceAttachResponse>("cmd_rd_surface_attach", { rdSessionId, bounds }));
}

export function rdSurfaceUpdateBounds(rdSessionId: string, bounds: RdLogicalBounds, visible: boolean): Promise<void> {
  return rdInvoke<void>("cmd_rd_surface_update_bounds", { rdSessionId, bounds, visible });
}

export function rdSurfaceDetach(rdSessionId: string): Promise<void> {
  return surfaceCallInOrder(rdSessionId, () => rdInvoke<void>("cmd_rd_surface_detach", { rdSessionId }));
}

export function rdInput(rdSessionId: string, events: RdInputEvent[]): Promise<void> {
  return rdInvoke<void>("cmd_rd_input", { rdSessionId, events });
}

/** Asks the host to make this viewer the input owner; the new owner arrives in the next meta. */
export function rdTakeControl(rdSessionId: string): Promise<{ granted: boolean; ownerId: string }> {
  return rdInvoke<{ granted: boolean; ownerId: string }>("cmd_rd_take_control", { rdSessionId });
}

export function rdReleaseControl(rdSessionId: string): Promise<{ released: boolean }> {
  return rdInvoke<{ released: boolean }>("cmd_rd_release_control", { rdSessionId });
}

let activeInputCaptureOwner: symbol | null = null;
let inputCaptureQueue: Promise<void> = Promise.resolve();

function enqueueInputCaptureSync(task: () => Promise<void>): Promise<void> {
  const next = inputCaptureQueue.catch(() => undefined).then(task);
  inputCaptureQueue = next.catch(() => undefined);
  return next;
}

export async function rdSetInputCapture(
  sessionId: string | null,
  captureShortcuts: boolean,
  remapCmdToCtrl: boolean,
  fullscreen = false,
): Promise<void> {
  if (!isTauri()) return;
  const args: Record<string, unknown> = {
    sessionId,
    captureShortcuts,
    remapCmdToCtrl,
  };
  if (fullscreen) args.fullscreen = true;
  await rdInvoke<void>("cmd_rd_set_input_capture", args);
}

/**
 * Coordinates `cmd_rd_set_input_capture` across multiple mounted `RemoteDesktopPane` instances
 * (e.g. hidden tabs kept alive by `GlobalRemoteDesktopCanvas` alongside an active pane) so an
 * inactive or unmounting pane never clears the active pane's native shortcut capture. IPC writes
 * are serialized in FIFO order so tab switches never reorder a stale clear behind a new claim.
 */
export function claimRdInputCapture(
  ownerId: symbol,
  sessionId: string | null,
  captureShortcuts: boolean,
  remapCmdToCtrl: boolean,
  fullscreen = false,
): Promise<void> {
  const active = sessionId !== null && (captureShortcuts || fullscreen);
  if (active) {
    activeInputCaptureOwner = ownerId;
    return enqueueInputCaptureSync(() =>
      rdSetInputCapture(sessionId, captureShortcuts, remapCmdToCtrl, fullscreen),
    );
  }
  if (activeInputCaptureOwner !== null && activeInputCaptureOwner !== ownerId) {
    return Promise.resolve();
  }
  activeInputCaptureOwner = null;
  return enqueueInputCaptureSync(() =>
    rdSetInputCapture(null, false, remapCmdToCtrl, false),
  );
}

export function releaseRdInputCapture(
  ownerId: symbol,
  remapCmdToCtrl = false,
): Promise<void> {
  if (activeInputCaptureOwner !== null && activeInputCaptureOwner !== ownerId) {
    return Promise.resolve();
  }
  activeInputCaptureOwner = null;
  return enqueueInputCaptureSync(() =>
    rdSetInputCapture(null, false, remapCmdToCtrl, false),
  );
}

export function __resetRdInputCaptureForTests(): void {
  activeInputCaptureOwner = null;
  inputCaptureQueue = Promise.resolve();
}

export async function rdReadLocalClipboard(): Promise<string> {
  if (isTauri()) {
    return rdInvoke<string>("cmd_rd_read_local_clipboard");
  }
  if (typeof navigator !== "undefined" && typeof navigator.clipboard?.readText === "function") {
    return navigator.clipboard.readText();
  }
  throw new Error("Local clipboard read is unavailable.");
}

export async function rdWriteLocalClipboard(text: string): Promise<void> {
  if (isTauri()) {
    await rdInvoke<void>("cmd_rd_write_local_clipboard", { text });
    return;
  }
  if (typeof navigator !== "undefined" && typeof navigator.clipboard?.writeText === "function") {
    await navigator.clipboard.writeText(text);
    return;
  }
  throw new Error("Local clipboard write is unavailable.");
}

export function rdSpecialKey(rdSessionId: string, action: RdSpecialKeyAction): Promise<void> {
  return rdInvoke<void>("cmd_rd_special_key", { rdSessionId, action });
}

export function rdSetStreamOptions(rdSessionId: string, options: RdStreamOptions): Promise<RdSessionMeta> {
  return rdInvoke<RdSessionMeta>("cmd_rd_set_stream_options", { rdSessionId, options });
}

export function rdSendClipboard(rdSessionId: string, text: string): Promise<void> {
  return rdInvoke<void>("cmd_rd_send_clipboard", { rdSessionId, text });
}

export function rdSendClipboardImage(rdSessionId: string, pngBase64?: string | null): Promise<number> {
  return rdInvoke<number>("cmd_rd_send_clipboard_image", {
    rdSessionId,
    pngBase64: pngBase64 ?? null,
  });
}

export function rdCopyClipboardImage(pngBase64: string): Promise<void> {
  return rdInvoke<void>("cmd_rd_copy_clipboard_image", { pngBase64 });
}

export function rdUploadFile(
  rdSessionId: string,
  fileName: string,
  dataBase64: string,
): Promise<RdUploadedFile> {
  return rdInvoke<RdUploadedFile>("cmd_rd_upload_file", {
    rdSessionId,
    fileName,
    dataBase64,
  });
}

export function rdDownloadFile(
  rdSessionId: string,
  remotePath: string,
): Promise<RdDownloadedFile> {
  return rdInvoke<RdDownloadedFile>("cmd_rd_download_file", {
    rdSessionId,
    remotePath,
  });
}

export function rdSetAudioMuted(rdSessionId: string, muted: boolean): Promise<boolean> {
  return rdInvoke<boolean>("cmd_rd_set_audio_muted", { rdSessionId, muted });
}

/** Switches a host display to `mode`; `null` restores the mode it had before this host changed it. */
export function rdSetDisplayMode(
  rdSessionId: string,
  displayIndex: number,
  mode: RdDisplayMode | null,
): Promise<void> {
  return rdInvoke<void>("cmd_rd_set_display_mode", { rdSessionId, displayIndex, mode });
}

export function rdRequestKeyframe(rdSessionId: string): Promise<void> {
  return rdInvoke<void>("cmd_rd_request_keyframe", { rdSessionId });
}

export function rdDisconnect(rdSessionId: string): Promise<void> {
  return rdInvoke<void>("cmd_rd_disconnect", { rdSessionId });
}

export function rdHostState(): Promise<RdHostState> {
  return rdInvoke<RdHostState>("cmd_rd_host_state");
}

export function rdHostSet(settings: RdHostSettings): Promise<RdHostState> {
  return rdInvoke<RdHostState>("cmd_rd_host_set", {
    enabled: settings.enabled,
    allowInput: settings.allowInput,
    allowClipboard: settings.allowClipboard,
    allowMicrophone: settings.allowMicrophone,
    ...(settings.allowAgentControl !== undefined
      ? { allowAgentControl: settings.allowAgentControl }
      : {}),
  });
}

/** Immediately releases all held agent inputs, revokes the active driver lease, and drops the agent session. */
export function rdHostKickAgent(): Promise<RdHostState> {
  return rdInvoke<RdHostState>("cmd_rd_host_kick_agent");
}

/** Resolves a pending remote desktop agent human-handoff request. */
export function rdHostResolveHandoff(
  requestId: string | null,
  outcome: "completed" | "cancelled",
): Promise<RdHostState> {
  return rdInvoke<RdHostState>("cmd_rd_host_resolve_handoff", { requestId, outcome });
}

/** Installs, updates (`install` again) or removes the virtual microphone behind the admin prompt. */
export function rdHostMicDriver(action: RdHostMicDriverAction): Promise<RdHostState> {
  return rdInvoke<RdHostState>("cmd_rd_host_mic_driver", { action });
}

export function rdHostRespond(requestId: string, approve: boolean): Promise<void> {
  return rdInvoke<void>("cmd_rd_host_respond", { requestId, approve });
}

export type RdAudioDeviceInfo = {
  name: string;
  isDefault: boolean;
};

export function rdListAudioDevices(): Promise<RdAudioDeviceInfo[]> {
  return rdInvoke<RdAudioDeviceInfo[]>("cmd_rd_list_audio_devices");
}

export function rdSetAudioDevice(rdSessionId: string, deviceName: string | null): Promise<void> {
  return rdInvoke<void>("cmd_rd_set_audio_device", { rdSessionId, deviceName });
}

/** Why the viewer cannot use its microphone; mirrors `MicUnavailable` in the backend. */
export type RdMicReason =
  | "peer_unsupported"
  | "not_granted"
  | "not_installed"
  | "needs_update"
  | "host_unsupported"
  | "permission_denied"
  | "device_error"
  | "other_pane_active";

export type RdMicState = {
  rdSessionId: string;
  available: boolean;
  reason: RdMicReason | null;
  enabled: boolean;
  /** The host confirms that it receives the audio. */
  reachingHost: boolean;
  /** Input level in dBFS while capturing. */
  levelDb: number | null;
  latencyMs: number | null;
  /** The host's receive-side readings while capturing. */
  stats: RdMicStats | null;
};

export type RdMicStats = {
  lossPermille: number;
  fecFrames: number;
  plcFrames: number;
  bufferedMs: number;
};

export const RD_MIC_STATE_EVENT = "rd-mic-state";

export function rdSetMic(rdSessionId: string, enabled: boolean): Promise<void> {
  return rdInvoke<void>("cmd_rd_set_mic", { rdSessionId, enabled });
}

export function rdListMicDevices(): Promise<RdAudioDeviceInfo[]> {
  return rdInvoke<RdAudioDeviceInfo[]>("cmd_rd_list_mic_devices");
}

export function rdSetMicDevice(rdSessionId: string, deviceName: string | null): Promise<void> {
  return rdInvoke<void>("cmd_rd_set_mic_device", { rdSessionId, deviceName });
}

// The level meter changes 20 times a second, so microphone state lives outside the pane's React
// state: only the controls that show it subscribe, per session.
const micStates = new Map<string, RdMicState>();
const micSubscribers = new Set<() => void>();
let micUnlisten: Promise<UnlistenFn> | null = null;

function subscribeRdMic(onChange: () => void): () => void {
  micSubscribers.add(onChange);
  if (isTauri()) {
    micUnlisten ??= listen<RdMicState>(RD_MIC_STATE_EVENT, ({ payload }) => {
      micStates.set(payload.rdSessionId, payload);
      for (const notify of micSubscribers) notify();
    });
  }
  return () => {
    micSubscribers.delete(onChange);
    if (micSubscribers.size > 0 || !micUnlisten) return;
    void micUnlisten.then(
      (stop) => stop?.(),
      () => undefined,
    );
    micUnlisten = null;
  };
}

/** The backend's latest microphone state for a session, or `null` before the first one. */
export function useRdMicState(rdSessionId: string | null): RdMicState | null {
  return useSyncExternalStore(subscribeRdMic, () => (rdSessionId ? (micStates.get(rdSessionId) ?? null) : null));
}

export function __resetRdMicForTests(): void {
  micStates.clear();
  micSubscribers.clear();
  micUnlisten = null;
}

export function rdWakeOnLan(macAddress: string, broadcastAddr?: string): Promise<void> {
  return rdInvoke<void>("cmd_rd_wake_on_lan", { macAddress, broadcastAddr: broadcastAddr ?? null });
}

export async function onRdHostConsent(handler: (request: RdHostConsentRequest) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<RdHostConsentRequest>(RD_HOST_CONSENT_EVENT, (event) => {
    const payload = event.payload;
    if (payload && typeof payload.requestId === "string") {
      handler({ requestId: payload.requestId, clientName: typeof payload.clientName === "string" ? payload.clientName : "" });
    }
  });
}

export async function onRdHostMic(handler: (activeGuests: string[]) => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<{ activeGuests?: unknown }>(RD_HOST_MIC_EVENT, (event) => {
    const guests = event.payload?.activeGuests;
    handler(Array.isArray(guests) ? guests.filter((guest): guest is string => typeof guest === "string") : []);
  });
}

export async function onRdHostStateChanged(handler: () => void): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<unknown>(RD_HOST_STATE_CHANGED_EVENT, () => {
    handler();
  });
}

export async function onRdHostHandoffChanged(
  handler: (handoff: RdHandoffRecord | null) => void,
): Promise<UnlistenFn> {
  if (!isTauri()) return () => undefined;
  return listen<RdHandoffRecord | null>(RD_HOST_HANDOFF_CHANGED_EVENT, (event) => {
    const payload = event.payload;
    if (payload && typeof payload === "object" && typeof payload.requestId === "string") {
      handler(payload);
    } else {
      handler(null);
    }
  });
}

export const RD_ERROR_MESSAGES: Record<string, string> = {
  RD_UNSUPPORTED: "Remote desktop is not available in this build.",
  RD_HOST_OFFLINE: "The machine is offline or unreachable.",
  RD_HOST_DISABLED: "Remote desktop hosting is turned off on that machine.",
  RD_AGENT_DISABLED: "Agent control of remote desktop is turned off on that machine.",
  RD_INPUT_DISABLED: "Remote input is turned off on that machine.",
  RD_CLIPBOARD_DISABLED: "Remote clipboard sharing is turned off on that machine.",
  RD_DRIVER_BUSY: "Another agent currently holds control of that desktop.",
  RD_HANDOFF_ACTIVE: "Agent control is paused while waiting for human handoff.",
  RD_PERMISSION_REQUIRED: "The machine has not granted remote desktop access to this device.",
  RD_REPAIR_REQUIRED: "This machine was added with a method Ferryx no longer supports. Add it again with your Ferryx account.",
  RD_NOT_FOUND: "The remote desktop session no longer exists.",
  RD_CONNECT_FAILED: "Could not connect to the remote desktop.",
  RD_HOST_START_FAILED: "That machine's remote desktop host could not start.",
  RD_SHARE_REFUSED: "That share has ended or belongs to another device.",
  RD_SHARE_RELAY_REQUIRED: "A shared desktop opens only through the relay.",
  RD_SHARE_UNSUPPORTED: "The remote desktop service on that machine cannot host shares.",
};

/** User-facing text for a structured RD error, matched by code only. */
export function rdErrorMessage(error: StructuredIpcError): string {
  return RD_ERROR_MESSAGES[error.code] ?? userFacingError(error, {
    lead: "Couldn't complete the remote desktop action.",
  });
}

/**
 * Serializes input batches: at most one `cmd_rd_input` is in flight; events queued meanwhile go
 * out together. Consecutive absolute mouse moves keep the newest position; relative moves
 * and wheel deltas sum so coalescing preserves the total motion and scroll distance.
 *
 * High-frequency continuous motion/scroll events (`mouseMove`, `relativeMove`, `wheel`) are
 * coalesced per animation frame (`requestAnimationFrame`, falling back to an 8 ms timer when
 * `requestAnimationFrame` is unavailable) so 1000 Hz mice/trackpads do not storm IPC. Discrete
 * barriers (`mouseButton`, `key`, `unicodeText`) cancel any pending frame timer and flush
 * immediately in exact event order with zero added input lag.
 */
export class RdInputSender {
  private queue: RdInputEvent[] = [];
  private inFlight = false;
  private closed = false;
  private flushHandle: number | null = null;
  private flushUsesRaf = false;
  private hasImmediateEvent = false;
  private readonly rdSessionId: string;
  private readonly send: (rdSessionId: string, events: RdInputEvent[]) => Promise<void>;
  private readonly onError: (error: unknown) => void;

  constructor(
    rdSessionId: string,
    send: (rdSessionId: string, events: RdInputEvent[]) => Promise<void> = rdInput,
    onError: (error: unknown) => void = () => undefined,
  ) {
    this.rdSessionId = rdSessionId;
    this.send = send;
    this.onError = onError;
  }

  private static isCoalescible(event: RdInputEvent): boolean {
    return event.kind === "mouseMove" || event.kind === "relativeMove" || event.kind === "wheel";
  }

  push(event: RdInputEvent): void {
    if (this.closed) return;
    const last = this.queue[this.queue.length - 1];
    if (event.kind === "mouseMove" && last?.kind === "mouseMove") {
      this.queue[this.queue.length - 1] = event;
    } else if (event.kind === "relativeMove" && last?.kind === "relativeMove") {
      this.queue[this.queue.length - 1] = { kind: "relativeMove", dx: last.dx + event.dx, dy: last.dy + event.dy };
    } else if (event.kind === "wheel" && last?.kind === "wheel" && Boolean(event.discrete) === Boolean(last.discrete)) {
      this.queue[this.queue.length - 1] =
        event.discrete !== undefined || last.discrete !== undefined
          ? { kind: "wheel", dx: last.dx + event.dx, dy: last.dy + event.dy, discrete: Boolean(event.discrete) }
          : { kind: "wheel", dx: last.dx + event.dx, dy: last.dy + event.dy };
    } else {
      this.queue.push(event);
    }

    if (!RdInputSender.isCoalescible(event)) {
      this.hasImmediateEvent = true;
      this.cancelScheduledFlush();
      this.pump();
      return;
    }
    if (!this.inFlight) {
      this.scheduleCoalescedFlush();
    }
  }

  close(): void {
    this.closed = true;
    this.cancelScheduledFlush();
    this.queue = [];
    this.hasImmediateEvent = false;
  }

  private scheduleCoalescedFlush(): void {
    if (this.flushHandle !== null || this.closed) return;
    if (typeof requestAnimationFrame === "function") {
      this.flushUsesRaf = true;
      this.flushHandle = requestAnimationFrame(() => {
        this.flushHandle = null;
        this.flushUsesRaf = false;
        this.pump();
      });
    } else {
      this.flushUsesRaf = false;
      this.flushHandle = setTimeout(() => {
        this.flushHandle = null;
        this.pump();
      }, 8) as unknown as number;
    }
  }

  private cancelScheduledFlush(): void {
    if (this.flushHandle === null) return;
    const handle = this.flushHandle;
    const usesRaf = this.flushUsesRaf;
    this.flushHandle = null;
    this.flushUsesRaf = false;
    if (usesRaf && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(handle);
    } else {
      clearTimeout(handle);
    }
  }

  private pump(): void {
    if (this.inFlight || this.closed || this.queue.length === 0) return;
    this.cancelScheduledFlush();
    const batch = this.queue;
    this.queue = [];
    this.hasImmediateEvent = false;
    this.inFlight = true;
    void this.send(this.rdSessionId, batch)
      .catch((error: unknown) => {
        if (!this.closed) this.onError(error);
      })
      .finally(() => {
        this.inFlight = false;
        if (this.closed || this.queue.length === 0) return;
        if (this.hasImmediateEvent) {
          this.pump();
        } else {
          this.scheduleCoalescedFlush();
        }
      });
  }
}

/**
 * Lightweight cross-platform Web Audio player for decoded 48kHz stereo f32 LE PCM chunks.
 * Safe no-op in environments without AudioContext (e.g. jsdom tests).
 */
export class RdAudioPlayer {
  private ctx: AudioContext | null = null;
  private gain: GainNode | null = null;
  private nextTime = 0;
  private muted = false;
  private closed = false;

  setMuted(muted: boolean): void {
    this.muted = muted;
    if (this.gain && this.ctx) {
      this.gain.gain.setValueAtTime(muted ? 0 : 1, this.ctx.currentTime);
    }
    if (!muted) this.resume();
  }

  resume(): void {
    if (this.closed || !this.ctx || this.ctx.state !== "suspended") return;
    void this.ctx.resume().catch(() => undefined);
  }

  push(frame: RdAudioFrame): void {
    if (this.closed || this.muted || frame.channels === 0 || frame.sampleRate === 0) return;
    const bytesPerFrame = frame.channels * 4;
    const sampleFrames = Math.floor(frame.pcm.byteLength / bytesPerFrame);
    if (sampleFrames <= 0) return;
    const AudioCtx =
      typeof globalThis !== "undefined"
        ? (globalThis.AudioContext ?? (globalThis as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext)
        : undefined;
    if (!AudioCtx) return;
    if (!this.ctx) {
      try {
        this.ctx = new AudioCtx({ sampleRate: frame.sampleRate });
        this.gain = this.ctx.createGain();
        this.gain.gain.value = this.muted ? 0 : 1;
        this.gain.connect(this.ctx.destination);
      } catch {
        return;
      }
    }
    if (this.ctx.state === "suspended") {
      void this.ctx.resume().catch(() => undefined);
    }
    const buffer = this.ctx.createBuffer(frame.channels, sampleFrames, frame.sampleRate);
    const view = new DataView(frame.pcm.buffer, frame.pcm.byteOffset, sampleFrames * bytesPerFrame);
    for (let ch = 0; ch < frame.channels; ch += 1) {
      const channelData = buffer.getChannelData(ch);
      for (let i = 0; i < sampleFrames; i += 1) {
        channelData[i] = view.getFloat32((i * frame.channels + ch) * 4, true);
      }
    }
    const source = this.ctx.createBufferSource();
    source.buffer = buffer;
    source.connect(this.gain ?? this.ctx.destination);
    const now = this.ctx.currentTime;
    if (this.nextTime < now || this.nextTime > now + 0.18) {
      this.nextTime = now + 0.02;
    }
    source.start(this.nextTime);
    this.nextTime += buffer.duration;
  }

  close(): void {
    this.closed = true;
    const ctx = this.ctx;
    this.ctx = null;
    this.gain = null;
    this.nextTime = 0;
    if (ctx) {
      void ctx.close().catch(() => undefined);
    }
  }
}

type CapturedShortcutHandler = (action: RdSpecialKeyAction) => boolean;
const shortcutCaptureHandlers = new Set<CapturedShortcutHandler>();

/** Registers an active RemoteDesktopPane handler for native menu shortcuts (e.g. macOS Cmd+W). */
export function registerRemoteDesktopShortcutCapture(handler: CapturedShortcutHandler): () => void {
  shortcutCaptureHandlers.add(handler);
  return () => {
    shortcutCaptureHandlers.delete(handler);
  };
}

/** Forwards a native menu shortcut to a focused RemoteDesktopPane with shortcut capture enabled. */
export function forwardCapturedRemoteDesktopShortcut(action: RdSpecialKeyAction): boolean {
  for (const handler of shortcutCaptureHandlers) {
    if (handler(action)) return true;
  }
  return false;
}
