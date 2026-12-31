import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type CompositionEvent,
  type DragEvent,
  type FocusEvent as ReactFocusEvent,
  type KeyboardEvent,
  type PointerEvent,
} from "react";
import { isTauri } from "@tauri-apps/api/core";
import {
  AlertCircle,
  Check,
  Clipboard,
  ChevronDown,
  ChevronUp,
  Download,
  FolderUp,
  GripVertical,
  Image as ImageIcon,
  Keyboard,
  LoaderCircle,
  Maximize2,
  Minimize2,
  Monitor,
  Power,
  RefreshCw,
  SlidersHorizontal,
  Upload,
  Volume2,
  VolumeX,
} from "lucide-react";
import { useNativeTerminalVisibilityState } from "../lib/nativeTerminalVisibility";
import { isMacShortcutPlatform } from "../lib/shortcuts";
import { reconnectingText } from "../lib/supervisorConnection";
import { toIpcError } from "../lib/tauri";
import { errorDetail, plainError, userFacingError, type PlainError } from "../lib/userFacingError";
import { isMacHost } from "../lib/platform";
import { localized, tr } from "../mail/app/i18n/language";
import {
  classifyWheelEvent,
  claimRdInputCapture,
  domEventModifiersMask,
  formatRdDisplayMode,
  isCrossOsRemapApplicable,
  mapClientPointToFrame,
  rdMetaRendersSame,
  onRdDisplayRefreshChanged,
  rdDisplayModesEqual,
  rdModeForViewport,
  RD_ERROR_MESSAGES,
  RD_MAX_CLIPBOARD_TEXT_BYTES,
  RD_MAX_UNICODE_TEXT_UNITS,
  RD_MOD_META,
  uint8ArrayToBlob,
  RD_QUALITY_PRESETS,
  RD_UNICODE_CHUNK_UNITS,
  RdAudioPlayer,
  rdCopyClipboardImage,
  rdDisplayRefresh,
  rdDownloadFile,
  rdButtonMask,
  rdInput,
  rdMouseButton,
  rdReadLocalClipboard,
  rdRequestKeyframe,
  rdListAudioDevices,
  rdSendClipboard,
  rdSendClipboardImage,
  rdSetAudio,
  rdSetAudioDevice,
  rdSetAudioMuted,
  rdSetDisplayMode,
  rdSetOptions,
  rdSetStreamOptions,
  rdSpecialKey,
  rdSurfaceAttach,
  rdSurfaceDetach,
  rdSurfaceUpdateBounds,
  rdUploadFile,
  rdWriteLocalClipboard,
  readRdInputPreferences,
  registerRemoteDesktopShortcutCapture,
  releaseRdInputCapture,
  splitUnicodeTextChunks,
  writeRdInputPreference,
  type RdConnectionState,
  type RdAudioDeviceInfo,
  type RdCursorFrame,
  type RdDisplayMode,
  type RdFitMode,
  type RdFrameMessage,
  type RdImeMode,
  type RdInputEvent,
  type RdLogicalBounds,
  type RdPlayoutMode,
  type RdQualityPresetId,
  type RdScaleMode,
  type RdSessionMeta,
  type RdSpecialKeyAction,
  type RdSurfaceAttachResponse,
  type RdStreamOptions,
  type RdVideoFrame,
} from "../lib/remoteDesktop";
import {
  remoteDesktopStore,
  useRemoteDesktopSession,
  type RemoteDesktopStatus,
} from "../state/remoteDesktopStore";
import { cn } from "../lib/cn";
import {
  computeToolbarMenuPlacement,
  isToolbarDragHandle,
  RD_TOOLBAR_DRAG_THRESHOLD_PX,
  readRdToolbarPosition,
  toolbarOffsetFromPosition,
  toolbarPositionFromOffset,
  writeRdToolbarPosition,
  type RdToolbarMenuPlacement,
  type RdToolbarPosition,
} from "../lib/remoteDesktopToolbarPosition";
import { RemoteDesktopStatsOverlay } from "./RemoteDesktopStatsOverlay";
import { readRdPreferences, RemoteDesktopToolbar, writeRdPreference } from "./RemoteDesktopToolbar";
import { RdMicButton, RdMicDeviceSelect } from "./remoteDesktop/RdMicControls";
import { loadRdHostQuality, saveRdHostQuality } from "../lib/remoteDesktopPrefs";
import { Button } from "./ui/button";
import { ErrorNote } from "./ui/ErrorNote";
import { Input } from "./ui/input";
import { Dialog, DialogContent, DialogTitle, DialogDescription } from "./ui/dialog";

export type RemoteDesktopPaneProps = {
  hostId: string;
  label: string;
  /** False while the owning tab is hidden; the session is kept alive but nothing is drawn or sent. */
  visible: boolean;
  /** True while pane drop feedback covers this pane; input is suspended so the drop wins. */
  occluded?: boolean;
  /** True in dedicated full-canvas Remote Desktop mode so keyboard focus moves to remote input automatically. */
  autoFocus?: boolean;
};

type OpenMenu = "display" | "keys" | "quality" | "clipboard" | "files" | null;

type ToolbarNotice = { tone: "info" | "error"; text: string };

type RemoteClipboardImageState = {
  url: string;
  base64: string;
  bytes: number;
};

type RdFileTransferRecord = {
  id: string;
  direction: "upload" | "download";
  name: string;
  path: string;
  bytes: number;
};

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  const chunkSize = 0x8000;
  for (let offset = 0; offset < bytes.length; offset += chunkSize) {
    const slice = bytes.subarray(offset, offset + chunkSize);
    binary += String.fromCharCode(...slice);
  }
  return btoa(binary);
}

function formatByteSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function hasNonAsciiPrintable(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    if (value.charCodeAt(i) > 0x7f) return true;
  }
  return false;
}

function readFileAsBase64(file: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(new Error("Could not read local file."));
    reader.onload = () => {
      const result = typeof reader.result === "string" ? reader.result : "";
      const comma = result.indexOf(",");
      resolve(comma >= 0 ? result.slice(comma + 1) : result);
    };
    reader.readAsDataURL(file);
  });
}

const lastMetaBySessionId = new Map<string, RdSessionMeta>();

/** Which presenter owns this pane's pixels: the native wgpu surface or the in-DOM Canvas 2D. */
type RdPresentBackend = "wgpu" | "canvas2d";

/**
 * Delay before a layout change is reported to the host as a new physical viewport. Every report
 * rescales the remote stream, so a drag-resize must settle first. Bounds are never debounced:
 * the native surface has to track the pane continuously.
 */
const VIEWPORT_OPTIONS_DEBOUNCE_MS = 150;

/** Largest remote cursor image turned into a CSS cursor; browsers ignore bigger ones anyway. */
const MAX_CURSOR_EDGE_PX = 256;
/** Window after `compositionend` in which WKWebView may re-deliver the terminating keydown. */
const COMPOSITION_TAIL_WINDOW_MS = 50;

const STATUS_LABEL: Record<RdConnectionState, string> = localized<Record<RdConnectionState, string>>({
  en: {
    connecting: "Connecting…",
    connected: "Connected",
    reconnecting: "Reconnecting…",
    ended: "Session ended",
  },
  ko: {
    connecting: "연결하는 중…",
    connected: "연결됨",
    reconnecting: "다시 연결하는 중…",
    ended: "세션이 종료되었습니다",
  },
});

function rdPlainError(error: unknown, lead: string): PlainError {
  const ipc = toIpcError(error);
  const mapped = RD_ERROR_MESSAGES[ipc.code];
  if (mapped) return { text: mapped, detail: errorDetail(ipc) };
  return plainError(ipc, lead);
}

function rdUserErrorText(error: unknown, lead: string): string {
  const ipc = toIpcError(error);
  const mapped = RD_ERROR_MESSAGES[ipc.code];
  if (mapped) return mapped;
  return userFacingError(ipc, { lead });
}

const AUTO_RETRY_INITIAL_MS = 1_000;
const AUTO_RETRY_MAX_MS = 30_000;

const NON_RETRYABLE_RD_CODES = new Set([
  "RD_PERMISSION_REQUIRED",
  "RD_REPAIR_REQUIRED",
  "RD_UNSUPPORTED",
  "RD_HOST_DISABLED",
  "RD_AGENT_DISABLED",
  "RD_HOST_START_FAILED",
  "PERMISSION_DENIED",
  "UNAUTHORIZED",
  "FORBIDDEN",
  "REPAIR_REQUIRED",
  "MACHINE_KEY_CHANGED",
  "DEVICE_REVOKED",
  "E2E_REQUIRED",
  "E2E_UNSUPPORTED",
  "HOST_UNKNOWN",
  "UNKNOWN_HOST",
  "HOST_NOT_FOUND",
  "MACHINE_NOT_FOUND",
  "MISSING_MACHINE",
  "UNSUPPORTED",
  "DAEMON_UPDATE_REQUIRED",
  "DAEMON_UPGRADE_REQUIRED",
  "SSH_DAEMON_UPGRADE_REQUIRED",
  "UPDATE_REQUIRED",
  "SUPERVISOR_HOLDER_OUTDATED",
  "SUPERVISOR_HOLDER_REPAIR_REQUIRED",
  "PLAN_LIMIT",
]);

function isNonRetryableRdError(code: string | undefined): boolean {
  if (!code) return false;
  if (NON_RETRYABLE_RD_CODES.has(code)) return true;
  return code.startsWith("PLAN_LIMIT") || code.endsWith("_LIMIT");
}

const SPECIAL_KEY_ITEMS: ReadonlyArray<{ action: RdSpecialKeyAction; label: string; hint?: string }> = [
  { action: "ctrlAltDel", label: "Ctrl + Alt + Del", hint: "SAS" },
  { action: "altTab", label: "Alt + Tab" },
  { action: "cmdTab", label: "Cmd + Tab" },
  { action: "meta", label: "Win / Cmd" },
  { action: "altF4", label: "Alt + F4" },
  { action: "cmdW", label: "Cmd + W" },
  { action: "ctrlW", label: "Ctrl + W" },
  { action: "printScreen", label: "Print Screen" },
  { action: "escape", label: "Esc" },
];

function statusDotClass(
  status: RemoteDesktopStatus,
  wireState: RdConnectionState | null,
  reconnecting = false,
): string {
  if (reconnecting || status === "connecting" || wireState === "reconnecting") return "bg-status-warning";
  if (status === "connected") return "bg-status-success";
  if (status === "error") return "bg-destructive";
  return "bg-muted-foreground/40";
}

function formatTelemetry(meta: RdSessionMeta | null, frameSize: { width: number; height: number } | null): string {
  const parts: string[] = [];
  const w = meta?.width || frameSize?.width || 0;
  const h = meta?.height || frameSize?.height || 0;
  if (w > 0 && h > 0) parts.push(`${w}×${h}`);
  if (meta && meta.fps > 0) parts.push(`${meta.fps} fps`);
  if (meta?.rttMs !== null && meta?.rttMs !== undefined) parts.push(`${Math.round(meta.rttMs)} ms`);
  return parts.join(" · ");
}

/**
 * The host command takes `Option<LogicalBounds>`: `null` hides the native child surface without
 * claiming any geometry, which is how a modal or a hidden tab takes the pixels back.
 */
const updateSurfaceBounds = rdSurfaceUpdateBounds as (
  rdSessionId: string,
  bounds: RdLogicalBounds | null,
  visible: boolean,
) => Promise<void>;

type RdDomKeyEvent = {
  key: string;
  code: string;
  keyCode: number;
  repeat: boolean;
  isComposing: boolean;
  ctrlKey: boolean;
  shiftKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  getModifierState?: (key: "CapsLock") => boolean;
  preventDefault: () => void;
  stopPropagation: () => void;
};

/** `Ctrl+Shift+Alt+S` toggles the stats HUD and is never forwarded to the remote host. */
function isStatsShortcut(event: Pick<RdDomKeyEvent, "ctrlKey" | "shiftKey" | "altKey" | "metaKey" | "code">): boolean {
  return event.ctrlKey && event.shiftKey && event.altKey && !event.metaKey && event.code === "KeyS";
}

/** `Ctrl+Shift+Alt+F` exits fullscreen mode locally even while fullscreen captures all other keys. */
function isFullscreenExitShortcut(
  event: Pick<RdDomKeyEvent, "ctrlKey" | "shiftKey" | "altKey" | "metaKey" | "code">,
): boolean {
  return event.ctrlKey && event.shiftKey && event.altKey && !event.metaKey && event.code === "KeyF";
}

const NON_TEXT_SPECIAL_CODE_RE =
  /^(F([1-9]|1[0-9]|2[0-4])|Insert|PrintScreen|ScrollLock|Pause|ContextMenu|CapsLock|NumLock|Shift(Left|Right)|Control(Left|Right)|Alt(Left|Right)|Meta(Left|Right)|OS(Left|Right)|Lang[1-5]|Convert|NonConvert|KanaMode|(Audio)?Volume(Up|Down|Mute))$/;

function fallbackDomCodeFromKey(key: string): string {
  switch (key) {
    case "HangulMode":
      return "Lang1";
    case "HanjaMode":
      return "Lang2";
    case "KanjiMode":
    case "KanaMode":
      return "KanaMode";
    case "Convert":
    case "NonConvert":
    case "PrintScreen":
    case "Pause":
    case "ContextMenu":
    case "Escape":
    case "Tab":
    case "CapsLock":
    case "NumLock":
    case "ScrollLock":
    case "Insert":
      return key;
    case "AudioVolumeUp":
      return "VolumeUp";
    case "AudioVolumeDown":
      return "VolumeDown";
    case "AudioVolumeMute":
      return "VolumeMute";
    default:
      return /^F([1-9]|1[0-9]|2[0-4])$/.test(key) ? key : "";
  }
}

function isEditableElementOutsidePane(element: Element | null, imeProxy: HTMLTextAreaElement | null): boolean {
  if (!element || element === imeProxy) return false;
  const tag = element.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
  if ((element as HTMLElement).isContentEditable) return true;
  return element.closest?.("[role='dialog'], [role='alertdialog'], [role='menu'], [aria-modal='true'], [data-shortcut-recorder]") !== null;
}

let crcTable: Uint32Array | null = null;

function crc32(bytes: Uint8Array, start: number, end: number): number {
  if (!crcTable) {
    crcTable = new Uint32Array(256);
    for (let n = 0; n < 256; n += 1) {
      let c = n;
      for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      crcTable[n] = c >>> 0;
    }
  }
  let crc = 0xffffffff;
  for (let index = start; index < end; index += 1) crc = crcTable[(crc ^ bytes[index]) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

/** Maximum cursor shapes retained in the frontend LRU cache (synced with `RdCursorEncoder`). */
export const CURSOR_SHAPE_LRU_CAPACITY = 64;

const ADLER32_MOD = 65521;
/** Largest byte count before a 32-bit Adler-32 accumulator can overflow (standard zlib NMAX). */
const ADLER32_NMAX = 5552;

/**
 * Encodes straight RGBA pixels as a PNG using stored (uncompressed) deflate blocks. Cursor images
 * are a few KiB, so skipping compression keeps this synchronous, canvas-free and dependency-free.
 */
export function encodeRgbaPng(width: number, height: number, rgba: Uint8Array) {
  const rowBytes = width * 4 + 1;
  const raw = new Uint8Array(rowBytes * height);
  for (let row = 0; row < height; row += 1) {
    raw[row * rowBytes] = 0;
    raw.set(rgba.subarray(row * width * 4, (row + 1) * width * 4), row * rowBytes + 1);
  }
  const blockCount = Math.max(1, Math.ceil(raw.length / 0xffff));
  const zlib = new Uint8Array(2 + blockCount * 5 + raw.length + 4);
  zlib[0] = 0x78;
  zlib[1] = 0x01;
  let offset = 2;
  for (let block = 0; block < blockCount; block += 1) {
    const chunk = raw.subarray(block * 0xffff, Math.min(raw.length, (block + 1) * 0xffff));
    zlib[offset] = block === blockCount - 1 ? 1 : 0;
    zlib[offset + 1] = chunk.length & 0xff;
    zlib[offset + 2] = chunk.length >>> 8;
    zlib[offset + 3] = ~chunk.length & 0xff;
    zlib[offset + 4] = (~chunk.length >>> 8) & 0xff;
    zlib.set(chunk, offset + 5);
    offset += 5 + chunk.length;
  }
  let a = 1;
  let b = 0;
  let index = 0;
  const rawLen = raw.length;
  while (index < rawLen) {
    const chunkEnd = Math.min(index + ADLER32_NMAX, rawLen);
    for (; index < chunkEnd; index += 1) {
      a += raw[index];
      b += a;
    }
    a %= ADLER32_MOD;
    b %= ADLER32_MOD;
  }
  new DataView(zlib.buffer).setUint32(offset, ((b << 16) | a) >>> 0);

  const chunks: Array<[string, Uint8Array]> = [];
  const header = new Uint8Array(13);
  const headerView = new DataView(header.buffer);
  headerView.setUint32(0, width);
  headerView.setUint32(4, height);
  header.set([8, 6, 0, 0, 0], 8);
  chunks.push(["IHDR", header], ["IDAT", zlib], ["IEND", new Uint8Array(0)]);

  const total = 8 + chunks.reduce((sum, [, data]) => sum + 12 + data.length, 0);
  const png = new Uint8Array(total);
  const view = new DataView(png.buffer);
  png.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 0);
  let cursor = 8;
  for (const [type, data] of chunks) {
    view.setUint32(cursor, data.length);
    for (let index = 0; index < 4; index += 1) png[cursor + 4 + index] = type.charCodeAt(index);
    png.set(data, cursor + 8);
    view.setUint32(cursor + 8 + data.length, crc32(png, cursor + 4, cursor + 8 + data.length));
    cursor += 12 + data.length;
  }
  return png;
}

/**
 * Turns a cursor frame's RGBA shape into an object URL, or null when the payload is malformed or
 * the runtime cannot mint object URLs (the pane then keeps the browser's default cursor).
 */
function cursorShapeUrl(message: RdCursorFrame): string | null {
  const { rgbaBase64, width, height } = message;
  if (!rgbaBase64 || !width || !height) return null;
  if (width > MAX_CURSOR_EDGE_PX || height > MAX_CURSOR_EDGE_PX) return null;
  if (typeof URL === "undefined" || typeof URL.createObjectURL !== "function" || typeof Blob === "undefined") return null;
  let binary: string;
  try {
    binary = atob(rgbaBase64);
  } catch {
    return null;
  }
  if (binary.length !== width * height * 4) return null;
  const rgba = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) rgba[index] = binary.charCodeAt(index);
  return URL.createObjectURL(new Blob([encodeRgbaPng(width, height, rgba)], { type: "image/png" }));
}

function currentWindowLabel(): string | null {
  if (typeof window === "undefined") return null;
  const internals = (window as { __TAURI_INTERNALS__?: { metadata?: { currentWindow?: { label?: unknown } } } })
    .__TAURI_INTERNALS__;
  const label = internals?.metadata?.currentWindow?.label;
  return typeof label === "string" ? label : null;
}

type CursorShape = { shapeId: number | null; url: string | null; css: string | undefined };

/**
 * Viewer of one paired host's desktop. The session itself belongs to `remoteDesktopStore`, so
 * mounting, hiding or unmounting this pane only attaches or detaches the presenter: the connection
 * survives worktree and tab switches, and only the explicit Disconnect button tears it down.
 *
 * The host prefers a native wgpu surface (`cmd_rd_surface_attach` answers `backend: "wgpu"`), which
 * draws beneath the transparent macOS WebView; when that is unavailable the pane falls back to JPEG
 * frames from the session channel drawn on a canvas scaled aspect-fit through a single rAF pump.
 * Either way pointer/keyboard input is mapped to normalized frame coordinates, or sent as relative
 * motion while Pointer Lock holds the mouse. A modal dialog suspends all input; on Windows/Linux it
 * also hides the native child surface, which would otherwise paint over the dialog.
 */
export function RemoteDesktopPane({
  hostId,
  label,
  visible,
  occluded = false,
  autoFocus = false,
}: RemoteDesktopPaneProps) {
  const session = useRemoteDesktopSession(hostId);
  const inputCaptureOwnerIdRef = useRef<symbol | null>(null);
  if (!inputCaptureOwnerIdRef.current) inputCaptureOwnerIdRef.current = Symbol("rd-pane");
  const rootRef = useRef<HTMLDivElement | null>(null);
  const toolbarRef = useRef<HTMLDivElement | null>(null);
  const controlsRef = useRef<HTMLDivElement | null>(null);
  const controlsDragRef = useRef<{
    pointerId: number;
    startX: number;
    startY: number;
    originLeft: number;
    originTop: number;
    position: RdToolbarPosition | null;
  } | null>(null);
  const suppressControlsClickRef = useRef(false);
  const containerRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const canvasRectRef = useRef<DOMRect | null>(null);
  const viewportRectRef = useRef<DOMRect | null>(null);
  const pendingEdgePanRef = useRef<{ dx: number; dy: number }>({ dx: 0, dy: 0 });
  const edgePanRafRef = useRef<number | null>(null);
  const imeProxyRef = useRef<HTMLTextAreaElement | null>(null);
  const imeComposingRef = useRef(false);
  const imeClearRafRef = useRef<number | null>(null);
  const lastComposedTextRef = useRef<{ text: string; rawValue: string } | null>(null);
  const compositionTailCharRef = useRef<string | null>(null);
  const compositionTailArmedAtRef = useRef(0);
  const suppressedTailCodeRef = useRef<string | null>(null);
  const lastPointerClientRef = useRef<{ x: number; y: number } | null>(null);
  const windowFullscreenOwnedRef = useRef(false);
  const isFullscreenRef = useRef(false);
  const nativeFullscreenRef = useRef(false);
  const fullscreenSeqRef = useRef(0);
  const fullscreenCapturingRef = useRef(false);
  const previousOpenMenuRef = useRef<OpenMenu>(null);
  const hoverExpandBlockedRef = useRef(false);
  const pointerInsideControlsRef = useRef(false);
  const sessionIdRef = useRef<string | null>(null);
  const audioRef = useRef<RdAudioPlayer | null>(null);
  const frameSizeRef = useRef<{ width: number; height: number } | null>(null);
  const pendingFrameRef = useRef<RdVideoFrame | null>(null);
  const decodingRef = useRef(false);
  const rafIdRef = useRef<number | null>(null);
  const pressedKeysRef = useRef(new Set<string>());
  // The host refusal already shown, so each new refusal surfaces exactly once.
  const displayModeErrorRef = useRef<string | null>(null);
  // Remote buttons this pane has pressed, as a `MouseEvent.buttons` mask.
  const pressedButtonsRef = useRef(0);
  const capturedPointersRef = useRef(new Set<number>());
  const visibleRef = useRef(visible);
  const presentBackendRef = useRef<RdPresentBackend>("canvas2d");
  const surfaceVisibleRef = useRef(visible && !occluded);
  const reportedViewportRef = useRef("");
  const optionsTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const scheduleFrameDrawRef = useRef<() => void>(() => undefined);
  const cursorShapeCacheRef = useRef<Map<number, CursorShape>>(new Map());
  const pushedPreferencesRef = useRef<string | null>(null);
  const noticeTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const rdSessionId = session?.rdSessionId ?? null;
  // Derived above the session-id effect so that effect can read them without a temporal dead zone.
  const status = session?.status ?? "connecting";
  const wireState = session?.wireState ?? (status === "connected" ? "connected" : null);

  const [initialPreferences] = useState(readRdPreferences);
  const [initialInputPrefs] = useState(readRdInputPreferences);
  const [playoutMode, setPlayoutMode] = useState<RdPlayoutMode>(initialPreferences.playoutMode);
  const [scaleMode, setScaleMode] = useState<RdScaleMode>(initialPreferences.scaleMode);
  const [audioMuted, setAudioMuted] = useState<boolean>(initialPreferences.audioMuted);
  const [audioVolume, setAudioVolume] = useState<number>(initialPreferences.audioVolume);
  const [statsOpen, setStatsOpen] = useState(initialPreferences.statsOpen);
  const [refreshHz, setRefreshHz] = useState<number | null>(null);
  const [pointerLocked, setPointerLocked] = useState(false);
  const [remoteCursor, setRemoteCursor] = useState<string | undefined>(undefined);
  const [presentBackend, setPresentBackend] = useState<RdPresentBackend>("canvas2d");
  const [nativePresented, setNativePresented] = useState(false);
  const [hasFrame, setHasFrame] = useState(false);
  const [frameSize, setFrameSize] = useState<{ width: number; height: number } | null>(null);
  const [meta, setMeta] = useState<RdSessionMeta | null>(() =>
    rdSessionId ? (lastMetaBySessionId.get(rdSessionId) ?? null) : null,
  );
  const [openMenu, setOpenMenu] = useState<OpenMenu>(null);
  const [menuPlacement, setMenuPlacement] = useState<RdToolbarMenuPlacement>({ vertical: "down", horizontal: "right" });
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [launcherVisible, setLauncherVisible] = useState(true);
  const [launcherPinned, setLauncherPinned] = useState(false);
  // Where the user dragged the session controls; `null` keeps them at the top centre.
  const [toolbarPosition, setToolbarPosition] = useState<RdToolbarPosition | null>(readRdToolbarPosition);
  const [confirmDisconnect, setConfirmDisconnect] = useState(false);
  const [cursorMode, setCursorMode] = useState<"local" | "remote" | "hidden">("remote");
  const [scrollSensitivity, setScrollSensitivity] = useState(1);
  const [clipboardEnabled, setClipboardEnabled] = useState(true);
  const [audioDevices, setAudioDevices] = useState<RdAudioDeviceInfo[]>([]);
  const [selectedAudioDevice, setSelectedAudioDevice] = useState("");
  const [renderError, setRenderError] = useState<PlainError | null>(null);
  const [autoReconnecting, setAutoReconnecting] = useState(false);
  const hadEstablishedRef = useRef(false);
  const userDisconnectedRef = useRef(false);
  const autoRetryAttemptRef = useRef(0);
  const autoRetryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [fitMode, setFitMode] = useState<RdFitMode>("fit");
  // Read when a new session id resolves: a reconnect keeps the chosen view mode, so the
  // new viewer session must be told how to present it (it starts as aspect-fit).
  const fitModeRef = useRef(fitMode);
  fitModeRef.current = fitMode;
  const [qualityPreset, setQualityPreset] = useState<RdQualityPresetId>(() => loadRdHostQuality(hostId) ?? "balanced");
  const [captureShortcuts, setCaptureShortcuts] = useState(true);
  const [remapCmdToCtrl, setRemapCmdToCtrl] = useState<boolean>(initialInputPrefs.remapCmdToCtrl);
  const [imeMode, setImeMode] = useState<RdImeMode>(initialInputPrefs.imeMode);
  const [inputFocused, setInputFocused] = useState(false);
  const [preeditText, setPreeditText] = useState("");
  const [isFullscreen, setIsFullscreen] = useState(false);
  const [nativeFullscreen, setNativeFullscreen] = useState(false);
  const [remoteClipboard, setRemoteClipboard] = useState<string | null>(null);
  const [remoteClipboardImage, setRemoteClipboardImage] = useState<RemoteClipboardImageState | null>(null);
  const [hasUnreadClipboard, setHasUnreadClipboard] = useState(false);
  const [clipboardDraft, setClipboardDraft] = useState("");
  const [imeDraft, setImeDraft] = useState("");
  const [downloadPathDraft, setDownloadPathDraft] = useState("");
  const [transferBusy, setTransferBusy] = useState(false);
  const [fileTransfers, setFileTransfers] = useState<RdFileTransferRecord[]>([]);
  const [fileDragActive, setFileDragActive] = useState(false);
  const [notice, setNotice] = useState<ToolbarNotice | null>(null);
  const connectOptionsRef = useRef({ playoutMode, scaleMode, audioMuted, audioVolume });
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const remoteImageUrlRef = useRef<string | null>(null);
  const dragDepthRef = useRef(0);
  const activeTouchesRef = useRef<Map<number, { x: number; y: number }>>(new Map());
  const twoFingerTouchRef = useRef(false);

  useEffect(() => () => {
    if (remoteImageUrlRef.current) {
      URL.revokeObjectURL(remoteImageUrlRef.current);
      remoteImageUrlRef.current = null;
    }
  }, []);

  const showNotice = useCallback((tone: ToolbarNotice["tone"], text: string) => {
    if (noticeTimerRef.current) clearTimeout(noticeTimerRef.current);
    setNotice({ tone, text });
    noticeTimerRef.current = setTimeout(() => {
      setNotice(null);
      noticeTimerRef.current = null;
    }, 3500);
  }, []);
  const showMicError = useCallback(
    (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't update the microphone.", "마이크 설정을 변경하지 못했습니다."))),
    [showNotice],
  );

  const clearAutoRetryTimer = useCallback(() => {
    if (autoRetryTimerRef.current !== null) {
      clearTimeout(autoRetryTimerRef.current);
      autoRetryTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    clearAutoRetryTimer();
    hadEstablishedRef.current = false;
    userDisconnectedRef.current = false;
    autoRetryAttemptRef.current = 0;
    setAutoReconnecting(false);
  }, [hostId, clearAutoRetryTimer]);

  useEffect(() => () => clearAutoRetryTimer(), [clearAutoRetryTimer]);

  useEffect(() => {
    if (status === "connected") {
      clearAutoRetryTimer();
      hadEstablishedRef.current = true;
      userDisconnectedRef.current = false;
      autoRetryAttemptRef.current = 0;
      setAutoReconnecting(false);
      return;
    }

    if (status === "idle" && !wireState) {
      clearAutoRetryTimer();
      hadEstablishedRef.current = false;
      autoRetryAttemptRef.current = 0;
      setAutoReconnecting(false);
      return;
    }

    if (wireState === "reconnecting") {
      clearAutoRetryTimer();
      return;
    }

    if (userDisconnectedRef.current || !hadEstablishedRef.current) {
      clearAutoRetryTimer();
      setAutoReconnecting(false);
      return;
    }

    if (status === "error" && isNonRetryableRdError(session?.error?.code)) {
      clearAutoRetryTimer();
      hadEstablishedRef.current = false;
      autoRetryAttemptRef.current = 0;
      setAutoReconnecting(false);
      return;
    }

    if (wireState === "ended" || status === "error") {
      setAutoReconnecting(true);
      if (autoRetryTimerRef.current === null) {
        const delay = Math.min(AUTO_RETRY_MAX_MS, AUTO_RETRY_INITIAL_MS * 2 ** Math.min(autoRetryAttemptRef.current, 6));
        autoRetryAttemptRef.current += 1;
        autoRetryTimerRef.current = setTimeout(() => {
          autoRetryTimerRef.current = null;
          if (userDisconnectedRef.current || !hadEstablishedRef.current) return;
          void remoteDesktopStore.connect(hostId, label);
        }, delay);
      }
    }
  }, [status, wireState, session?.error?.code, hostId, label, clearAutoRetryTimer]);

  useEffect(() => () => {
    if (noticeTimerRef.current) clearTimeout(noticeTimerRef.current);
  }, []);

  const visibilityState = useNativeTerminalVisibilityState();
  const isMac = isMacShortcutPlatform();
  /** False while the tab is hidden, a drop covers the pane, or a modal owns input. */
  const paneInteractive = visible && !occluded && visibilityState.interactive && !openMenu;
  // Claiming document keystrokes is about which surface the user is typing into, not about
  // whether this pane is painted. A visible desktop whose canvas lost focus must leave the
  // keys to the terminal that actually has them, or Cmd+V and plain typing go to the host.
  const [domFocusInsidePane, setDomFocusInsidePane] = useState(true);
  useEffect(() => {
    const onFocusChange = (event: FocusEvent) => {
      const root = rootRef.current;
      const next = event.type === "focusin"
        ? (event.target instanceof Node ? event.target : null)
        : (event.relatedTarget instanceof Node ? event.relatedTarget : null);
      // Losing focus to nothing (body, an alt-tab) keeps the pane's claim: those keys come back
      // here. Only a real focus target outside this pane takes the keys away.
      setDomFocusInsidePane(next === null ? true : root?.contains(next) === true);
    };
    document.addEventListener("focusin", onFocusChange, true);
    document.addEventListener("focusout", onFocusChange, true);
    return () => {
      document.removeEventListener("focusin", onFocusChange, true);
      document.removeEventListener("focusout", onFocusChange, true);
    };
  }, []);
  /**
   * Menus and toolbars live inside the pane, so an open menu never releases the keys; a modal
   * does, and its own focus lands outside this subtree anyway.
   */
  const inputOwner =
    visible && !occluded && status === "connected" && visibilityState.interactive && domFocusInsidePane;
  const isConnected = status === "connected";
  // A presented native surface already shows the desktop, so the pane must not cover it with a
  // "Connected" placeholder that only exists because no JPEG frame was ever decoded.
  const showOverlay = !isConnected || (!hasFrame && !nativePresented);
  /**
   * macOS keeps the native view beneath the transparent WKWebView, so a modal paints over it and
   * the surface may stay up. Elsewhere the child window sits above the WebView and must hide.
   */
  const surfaceVisible = visible && !occluded && (isMac || (isConnected && visibilityState.visible && !openMenu && !(presentBackend === "wgpu" && detailsOpen)));
  /** Keep session controls in flex flow above the viewport when a non-macOS child surface paints on top. */
  const dockControlsInFlow = !isMac && presentBackend === "wgpu" && isConnected && !showOverlay;

  useEffect(() => {
    connectOptionsRef.current = { playoutMode, scaleMode, audioMuted, audioVolume };
  }, [playoutMode, scaleMode, audioMuted, audioVolume]);

  // A channel message arrives outside React's render cycle, so the frame pump and the surface
  // plumbing read the pane's current session, backend and visibility from refs instead of a
  // stale effect closure.
  useEffect(() => {
    sessionIdRef.current = rdSessionId;
    visibleRef.current = visible;
    surfaceVisibleRef.current = surfaceVisible;
    presentBackendRef.current = presentBackend;
    isFullscreenRef.current = isFullscreen;
    nativeFullscreenRef.current = nativeFullscreen;
  }, [rdSessionId, visible, surfaceVisible, presentBackend, isFullscreen, nativeFullscreen]);

  useEffect(() => {
    const audio = new RdAudioPlayer();
    audioRef.current = audio;
    return () => {
      audio.close();
      if (audioRef.current === audio) audioRef.current = null;
    };
  }, [hostId]);

  // A different host is a different desktop, so the previous host's frozen frame must go.
  useEffect(() => {
    setHasFrame(false);
  }, [hostId]);

  useEffect(() => {
    if (rdSessionId) {
      const cached = lastMetaBySessionId.get(rdSessionId);
      if (cached) {
        setMeta(cached);
        setAudioMuted(cached.audioMuted);
        audioRef.current?.setMuted(cached.audioMuted);
      }
      return;
    }
    // The painted frame is deliberately left alone: a null session id also covers a reconnect in
    // flight and a reconnect that failed, and in both cases the frozen frame is still on screen.
    setMeta(null);
    setAudioMuted(initialPreferences.audioMuted);
  }, [rdSessionId, initialPreferences.audioMuted]);

  /**
   * Drops the frozen frame only on an explicit disconnect: `idle` with nothing left on the wire.
   * Clearing it during a reconnect would flip the overlay's scrim off and downgrade the error text
   * from the high-contrast palette to the plain one, over a frame that is still painted.
   */
  useEffect(() => {
    if (rdSessionId) return;
    if (status === "idle" && !wireState) {
      setHasFrame(false);
    }
  }, [rdSessionId, status, wireState]);

  // Attach to the host's session. Reusing an existing connected session is what keeps the
  // connection alive across mounts; nothing here may disconnect.
  useEffect(() => {
    if (!remoteDesktopStore.getSession(hostId)) void remoteDesktopStore.connect(hostId, label);
  }, [hostId, label]);

  /**
   * Pane geometry in logical pixels. The native surface is placed from this rect, so it is
   * measured from the viewport container rather than from the (aspect-fit) canvas bitmap.
   */
  const measureBounds = useCallback((): RdLogicalBounds => {
    const rect = containerRef.current?.getBoundingClientRect();
    const scaleFactor =
      typeof window !== "undefined" && typeof window.devicePixelRatio === "number" && window.devicePixelRatio > 0
        ? window.devicePixelRatio
        : 1;
    return {
      x: rect?.left ?? 0,
      y: rect?.top ?? 0,
      width: rect?.width ?? 0,
      height: rect?.height ?? 0,
      scaleFactor,
    };
  }, []);

  /**
   * Preferences chosen before the session existed (or restored from storage) must reach the host
   * as soon as the session id resolves: the toolbar only re-sends on an explicit user change.
   */
  useEffect(() => {
    if (!rdSessionId || pushedPreferencesRef.current === rdSessionId) return;
    pushedPreferencesRef.current = rdSessionId;
    const preferences = connectOptionsRef.current;
    const bounds = measureBounds();
    const viewport =
      bounds.width > 0 && bounds.height > 0
        ? {
          viewportWidth: Math.max(1, Math.round(bounds.width * bounds.scaleFactor)),
          viewportHeight: Math.max(1, Math.round(bounds.height * bounds.scaleFactor)),
        }
        : {};
    void rdSetOptions(rdSessionId, {
      playoutMode: preferences.playoutMode,
      scaleMode: preferences.scaleMode,
      canvasPresentation: fitModeRef.current === "actual",
      stretchPresentation: fitModeRef.current === "stretch",
      ...viewport,
    }).catch((error: unknown) => {
      console.warn("Remote desktop initial options failed", error);
    });
    void rdSetAudio(rdSessionId, preferences.audioMuted, preferences.audioVolume).catch((error: unknown) => {
      console.warn("Remote desktop initial audio settings failed", error);
    });
    // Quality is per machine: re-apply the preset this host last used to the new session.
    const savedQuality = loadRdHostQuality(hostId);
    const savedPreset = savedQuality ? RD_QUALITY_PRESETS.find((item) => item.id === savedQuality) : undefined;
    setQualityPreset(savedPreset?.id ?? "balanced");
    if (savedPreset) {
      const sid = rdSessionId;
      void rdSetStreamOptions(sid, savedPreset.options).then(
        (updated) => {
          lastMetaBySessionId.set(sid, updated);
          if (sessionIdRef.current === sid) setMeta(updated);
        },
        (error: unknown) => console.warn("Remote desktop saved quality preset failed", error),
      );
    }
  }, [rdSessionId, measureBounds, hostId]);

  /**
   * Pushes the pane's current geometry to the native surface. Bounds go out on every layout
   * change so the surface tracks the pane; the host-facing viewport options are debounced and
   * deduplicated because each one rescales the remote stream. A surface that must not paint is
   * hidden with `null` bounds and no viewport report.
   */
  const reportSurfaceGeometry = useCallback(() => {
    const activeSessionId = sessionIdRef.current;
    if (!activeSessionId || presentBackendRef.current !== "wgpu") return;
    if (!surfaceVisibleRef.current) {
      void updateSurfaceBounds(activeSessionId, null, false).catch((error: unknown) => {
        console.warn("Remote desktop surface hide failed", error);
      });
      return;
    }
    const bounds = measureBounds();
    void updateSurfaceBounds(activeSessionId, bounds, true).catch((error: unknown) => {
      console.warn("Remote desktop surface bounds update failed", error);
    });
    const viewportWidth = Math.max(1, Math.round(bounds.width * bounds.scaleFactor));
    const viewportHeight = Math.max(1, Math.round(bounds.height * bounds.scaleFactor));
    const viewportKey = `${viewportWidth}x${viewportHeight}`;
    if (viewportKey === reportedViewportRef.current) return;
    if (optionsTimerRef.current !== null) clearTimeout(optionsTimerRef.current);
    optionsTimerRef.current = setTimeout(() => {
      optionsTimerRef.current = null;
      if (sessionIdRef.current !== activeSessionId || presentBackendRef.current !== "wgpu") return;
      if (viewportKey === reportedViewportRef.current) return;
      reportedViewportRef.current = viewportKey;
      void rdSetOptions(activeSessionId, { viewportWidth, viewportHeight }).catch((error: unknown) => {
        console.warn("Remote desktop viewport options update failed", error);
      });
    }, VIEWPORT_OPTIONS_DEBOUNCE_MS);
  }, [measureBounds]);

  const cancelPendingFrame = useCallback(() => {
    if (rafIdRef.current === null) return;
    cancelAnimationFrame(rafIdRef.current);
    rafIdRef.current = null;
  }, []);

  /**
   * The single rAF pump of the Canvas 2D path: it pops whatever frame is newest at draw time,
   * so a burst of JPEG frames costs one decode and one paint instead of one per frame.
   */
  const drawPendingFrame = useCallback(() => {
    rafIdRef.current = null;
    if (!visibleRef.current) return;
    // A decode in flight re-schedules from its own completion; the newest frame still wins.
    if (decodingRef.current) return;
    const frame = pendingFrameRef.current;
    if (!frame) return;
    pendingFrameRef.current = null;
    if (typeof createImageBitmap !== "function") return;
    decodingRef.current = true;
    void createImageBitmap(uint8ArrayToBlob(frame.jpeg, "image/jpeg"))
      .then((bitmap) => {
        const canvas = canvasRef.current;
        // A hidden pane keeps the session but must not paint: the stale frame is dropped.
        if (canvas && visibleRef.current) {
          if (canvas.width !== frame.width) canvas.width = frame.width;
          if (canvas.height !== frame.height) canvas.height = frame.height;
          canvas.getContext("2d")?.drawImage(bitmap, 0, 0, frame.width, frame.height);
          const prev = frameSizeRef.current;
          frameSizeRef.current = { width: frame.width, height: frame.height };
          if (!prev || prev.width !== frame.width || prev.height !== frame.height) {
            setFrameSize({ width: frame.width, height: frame.height });
          }
          setHasFrame(true);
          setRenderError(null);
        }
        bitmap.close();
      })
      .catch((error: unknown) => {
        setRenderError(rdPlainError(error, tr("Couldn't display the video frame.", "비디오 프레임을 표시하지 못했습니다.")));
      })
      .finally(() => {
        decodingRef.current = false;
        if (pendingFrameRef.current) scheduleFrameDrawRef.current();
      });
  }, []);

  const scheduleFrameDraw = useCallback(() => {
    if (rafIdRef.current !== null) return;
    if (!visibleRef.current) return;
    rafIdRef.current = requestAnimationFrame(() => drawPendingFrame());
  }, [drawPendingFrame]);

  // The decode completion path cannot reference `scheduleFrameDraw` directly without a cycle,
  // so it reads the current pump through this ref. Assigned before the frame subscription runs
  // so a frame that lands on the first tick still schedules.
  useEffect(() => {
    scheduleFrameDrawRef.current = scheduleFrameDraw;
  }, [scheduleFrameDraw]);

  /** Drops all cached remote cursor images; every object URL is revoked so nothing leaks. */
  const resetCursorShape = useCallback(() => {
    const cache = cursorShapeCacheRef.current;
    if (typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
      for (const entry of cache.values()) {
        if (entry.url) URL.revokeObjectURL(entry.url);
      }
    }
    cache.clear();
  }, []);

  /**
   * Applies one cursor frame using a bounded 64-entry LRU cache keyed by `shapeId`.
   * Repeated shapes (e.g. alternating arrow ↔ I-beam) reuse their cached object URL without
   * re-encoding PNGs or churning object URLs; evicted entries revoke their object URL cleanly.
   */
  const applyCursorFrame = useCallback((message: RdCursorFrame) => {
    const cache = cursorShapeCacheRef.current;
    if (message.shapeId === null) {
      setRemoteCursor(message.visible ? undefined : "none");
      return;
    }
    if (message.rgbaBase64 === null) {
      const cached = cache.get(message.shapeId);
      if (cached) {
        // Promote hit to MRU (Map iteration order is insertion order).
        cache.delete(message.shapeId);
        cache.set(message.shapeId, cached);
        setRemoteCursor(message.visible ? cached.css : "none");
        return;
      }
      setRemoteCursor(message.visible ? undefined : "none");
      return;
    }
    const existing = cache.get(message.shapeId);
    if (existing) {
      if (existing.url && typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
        URL.revokeObjectURL(existing.url);
      }
      cache.delete(message.shapeId);
    }
    const url = cursorShapeUrl(message);
    if (url !== null) {
      while (cache.size >= CURSOR_SHAPE_LRU_CAPACITY) {
        const oldestKey = cache.keys().next().value;
        if (oldestKey === undefined) break;
        const oldest = cache.get(oldestKey);
        if (oldest?.url && typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
          URL.revokeObjectURL(oldest.url);
        }
        cache.delete(oldestKey);
      }
      const width = message.width ?? 1;
      const height = message.height ?? 1;
      const hotspotX = Math.min(width - 1, Math.max(0, Math.round(message.hotspotX ?? 0)));
      const hotspotY = Math.min(height - 1, Math.max(0, Math.round(message.hotspotY ?? 0)));
      const entry: CursorShape = {
        shapeId: message.shapeId,
        url,
        css: `url("${url}") ${hotspotX} ${hotspotY}, auto`,
      };
      cache.set(message.shapeId, entry);
      setRemoteCursor(message.visible ? entry.css : "none");
      return;
    }
    setRemoteCursor(message.visible ? undefined : "none");
  }, []);

  useEffect(() => {
    resetCursorShape();
    return resetCursorShape;
  }, [rdSessionId, resetCursorShape]);

  // Every frame of the session fans out here: status lives in the store snapshot, everything the
  // presenter needs (video, meta, audio, clipboard, cursor, native presentation) lands here.
  useEffect(() => remoteDesktopStore.subscribeFrames(hostId, (message: RdFrameMessage) => {
    if (message.kind === "status") return;
    if (message.kind === "meta") {
      const sid = sessionIdRef.current;
      if (sid) lastMetaBySessionId.set(sid, message.meta);
      // The periodic refresh usually repeats what is on screen; keep the old object then.
      setMeta((prev) => (rdMetaRendersSame(prev, message.meta) ? prev : message.meta));
      const refusal = message.meta.displayModeError;
      if (refusal !== displayModeErrorRef.current) {
        displayModeErrorRef.current = refusal;
        if (refusal) {
          showNotice("error", tr("Couldn't change the host resolution.", "원격 해상도를 변경하지 못했습니다."));
        }
      }
      setAudioMuted(message.meta.audioMuted);
      audioRef.current?.setMuted(message.meta.audioMuted);
      return;
    }
    if (message.kind === "audio") {
      if (visibleRef.current) audioRef.current?.push(message);
      return;
    }
    if (message.kind === "clipboard") {
      setRemoteClipboard(message.text);
      setHasUnreadClipboard(true);
      return;
    }
    if (message.kind === "clipboardImage") {
      const copy = new Uint8Array(message.png.byteLength);
      copy.set(message.png);
      const blob = new Blob([copy], { type: "image/png" });
      const nextUrl = typeof URL.createObjectURL === "function" ? URL.createObjectURL(blob) : "";
      if (remoteImageUrlRef.current && typeof URL.revokeObjectURL === "function") {
        URL.revokeObjectURL(remoteImageUrlRef.current);
      }
      remoteImageUrlRef.current = nextUrl || null;
      setRemoteClipboardImage({
        url: nextUrl,
        base64: bytesToBase64(copy),
        bytes: copy.byteLength,
      });
      setHasUnreadClipboard(true);
      return;
    }
    if (message.kind === "nativePresented") {
      // B2: every presentation message carries the geometry the surface is showing, so a live
      // rescale, reconnect or reattach refreshes the input mapping instead of freezing it on
      // the first frame's aspect ratio.
      frameSizeRef.current = { width: message.width, height: message.height };
      setNativePresented(true);
      return;
    }
    if (message.kind === "cursor") {
      applyCursorFrame(message);
      return;
    }
    if (message.kind === "notice") {
      showNotice(message.level, message.message);
      return;
    }
    if (!visibleRef.current) return;
    // Only the newest frame is kept; the rAF pump draws it at most once per display frame.
    pendingFrameRef.current = message;
    scheduleFrameDrawRef.current();
  }), [hostId, applyCursorFrame, showNotice]);

  // The native surface is attached for exactly as long as the session is presented here: detaching
  // releases the child window while the session that owns it is still alive.
  useEffect(() => {
    if (!rdSessionId) return;
    let cancelled = false;
    setPresentBackend("canvas2d");
    presentBackendRef.current = "canvas2d";
    setNativePresented(false);
    frameSizeRef.current = null;
    reportedViewportRef.current = "";
    void rdSurfaceAttach(rdSessionId, measureBounds()).then(
      (surface: RdSurfaceAttachResponse | undefined) => {
        if (cancelled) return;
        // A declined native surface is not a failure: Canvas 2D is the documented fallback,
        // so it switches over silently and never raises a banner.
        presentBackendRef.current = surface?.backend === "wgpu" ? "wgpu" : "canvas2d";
        setPresentBackend(presentBackendRef.current);
      },
      (error: unknown) => {
        if (cancelled) return;
        console.warn("Remote desktop native surface unavailable, using Canvas 2D", error);
        presentBackendRef.current = "canvas2d";
        setPresentBackend("canvas2d");
      },
    );
    return () => {
      cancelled = true;
      if (optionsTimerRef.current !== null) {
        clearTimeout(optionsTimerRef.current);
        optionsTimerRef.current = null;
      }
      reportedViewportRef.current = "";
      presentBackendRef.current = "canvas2d";
      void rdSurfaceDetach(rdSessionId).catch((error: unknown) => {
        console.warn("Remote desktop surface detach failed", error);
      });
    };
  }, [rdSessionId, measureBounds]);

  // Unmounting drops the presenter state the next mount must rebuild from scratch.
  useEffect(() => () => {
    cancelPendingFrame();
    pendingFrameRef.current = null;
    resetCursorShape();
  }, [cancelPendingFrame, resetCursorShape]);

  // The refresh badge follows the monitor this window is on, including live mode switches.
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void rdDisplayRefresh().then(
      (info) => {
        if (!cancelled && info && Number.isFinite(info.refreshHz)) setRefreshHz(info.refreshHz);
      },
      () => undefined,
    );
    const windowLabel = currentWindowLabel();
    void onRdDisplayRefreshChanged((change) => {
      if (cancelled) return;
      if (windowLabel !== null && change.windowLabel !== windowLabel) return;
      setRefreshHz(change.refreshHz);
    }).then(
      (stop) => {
        if (typeof stop !== "function") return;
        if (cancelled) stop();
        else unlisten = stop;
      },
      () => undefined,
    );
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  // Zero idle rAF burn: nothing may stay armed while frames are not being drawn.
  useEffect(() => {
    if (visible) return;
    cancelPendingFrame();
    if (presentBackend === "wgpu") pendingFrameRef.current = null;
  }, [presentBackend, visible, cancelPendingFrame]);

  // Visibility is a surface contract, not only an input gate: a hidden tab, a drop over the pane
  // or (off macOS) a modal must hide the native surface immediately, before any resize arrives.
  useEffect(() => {
    reportSurfaceGeometry();
  }, [surfaceVisible, presentBackend, dockControlsInFlow, reportSurfaceGeometry]);

  // A menu or dialog over the video window hides it (off macOS) and shows the canvas instead, whose
  // picture dates from before the window took over: drop it and ask for the current one.
  const canvasStandsIn =
    !isMac && presentBackend === "wgpu" && isConnected && visible && !surfaceVisible;
  useEffect(() => {
    if (!rdSessionId || !canvasStandsIn) return;
    const present = (canvasPresentation: boolean) => {
      void rdSetOptions(rdSessionId, { canvasPresentation }).catch((error: unknown) => {
        console.warn("Remote desktop canvas presentation update failed", error);
      });
    };
    const canvas = canvasRef.current;
    if (canvas && fitModeRef.current !== "actual") {
      canvas.getContext("2d")?.clearRect(0, 0, canvas.width, canvas.height);
    }
    present(true);
    return () => present(fitModeRef.current === "actual");
  }, [rdSessionId, canvasStandsIn]);

  // The native surface tracks layout through ResizeObserver and monitor-DPR changes through
  // `resize` (ResizeObserver does not fire when only the pixel density changes).
  useEffect(() => {
    if (!rdSessionId || presentBackend !== "wgpu") return;
    const container = containerRef.current;
    let observer: ResizeObserver | null = null;
    if (container && typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(() => reportSurfaceGeometry());
      observer.observe(container);
    }
    window.addEventListener("resize", reportSurfaceGeometry);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", reportSurfaceGeometry);
    };
  }, [rdSessionId, presentBackend, reportSurfaceGeometry]);

  useEffect(() => {
    if (!openMenu) return;
    const onPointerDown = (event: globalThis.PointerEvent) => {
      if (toolbarRef.current && event.target instanceof Node && !toolbarRef.current.contains(event.target)) {
        setOpenMenu(null);
      }
    };
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") setOpenMenu(null);
    };
    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("keydown", onKeyDown, true);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKeyDown, true);
    };
  }, [openMenu]);

  const isInputTargetFocused = useCallback(() => {
    const active = document.activeElement;
    return active !== null && (active === canvasRef.current || active === imeProxyRef.current);
  }, []);

  const focusRemoteInput = useCallback(() => {
    (imeProxyRef.current ?? canvasRef.current)?.focus({ preventScroll: true });
  }, []);

  const enterDomOrCssFullscreen = useCallback((seq: number) => {
    const root = rootRef.current;
    if (root && typeof root.requestFullscreen === "function") {
      void root.requestFullscreen().then(
        () => {
          if (fullscreenSeqRef.current !== seq) {
            if (document.fullscreenElement === root && typeof document.exitFullscreen === "function") {
              void document.exitFullscreen().catch(() => undefined);
            }
            return;
          }
          nativeFullscreenRef.current = true;
          isFullscreenRef.current = true;
          setNativeFullscreen(true);
          setIsFullscreen(true);
        },
        () => {
          if (fullscreenSeqRef.current !== seq) return;
          nativeFullscreenRef.current = false;
          isFullscreenRef.current = true;
          setNativeFullscreen(false);
          setIsFullscreen(true);
        },
      );
      return;
    }
    nativeFullscreenRef.current = false;
    isFullscreenRef.current = true;
    setNativeFullscreen(false);
    setIsFullscreen(true);
  }, []);

  const enterFullscreen = useCallback(() => {
    setOpenMenu(null);
    if (isFullscreenRef.current) return;
    const seq = fullscreenSeqRef.current + 1;
    fullscreenSeqRef.current = seq;
    if (typeof isTauri === "function" && isTauri()) {
      // Expand inside the window immediately; fall back to DOM/CSS fullscreen if the window API rejects.
      nativeFullscreenRef.current = false;
      isFullscreenRef.current = true;
      setNativeFullscreen(false);
      setIsFullscreen(true);
      void import("@tauri-apps/api/window")
        .then(async ({ getCurrentWindow }) => {
          if (fullscreenSeqRef.current !== seq) return;
          const win = getCurrentWindow();
          const already = await win.isFullscreen();
          if (fullscreenSeqRef.current !== seq) return;
          if (!already) {
            await win.setFullscreen(true);
            if (fullscreenSeqRef.current !== seq) {
              // If a newer enterFullscreen call already wants fullscreen, hand ownership over
              // instead of tearing down OS fullscreen underneath it.
              if (isFullscreenRef.current) {
                windowFullscreenOwnedRef.current = true;
              } else {
                await win.setFullscreen(false).catch(() => undefined);
              }
              return;
            }
            windowFullscreenOwnedRef.current = true;
          }
        })
        .catch(() => {
          if (fullscreenSeqRef.current !== seq) return;
          enterDomOrCssFullscreen(seq);
        });
      return;
    }
    enterDomOrCssFullscreen(seq);
  }, [enterDomOrCssFullscreen]);

  const exitFullscreen = useCallback(() => {
    setOpenMenu(null);
    fullscreenSeqRef.current += 1;
    isFullscreenRef.current = false;
    if (windowFullscreenOwnedRef.current) {
      windowFullscreenOwnedRef.current = false;
      nativeFullscreenRef.current = false;
      setNativeFullscreen(false);
      setIsFullscreen(false);
      if (typeof isTauri === "function" && isTauri()) {
        void import("@tauri-apps/api/window")
          .then(({ getCurrentWindow }) => getCurrentWindow().setFullscreen(false))
          .catch(() => undefined);
      }
      return;
    }
    if (nativeFullscreenRef.current && typeof document.exitFullscreen === "function") {
      void document.exitFullscreen().catch(() => {
        nativeFullscreenRef.current = false;
        setNativeFullscreen(false);
        setIsFullscreen(false);
      });
      return;
    }
    nativeFullscreenRef.current = false;
    setNativeFullscreen(false);
    setIsFullscreen(false);
  }, []);

  useEffect(() => {
    const onFsChange = () => {
      const active = document.fullscreenElement === rootRef.current;
      if (!active && !nativeFullscreenRef.current) return;
      nativeFullscreenRef.current = active;
      isFullscreenRef.current = active;
      setNativeFullscreen(active);
      setIsFullscreen(active);
    };
    document.addEventListener("fullscreenchange", onFsChange);
    return () => document.removeEventListener("fullscreenchange", onFsChange);
  }, []);

  useEffect(() => {
    if (!isFullscreen || nativeFullscreen) return;
    if (typeof isTauri !== "function" || !isTauri()) return;
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void import("@tauri-apps/api/window")
      .then(async ({ getCurrentWindow }) => {
        if (cancelled) return;
        const win = getCurrentWindow();
        if (typeof win.onResized !== "function") return;
        const dispose = await win.onResized(() => {
          if (cancelled || !windowFullscreenOwnedRef.current) return;
          void win.isFullscreen().then((active) => {
            if (cancelled || active || !windowFullscreenOwnedRef.current) return;
            windowFullscreenOwnedRef.current = false;
            isFullscreenRef.current = false;
            setIsFullscreen(false);
          }).catch(() => undefined);
        });
        if (cancelled) dispose();
        else unlisten = dispose;
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [isFullscreen, nativeFullscreen]);

  useEffect(() => {
    if (presentBackend !== "wgpu" || !rdSessionId) return;
    reportSurfaceGeometry();
    if (typeof requestAnimationFrame !== "function") return;
    const frameId = requestAnimationFrame(() => reportSurfaceGeometry());
    return () => cancelAnimationFrame(frameId);
  }, [isFullscreen, presentBackend, rdSessionId, reportSurfaceGeometry]);

  useEffect(() => {
    if (!visible && isFullscreen) exitFullscreen();
  }, [visible, isFullscreen, exitFullscreen]);

  useEffect(() => () => {
    fullscreenSeqRef.current += 1;
    isFullscreenRef.current = false;
    if (windowFullscreenOwnedRef.current) {
      windowFullscreenOwnedRef.current = false;
      if (typeof isTauri === "function" && isTauri()) {
        void import("@tauri-apps/api/window")
          .then(({ getCurrentWindow }) => getCurrentWindow().setFullscreen(false))
          .catch(() => undefined);
      }
    }
  }, []);

  useEffect(() => {
    if (visible && remoteDesktopStore.consumeFullscreenRequest(hostId)) {
      enterFullscreen();
    }
  }, [visible, hostId, enterFullscreen]);

  useEffect(() => remoteDesktopStore.subscribeFullscreenRequests((requestedHostId) => {
    if (requestedHostId === hostId && visibleRef.current && remoteDesktopStore.consumeFullscreenRequest(hostId)) {
      enterFullscreen();
    }
  }), [hostId, enterFullscreen]);

  const inputEnabled = status === "connected" && rdSessionId !== null && paneInteractive;
  // Fullscreen mode always captures all keyboard shortcuts (leaving only local escape hatches).
  const effectiveCaptureShortcuts = captureShortcuts || isFullscreen;
  const capturingKeys = inputEnabled && effectiveCaptureShortcuts && !openMenu && !confirmDisconnect;
  const fullscreenCapturing = isFullscreen && capturingKeys && !detailsOpen;
  fullscreenCapturingRef.current = fullscreenCapturing;

  // Auto-focus remote keyboard input when entering dedicated RD mode, switching RD tabs, or
  // entering fullscreen so shortcuts immediately go to the remote desktop instead of leaking.
  useEffect(() => {
    if (!inputEnabled || detailsOpen || confirmDisconnect) return;
    if (!autoFocus && !isFullscreen) return;
    const active = document.activeElement;
    if (active === imeProxyRef.current || active === canvasRef.current) return;
    if (!isFullscreen) {
      if (controlsRef.current && active && controlsRef.current.contains(active)) return;
      if (isEditableElementOutsidePane(active, imeProxyRef.current)) return;
    } else if (active?.closest?.("[role='dialog'], [aria-modal='true']")) {
      return;
    }
    focusRemoteInput();
  }, [inputEnabled, autoFocus, isFullscreen, detailsOpen, confirmDisconnect, focusRemoteInput]);

  // Return keyboard focus to the remote desktop when a toolbar menu closes.
  useEffect(() => {
    const prev = previousOpenMenuRef.current;
    previousOpenMenuRef.current = openMenu;
    if (prev !== null && openMenu === null && inputEnabled && (autoFocus || isFullscreen) && !detailsOpen && !confirmDisconnect) {
      focusRemoteInput();
    }
  }, [openMenu, inputEnabled, autoFocus, isFullscreen, detailsOpen, confirmDisconnect, focusRemoteInput]);

  // Restore remote input focus when the app window regains OS focus in dedicated or fullscreen RD.
  useEffect(() => {
    if (!inputEnabled || detailsOpen || confirmDisconnect) return;
    if (!autoFocus && !isFullscreen) return;
    const onWindowFocus = () => {
      const active = document.activeElement;
      if (active === imeProxyRef.current || active === canvasRef.current) return;
      if (controlsRef.current && active && controlsRef.current.contains(active)) return;
      if (isEditableElementOutsidePane(active, imeProxyRef.current)) return;
      focusRemoteInput();
    };
    window.addEventListener("focus", onWindowFocus);
    return () => window.removeEventListener("focus", onWindowFocus);
  }, [inputEnabled, autoFocus, isFullscreen, detailsOpen, confirmDisconnect, focusRemoteInput]);

  // Best-effort browser Keyboard Lock API in fullscreen (WebView2 / Chromium runtimes).
  useEffect(() => {
    if (!fullscreenCapturing || typeof navigator === "undefined") return;
    const kb = (navigator as Navigator & {
      keyboard?: { lock?: (keyCodes?: string[]) => Promise<void>; unlock?: () => void };
    }).keyboard;
    if (typeof kb?.lock !== "function") return;
    void Promise.resolve(kb.lock()).catch(() => undefined);
    return () => {
      try {
        kb.unlock?.();
      } catch {
        // Ignore unlock failures when the runtime has already released the keyboard lock.
      }
    };
  }, [fullscreenCapturing]);

  // Forward native menu shortcuts (e.g. macOS AppKit Cmd+W/Cmd+T/Cmd+N) to the remote host while capturing.
  useEffect(() => {
    if (!capturingKeys) return;
    return registerRemoteDesktopShortcutCapture((action) => {
      const sid = sessionIdRef.current;
      if (!sid) return false;
      if (!isInputTargetFocused()) {
        if (!fullscreenCapturingRef.current) return false;
        const active = document.activeElement;
        if (
          (controlsRef.current && active && controlsRef.current.contains(active))
          || isEditableElementOutsidePane(active, imeProxyRef.current)
        ) {
          return false;
        }
      }
      void rdSpecialKey(sid, action).catch((error: unknown) => {
        showNotice("error", rdUserErrorText(error, tr("Couldn't send the key shortcut.", "단축키를 보내지 못했습니다.")));
      });
      return true;
    });
  }, [capturingKeys, isInputTargetFocused, showNotice]);

  // Sync the native input capture gate so OS-level monitors yield app shortcuts, apply cross-OS
  // Cmd ↔ Ctrl remapping, and enable fullscreen all-keys capture while this pane owns input.
  useEffect(() => {
    const ownerId = inputCaptureOwnerIdRef.current!;
    const activeCapture = capturingKeys && (inputFocused || fullscreenCapturing) && rdSessionId !== null;
    void claimRdInputCapture(
      ownerId,
      activeCapture ? rdSessionId : null,
      activeCapture,
      remapCmdToCtrl,
      activeCapture && fullscreenCapturing,
    ).catch((error: unknown) => {
      console.warn("Remote desktop input capture sync failed", error);
    });
  }, [capturingKeys, inputFocused, fullscreenCapturing, rdSessionId, remapCmdToCtrl]);

  useEffect(() => () => {
    if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(imeClearRafRef.current);
      imeClearRafRef.current = null;
    }
    if (inputCaptureOwnerIdRef.current) {
      void releaseRdInputCapture(inputCaptureOwnerIdRef.current, false).catch(() => undefined);
    }
  }, []);

  useEffect(() => {
    if (imeMode !== "local") setPreeditText("");
  }, [imeMode]);

  useEffect(() => {
    lastPointerClientRef.current = null;
  }, [rdSessionId, fitMode]);

  const send = useCallback((event: RdInputEvent) => {
    remoteDesktopStore.sendInput(hostId, event);
  }, [hostId]);

  const sendUnicodeChunks = useCallback((text: string) => {
    for (const chunk of splitUnicodeTextChunks(text, RD_UNICODE_CHUNK_UNITS)) {
      send({ kind: "unicodeText", text: chunk });
    }
  }, [send]);

  const releasePressedKeys = useCallback(() => {
    for (const code of pressedKeysRef.current) send({ kind: "key", code, down: false });
    pressedKeysRef.current.clear();
    for (const button of [0, 1, 2] as const) {
      if (pressedButtonsRef.current & rdButtonMask(button)) send({ kind: "mouseButton", button, down: false });
    }
    pressedButtonsRef.current = 0;
  }, [send]);

  /** Sends a button transition the host has not seen yet; repeats are dropped. */
  const sendButton = useCallback((button: 0 | 1 | 2, down: boolean) => {
    const mask = rdButtonMask(button);
    const held = (pressedButtonsRef.current & mask) !== 0;
    if (held === down) return;
    pressedButtonsRef.current = down ? pressedButtonsRef.current | mask : pressedButtonsRef.current & ~mask;
    send({ kind: "mouseButton", button, down });
  }, [send]);

  /**
   * Releases buttons the browser no longer reports held. Chorded presses
   * (a second button during a drag) never fire their own pointerup, and a
   * release outside the window can be missed, so `buttons` is the truth.
   */
  const syncReleasedButtons = useCallback((buttons: number) => {
    for (const button of [0, 1, 2] as const) {
      if ((pressedButtonsRef.current & rdButtonMask(button)) && !(buttons & rdButtonMask(button))) {
        sendButton(button, false);
      }
    }
  }, [sendButton]);

  const releasePointerCapture = useCallback(() => {
    const canvas = canvasRef.current;
    for (const pointerId of capturedPointersRef.current) {
      try {
        canvas?.releasePointerCapture?.(pointerId);
      } catch {
        // The pointer is already gone; nothing to release.
      }
    }
    capturedPointersRef.current.clear();
  }, []);

  const exitPointerLock = useCallback(() => {
    const canvas = canvasRef.current;
    if (typeof document === "undefined" || !canvas || document.pointerLockElement !== canvas) return;
    document.exitPointerLock?.();
  }, []);

  const requestPointerLock = useCallback(() => {
    const canvas = canvasRef.current;
    if (!canvas || !inputEnabled) return;
    canvas.focus({ preventScroll: true });
    try {
      const result: unknown = canvas.requestPointerLock?.();
      if (result instanceof Promise) {
        result.catch((error: unknown) => {
          console.warn("Remote desktop pointer lock was refused", error);
        });
      }
    } catch (error) {
      console.warn("Remote desktop pointer lock was refused", error);
    }
  }, [inputEnabled]);

  // Pointer Lock state is owned by the browser: a lock lost for any reason (Escape, focus loss,
  // a system dialog) also lifts every held key so nothing sticks on the remote host.
  useEffect(() => {
    if (typeof document === "undefined") return;
    const sync = () => {
      const locked = canvasRef.current !== null && document.pointerLockElement === canvasRef.current;
      setPointerLocked(locked);
      if (!locked) releasePressedKeys();
    };
    const onError = () => setPointerLocked(false);
    document.addEventListener("pointerlockchange", sync);
    document.addEventListener("pointerlockerror", onError);
    return () => {
      document.removeEventListener("pointerlockchange", sync);
      document.removeEventListener("pointerlockerror", onError);
    };
  }, [releasePressedKeys]);

  useEffect(() => {
    const onWindowBlur = () => {
      exitPointerLock();
      releasePressedKeys();
    };
    window.addEventListener("blur", onWindowBlur);
    return () => window.removeEventListener("blur", onWindowBlur);
  }, [exitPointerLock, releasePressedKeys]);

  // Hiding is not disconnecting: stop drawing, hand back the pointer and the mouse, and let the far
  // side know about keys it still believes are held. `inputEnabled` already folds `visible`,
  // `occluded` and modal ownership in, so this one effect covers every yielding case.
  useEffect(() => {
    if (inputEnabled) return;
    pendingFrameRef.current = null;
    imeComposingRef.current = false;
    setPreeditText("");
    lastComposedTextRef.current = null;
    compositionTailCharRef.current = null;
    suppressedTailCodeRef.current = null;
    lastPointerClientRef.current = null;
    if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(imeClearRafRef.current);
      imeClearRafRef.current = null;
    }
    if (imeProxyRef.current) imeProxyRef.current.value = "";
    exitPointerLock();
    releasePointerCapture();
    releasePressedKeys();
  }, [inputEnabled, exitPointerLock, releasePointerCapture, releasePressedKeys]);

  // Unmounting while locked must hand the mouse back to the app. React detaches refs before
  // passive cleanups run, so the canvas is captured while it is still mounted.
  useEffect(() => {
    const canvas = canvasRef.current;
    return () => {
      if (canvas && typeof document !== "undefined" && document.pointerLockElement === canvas) {
        document.exitPointerLock?.();
      }
    };
  }, []);

  const toggleStats = useCallback(() => {
    setStatsOpen((open) => !open);
  }, []);

  const togglePointerLock = useCallback(() => {
    if (pointerLocked) exitPointerLock();
    else requestPointerLock();
  }, [pointerLocked, exitPointerLock, requestPointerLock]);

  const changePlayoutMode = useCallback(async (mode: RdPlayoutMode) => {
    const sid = sessionIdRef.current;
    if (!sid) throw new Error("remote desktop session is not connected");
    await rdSetOptions(sid, { playoutMode: mode });
    setPlayoutMode(mode);
  }, []);

  const changeScaleMode = useCallback(async (mode: RdScaleMode) => {
    const sid = sessionIdRef.current;
    if (!sid) throw new Error("remote desktop session is not connected");
    await rdSetOptions(sid, { scaleMode: mode });
    setScaleMode(mode);
  }, []);

  const changeAudio = useCallback(async (muted: boolean, volume: number) => {
    const sid = sessionIdRef.current;
    if (!sid) throw new Error("remote desktop session is not connected");
    await rdSetAudio(sid, muted, volume);
    setAudioMuted(muted);
    setAudioVolume(volume);
  }, []);

  const invalidatePointerRects = useCallback(() => {
    canvasRectRef.current = null;
    viewportRectRef.current = null;
  }, []);

  const getCanvasRect = useCallback((): DOMRect | null => {
    const canvas = canvasRef.current;
    if (!canvas) return null;
    const cached = canvasRectRef.current;
    if (cached && cached.width > 0 && cached.height > 0) return cached;
    const measured = canvas.getBoundingClientRect();
    if (measured.width > 0 && measured.height > 0) {
      canvasRectRef.current = measured;
    }
    return measured;
  }, []);

  const getViewportRect = useCallback((): DOMRect | null => {
    const viewport = containerRef.current;
    if (!viewport) return null;
    const cached = viewportRectRef.current;
    if (cached && cached.width > 0 && cached.height > 0) return cached;
    const measured = viewport.getBoundingClientRect();
    if (measured.width > 0 && measured.height > 0) {
      viewportRectRef.current = measured;
    }
    return measured;
  }, []);

  // Invalidate cached pointer/viewport layout rects whenever geometry can shift
  // so 1000 Hz pointermove/wheel events never trigger per-event getBoundingClientRect().
  useEffect(() => {
    invalidatePointerRects();
    const container = containerRef.current;
    const canvas = canvasRef.current;
    const root = rootRef.current;
    let observer: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(invalidatePointerRects);
      if (container) observer.observe(container);
      if (canvas) observer.observe(canvas);
      if (root) observer.observe(root);
    }
    const onContainerScroll = () => {
      canvasRectRef.current = null;
    };
    window.addEventListener("resize", invalidatePointerRects, { passive: true });
    window.addEventListener("scroll", invalidatePointerRects, { passive: true, capture: true });
    container?.addEventListener("scroll", onContainerScroll, { passive: true });
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", invalidatePointerRects);
      window.removeEventListener("scroll", invalidatePointerRects, true);
      container?.removeEventListener("scroll", onContainerScroll);
      if (edgePanRafRef.current !== null) {
        cancelAnimationFrame(edgePanRafRef.current);
        edgePanRafRef.current = null;
      }
      pendingEdgePanRef.current.dx = 0;
      pendingEdgePanRef.current.dy = 0;
      invalidatePointerRects();
    };
  }, [invalidatePointerRects, fitMode, isFullscreen, frameSize?.width, frameSize?.height, visible, nativePresented]);

  const sendPointerPosition = useCallback((clientX: number, clientY: number): boolean => {
    const size = frameSizeRef.current;
    const rect = getCanvasRect();
    if (!rect || !size) return false;
    const point = mapClientPointToFrame(clientX, clientY, rect, size.width, size.height, fitMode);
    if (!point) return false;
    lastPointerClientRef.current = { x: clientX, y: clientY };
    send({ kind: "mouseMove", x: point.x, y: point.y });
    return true;
  }, [fitMode, getCanvasRect, send]);

  // React registers wheel listeners as passive, so preventDefault needs a native listener.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !inputEnabled) return;
    const onWheel = (event: WheelEvent) => {
      event.preventDefault();
      if (!pointerLocked) {
        const last = lastPointerClientRef.current;
        if (!last || last.x !== event.clientX || last.y !== event.clientY) {
          sendPointerPosition(event.clientX, event.clientY);
        }
      }
      const page = getCanvasRect()?.height || canvas.clientHeight || 800;
      const { dx, dy, discrete } = classifyWheelEvent(event, page, scrollSensitivity, isMac);
      if (dx === 0 && dy === 0) return;
      send({ kind: "wheel", dx, dy, discrete });
    };
    canvas.addEventListener("wheel", onWheel, { passive: false });
    return () => canvas.removeEventListener("wheel", onWheel);
  }, [getCanvasRect, inputEnabled, isMac, pointerLocked, scrollSensitivity, send, sendPointerPosition]);

  const measureControls = useCallback(() => {
    const root = rootRef.current;
    const bar = controlsRef.current;
    if (!root || !bar) return null;
    return {
      pane: { width: root.clientWidth, height: root.clientHeight },
      bar: { width: bar.offsetWidth, height: bar.offsetHeight },
    };
  }, []);

  // A dragged position is stored as fractions of the free space, so it is re-applied in pixels
  // whenever the pane or the controls (pill vs. full bar) change size.
  const [controlsOffset, setControlsOffset] = useState<{ left: number; top: number } | null>(null);
  useLayoutEffect(() => {
    if (!toolbarPosition || dockControlsInFlow) {
      setControlsOffset(null);
      return;
    }
    const place = () => {
      if (controlsDragRef.current?.position) return;
      const bar = controlsRef.current;
      // Temporarily anchor at left=0 so a flex-wrap w-fit bar expanding from the right edge
      // measures its natural unwrapped width instead of a edge-squished width.
      const previousLeft = bar?.style.left;
      if (bar) bar.style.left = "0px";
      const size = measureControls();
      if (bar && previousLeft !== undefined) bar.style.left = previousLeft;
      if (size) setControlsOffset(toolbarOffsetFromPosition(toolbarPosition, size.pane, size.bar));
    };
    place();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(place);
    if (rootRef.current) observer.observe(rootRef.current);
    if (controlsRef.current) observer.observe(controlsRef.current);
    return () => observer.disconnect();
  }, [toolbarPosition, launcherVisible, dockControlsInFlow, measureControls]);

  const handleControlsPointerDown = (event: PointerEvent<HTMLDivElement>) => {
    suppressControlsClickRef.current = false;
    if (dockControlsInFlow) return;
    if (event.button !== 0 || !isToolbarDragHandle(event.target)) return;
    const root = rootRef.current;
    const bar = controlsRef.current;
    if (!root || !bar) return;
    const rootRect = root.getBoundingClientRect();
    const barRect = bar.getBoundingClientRect();
    controlsDragRef.current = {
      pointerId: event.pointerId,
      startX: event.clientX,
      startY: event.clientY,
      originLeft: barRect.left - rootRect.left,
      originTop: barRect.top - rootRect.top,
      position: null,
    };
  };

  const handleControlsPointerMove = (event: PointerEvent<HTMLDivElement>) => {
    const drag = controlsDragRef.current;
    if (!drag || drag.pointerId !== event.pointerId) return;
    const dx = event.clientX - drag.startX;
    const dy = event.clientY - drag.startY;
    if (!drag.position && Math.hypot(dx, dy) < RD_TOOLBAR_DRAG_THRESHOLD_PX) return;
    const size = measureControls();
    if (!size) return;
    if (!drag.position) event.currentTarget.setPointerCapture?.(event.pointerId);
    const left = Math.min(Math.max(0, drag.originLeft + dx), Math.max(0, size.pane.width - size.bar.width));
    const top = Math.min(Math.max(0, drag.originTop + dy), Math.max(0, size.pane.height - size.bar.height));
    drag.position = toolbarPositionFromOffset(left, top, size.pane, size.bar);
    setControlsOffset({ left, top });
    setToolbarPosition((current) => current ?? drag.position);
  };

  const finishControlsDrag = (event: PointerEvent<HTMLDivElement>) => {
    const drag = controlsDragRef.current;
    if (!drag || drag.pointerId !== event.pointerId) return;
    controlsDragRef.current = null;
    if (!drag.position) return;
    if (event.currentTarget.hasPointerCapture?.(event.pointerId)) event.currentTarget.releasePointerCapture(event.pointerId);
    // The press that ended a drag must not also act as a click on the pill; pointercancel synthesizes no click.
    suppressControlsClickRef.current = event.type !== "pointercancel";
    setToolbarPosition(drag.position);
    writeRdToolbarPosition(drag.position);
  };

  const resetControlsPosition = (event: { target: EventTarget | null }) => {
    if (dockControlsInFlow || !isToolbarDragHandle(event.target)) return;
    setToolbarPosition(null);
    writeRdToolbarPosition(null);
  };

  const handlePointerDown = (event: PointerEvent<HTMLCanvasElement>) => {
    if (pointerLocked || !inputEnabled) {
      event.currentTarget.focus({ preventScroll: true });
    } else {
      focusRemoteInput();
    }
    audioRef.current?.resume();
    if (openMenu) setOpenMenu(null);
    if (!inputEnabled) return;
    if (event.pointerType === "touch") {
      event.preventDefault();
      event.currentTarget.setPointerCapture?.(event.pointerId);
      capturedPointersRef.current.add(event.pointerId);
      activeTouchesRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
      if (activeTouchesRef.current.size >= 2) {
        if (!twoFingerTouchRef.current) {
          twoFingerTouchRef.current = true;
          // Release primary click when transitioning into a two-finger scroll gesture.
          send({ kind: "mouseButton", button: 0, down: false });
        }
        return;
      }
      if (!sendPointerPosition(event.clientX, event.clientY)) return;
      send({ kind: "mouseButton", button: 0, down: true });
      return;
    }
    const button = rdMouseButton(event.button);
    if (button === null) return;
    if (pointerLocked) {
      // A locked pointer has no meaningful absolute position; the host keeps its own.
      event.preventDefault();
      sendButton(button, true);
      return;
    }
    if (!sendPointerPosition(event.clientX, event.clientY)) return;
    event.preventDefault();
    event.currentTarget.setPointerCapture?.(event.pointerId);
    capturedPointersRef.current.add(event.pointerId);
    sendButton(button, true);
  };

  // A second button pressed or released while another is held arrives only as
  // a pointermove with a new `button` (the Pointer Events chorded-button rule).
  // Returns false for an ordinary move (`button` is -1, or names no change).
  const handleChordedButton = (event: PointerEvent<HTMLCanvasElement>): boolean => {
    const button = event.button === -1 ? null : rdMouseButton(event.button);
    if (button === null) return false;
    const mask = rdButtonMask(button);
    const down = (event.buttons & mask) !== 0;
    if (((pressedButtonsRef.current & mask) !== 0) === down) return false;
    if (!pointerLocked && !sendPointerPosition(event.clientX, event.clientY)) return true;
    event.preventDefault();
    sendButton(button, down);
    return true;
  };

  const handlePointerUp = (event: PointerEvent<HTMLCanvasElement>) => {
    if (!inputEnabled) return;
    if (event.pointerType === "touch") {
      event.currentTarget.releasePointerCapture?.(event.pointerId);
      capturedPointersRef.current.delete(event.pointerId);
      activeTouchesRef.current.delete(event.pointerId);
      if (activeTouchesRef.current.size === 0) {
        if (!twoFingerTouchRef.current) {
          sendPointerPosition(event.clientX, event.clientY);
          send({ kind: "mouseButton", button: 0, down: false });
        }
        twoFingerTouchRef.current = false;
      }
      return;
    }
    const button = rdMouseButton(event.button);
    if (pointerLocked) {
      if (button !== null) sendButton(button, false);
      syncReleasedButtons(event.buttons);
      return;
    }
    sendPointerPosition(event.clientX, event.clientY);
    event.currentTarget.releasePointerCapture?.(event.pointerId);
    capturedPointersRef.current.delete(event.pointerId);
    if (button !== null) sendButton(button, false);
    // pointercancel and the last release of a chord must lift every button.
    syncReleasedButtons(event.type === "pointercancel" ? 0 : event.buttons);
  };

  const handlePointerMove = (event: PointerEvent<HTMLCanvasElement>) => {
    if (!inputEnabled) return;
    if (event.pointerType === "touch") {
      const prev = activeTouchesRef.current.get(event.pointerId);
      if (!prev) return;
      const dx = event.clientX - prev.x;
      const dy = event.clientY - prev.y;
      activeTouchesRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
      if (twoFingerTouchRef.current) {
        if (dx !== 0 || dy !== 0) {
          send({
            kind: "wheel",
            dx: dx === 0 ? 0 : -dx * scrollSensitivity,
            dy: dy === 0 ? 0 : -dy * scrollSensitivity,
          });
        }
        return;
      }
      sendPointerPosition(event.clientX, event.clientY);
      return;
    }
    if (handleChordedButton(event)) return;
    syncReleasedButtons(event.buttons);
    if (pointerLocked) {
      const dx = event.movementX;
      const dy = event.movementY;
      if (Number.isFinite(dx) && Number.isFinite(dy) && (dx !== 0 || dy !== 0)) {
        send({ kind: "relativeMove", dx, dy });
      }
      return;
    }
    if (fitMode === "actual" && containerRef.current) {
      const rect = getViewportRect();
      if (rect && rect.width > 0 && rect.height > 0) {
        const edge = 40;
        const pan = (position: number, size: number) =>
          position < edge ? position - edge : position > size - edge ? position - size + edge : 0;
        const panX = pan(event.clientX - rect.left, rect.width);
        const panY = pan(event.clientY - rect.top, rect.height);
        if (panX !== 0 || panY !== 0) {
          pendingEdgePanRef.current.dx += panX;
          pendingEdgePanRef.current.dy += panY;
          if (edgePanRafRef.current === null) {
            edgePanRafRef.current = requestAnimationFrame(() => {
              edgePanRafRef.current = null;
              const { dx, dy } = pendingEdgePanRef.current;
              pendingEdgePanRef.current.dx = 0;
              pendingEdgePanRef.current.dy = 0;
              const viewport = containerRef.current;
              if (viewport && (dx !== 0 || dy !== 0)) {
                viewport.scrollLeft += dx;
                viewport.scrollTop += dy;
                canvasRectRef.current = null;
              }
            });
          }
        }
      }
    }
    sendPointerPosition(event.clientX, event.clientY);
  };

  const processKeyEvent = (event: RdDomKeyEvent, down: boolean) => {
    if (isStatsShortcut(event)) {
      event.preventDefault();
      event.stopPropagation();
      if (down && !event.repeat) {
        writeRdPreference("statsOpen", !statsOpen);
        toggleStats();
      }
      return;
    }
    if (isFullscreenRef.current && isFullscreenExitShortcut(event)) {
      event.preventDefault();
      event.stopPropagation();
      if (down && !event.repeat) {
        exitFullscreen();
      }
      return;
    }
    if (!inputEnabled) return;

    const code = event.code || fallbackDomCodeFromKey(event.key);
    const hasCommandModifier = event.ctrlKey || event.metaKey || event.altKey;
    const releasingTrackedKey = !down && code !== "" && pressedKeysRef.current.has(code);

    if (imeMode === "local") {
      // Let unmodified active IME composition and unmodified dead keys pass through without
      // preventDefault() so the local IME commits cleanly via compositionend. Modified chords
      // (Option+E/N/U/I/`, Korean-IME Ctrl/Cmd/Alt shortcuts), non-text special keys when idle,
      // and key-ups for already-pressed keys must still forward to the remote host.
      const activelyComposing = imeComposingRef.current || event.isComposing;
      const imeTagged = event.keyCode === 229 || event.key === "Process" || event.key === "Dead";
      if (
        !releasingTrackedKey
        && !hasCommandModifier
        && (activelyComposing || (imeTagged && !NON_TEXT_SPECIAL_CODE_RE.test(code)))
      ) {
        return;
      }
      if (down && hasCommandModifier && activelyComposing) {
        // Interrupting an active local IME composition with a modified chord calls preventDefault()
        // below, which can suppress compositionend on WebView2/WebKitGTK; reset local IME state
        // immediately so subsequent typing is never wedged.
        imeComposingRef.current = false;
        setPreeditText("");
        lastComposedTextRef.current = null;
        compositionTailCharRef.current = null;
        suppressedTailCodeRef.current = null;
        if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
          cancelAnimationFrame(imeClearRafRef.current);
          imeClearRafRef.current = null;
        }
        if (imeProxyRef.current) imeProxyRef.current.value = "";
      }
      if (down) {
        lastComposedTextRef.current = null;
        if (compositionTailCharRef.current !== null) {
          const now = typeof performance !== "undefined" ? performance.now() : Date.now();
          if (now - compositionTailArmedAtRef.current > COMPOSITION_TAIL_WINDOW_MS) {
            compositionTailCharRef.current = null;
          }
        }
        if (compositionTailCharRef.current !== null) {
          if (
            !event.repeat
            && !event.ctrlKey
            && !event.altKey
            && !event.metaKey
            && event.key.length === 1
            && event.key === compositionTailCharRef.current
          ) {
            // Suppress WKWebView's duplicate post-compositionend keydown so a spurious raw
            // KeyDown or second UnicodeText is never sent after the committed syllable.
            compositionTailCharRef.current = null;
            suppressedTailCodeRef.current = code || null;
            event.preventDefault();
            event.stopPropagation();
            return;
          }
          compositionTailCharRef.current = null;
        }
      } else if (suppressedTailCodeRef.current && code === suppressedTailCodeRef.current) {
        suppressedTailCodeRef.current = null;
        event.preventDefault();
        event.stopPropagation();
        return;
      }
      if (
        !hasCommandModifier
        && event.key.length > 0
        && hasNonAsciiPrintable(event.key)
      ) {
        if (down) {
          event.preventDefault();
          event.stopPropagation();
          sendUnicodeChunks(event.key);
          return;
        }
        if (!code || !pressedKeysRef.current.has(code)) {
          return;
        }
      }
    } else if (down) {
      lastComposedTextRef.current = null;
      compositionTailCharRef.current = null;
    }

    if (!code) return;
    event.preventDefault();
    event.stopPropagation();
    if (pointerLocked && code === "Escape") {
      // Escape is the user's way out of the lock; it is never forwarded while locked.
      if (down) {
        exitPointerLock();
        releasePressedKeys();
      }
      return;
    }
    const modifiers = domEventModifiersMask(event);
    if (down) {
      if (event.repeat && pressedKeysRef.current.has(code)) {
        send({ kind: "key", code, down: true, modifiers });
        return;
      }
      pressedKeysRef.current.add(code);
    } else {
      pressedKeysRef.current.delete(code);
    }
    send({ kind: "key", code, down, modifiers });
    // macOS WebKit fires no keyup for keys released while Command is held, so
    // the host would keep them pressed after Cmd+C and friends. Lifting Command
    // releases whatever is still down.
    if (!down && (code === "MetaLeft" || code === "MetaRight") && isMacHost()) {
      const releaseMods = modifiers & ~RD_MOD_META;
      for (const held of pressedKeysRef.current) {
        if (held === "MetaLeft" || held === "MetaRight") continue;
        pressedKeysRef.current.delete(held);
        send({ kind: "key", code: held, down: false, modifiers: releaseMods });
      }
    }
  };

  const processKeyEventRef = useRef(processKeyEvent);
  processKeyEventRef.current = processKeyEvent;

  // Fullscreen safety net: if toolbar auto-hide or window re-activation drops DOM focus onto
  // `document.body`, intercept the keystroke at `window`, refocus the IME proxy, and forward it.
  useEffect(() => {
    if (!fullscreenCapturing) return;
    const handleWindowKey = (down: boolean) => (event: globalThis.KeyboardEvent) => {
      if (event.target === imeProxyRef.current || event.target === canvasRef.current) return;
      const active = document.activeElement;
      const localEscapeHatch = isFullscreenExitShortcut(event) || isStatsShortcut(event);
      if (!localEscapeHatch) {
        if (controlsRef.current && active && controlsRef.current.contains(active)) return;
        if (isEditableElementOutsidePane(active, imeProxyRef.current)) return;
        if (
          active
          && active !== document.body
          && active !== document.documentElement
          && active !== rootRef.current
        ) {
          return;
        }
        focusRemoteInput();
      }
      processKeyEventRef.current(event, down);
    };
    const onKeyDown = handleWindowKey(true);
    const onKeyUp = handleWindowKey(false);
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("keyup", onKeyUp, true);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("keyup", onKeyUp, true);
    };
  }, [fullscreenCapturing, focusRemoteInput]);

  const handleKey = (event: KeyboardEvent<HTMLElement>, down: boolean) => {
    processKeyEvent({
      key: event.key,
      code: event.nativeEvent.code,
      keyCode: event.nativeEvent.keyCode,
      repeat: event.nativeEvent.repeat,
      isComposing: event.nativeEvent.isComposing,
      ctrlKey: event.ctrlKey,
      shiftKey: event.shiftKey,
      altKey: event.altKey,
      metaKey: event.metaKey,
      getModifierState: (key) => event.getModifierState(key),
      preventDefault: () => event.preventDefault(),
      stopPropagation: () => event.stopPropagation(),
    }, down);
  };

  const handleCompositionStart = () => {
    if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(imeClearRafRef.current);
      imeClearRafRef.current = null;
    }
    imeComposingRef.current = true;
    lastComposedTextRef.current = null;
    compositionTailCharRef.current = null;
    suppressedTailCodeRef.current = null;
  };

  const handleCompositionUpdate = (event: CompositionEvent<HTMLElement>) => {
    if (imeMode !== "local" || !inputEnabled) return;
    setPreeditText(event.data ?? "");
  };

  const handleCompositionEnd = (event: CompositionEvent<HTMLElement>) => {
    imeComposingRef.current = false;
    setPreeditText("");
    const target = event.currentTarget instanceof HTMLTextAreaElement ? event.currentTarget : null;
    const rawValue = target ? target.value : "";
    const text = event.data || rawValue;
    // Defer clearing the IME proxy textarea to the next animation frame (and skip if a new
    // composition already started) so consecutive Korean 2-bulsik syllables survive on WKWebView/WebView2.
    if (target) {
      if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(imeClearRafRef.current);
        imeClearRafRef.current = null;
      }
      if (typeof requestAnimationFrame === "function") {
        imeClearRafRef.current = requestAnimationFrame(() => {
          imeClearRafRef.current = null;
          if (!imeComposingRef.current && imeProxyRef.current) {
            imeProxyRef.current.value = "";
          }
        });
      }
    }
    if (imeMode !== "local" || !inputEnabled || !text) return;
    // Keep the last committed payload until the trailing change/input event (even in a later
    // task on WKWebView), next keydown, compositionstart, paste, or blur consumes/clears it.
    lastComposedTextRef.current = { text, rawValue };
    compositionTailCharRef.current = text.length > 0 ? text.slice(-1) : null;
    compositionTailArmedAtRef.current = typeof performance !== "undefined" ? performance.now() : Date.now();
    sendUnicodeChunks(text);
  };

  const handleImeProxyPaste = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    lastComposedTextRef.current = null;
    const items = event.clipboardData?.items;
    if (items && Array.from(items).some((item) => item.type.startsWith("image/"))) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    if (!inputEnabled || !clipboardAllowed) return;
    const sid = sessionIdRef.current;
    const text = event.clipboardData?.getData("text/plain") ?? "";
    if (!sid || !text) return;
    // Sync clipboard text over the clipboard channel rather than typing it character-by-character.
    void rdSendClipboard(sid, text).catch((error: unknown) => {
      showNotice("error", rdUserErrorText(error, tr("Couldn't send to the remote clipboard.", "원격 클립보드로 보내지 못했습니다.")));
    });
  };

  const handleImeProxyChange = (event: ChangeEvent<HTMLTextAreaElement>) => {
    if (imeComposingRef.current || ("isComposing" in event.nativeEvent && Boolean(event.nativeEvent.isComposing))) {
      return;
    }
    if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(imeClearRafRef.current);
      imeClearRafRef.current = null;
    }
    const text = event.currentTarget.value;
    event.currentTarget.value = "";
    if (imeMode !== "local" || !inputEnabled || !text) return;
    if (
      lastComposedTextRef.current
      && (text === lastComposedTextRef.current.text
        || (lastComposedTextRef.current.rawValue.length > 0 && text === lastComposedTextRef.current.rawValue))
    ) {
      lastComposedTextRef.current = null;
      return;
    }
    lastComposedTextRef.current = null;
    compositionTailCharRef.current = null;
    sendUnicodeChunks(text);
  };

  const handleInputBlur = (event: ReactFocusEvent<HTMLElement>) => {
    if (event.relatedTarget === canvasRef.current || event.relatedTarget === imeProxyRef.current) {
      return;
    }
    setInputFocused(false);
    imeComposingRef.current = false;
    setPreeditText("");
    lastComposedTextRef.current = null;
    compositionTailCharRef.current = null;
    suppressedTailCodeRef.current = null;
    if (imeClearRafRef.current !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(imeClearRafRef.current);
      imeClearRafRef.current = null;
    }
    if (imeProxyRef.current) imeProxyRef.current.value = "";
    releasePressedKeys();
  };

  const handleSendUnicodeText = (text: string) => {
    const sid = sessionIdRef.current;
    if (!sid || !text) return;
    if (text.length > RD_MAX_UNICODE_TEXT_UNITS) {
      showNotice(
        "error",
        tr(
          `Text input exceeds the ${RD_MAX_UNICODE_TEXT_UNITS} UTF-16 code unit limit.`,
          `텍스트 입력이 ${RD_MAX_UNICODE_TEXT_UNITS}자(UTF-16 기준) 한도를 초과했습니다.`,
        ),
      );
      return;
    }
    const chunks = splitUnicodeTextChunks(text, RD_UNICODE_CHUNK_UNITS);
    if (chunks.length === 0) return;
    setOpenMenu(null);
    void rdInput(sid, chunks.map((chunk) => ({ kind: "unicodeText", text: chunk }))).then(
      () => {
        setImeDraft("");
        showNotice("info", tr("Sent text input", "텍스트를 보냈습니다"));
        focusRemoteInput();
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't send text input.", "텍스트 입력을 보내지 못했습니다."))),
    );
  };

  const handleSendSpecialKey = (action: RdSpecialKeyAction, actionLabel: string) => {
    const sid = sessionIdRef.current;
    setOpenMenu(null);
    if (!sid) return;
    void rdSpecialKey(sid, action).then(
      () => {
        showNotice("info", tr(`Sent ${actionLabel}`, `${actionLabel} 키를 보냈습니다`));
        focusRemoteInput();
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't send the key shortcut.", "단축키를 보내지 못했습니다."))),
    );
  };

  const handleSelectDisplay = (displayIndex: number) => {
    const sid = sessionIdRef.current;
    setOpenMenu(null);
    if (!sid) return;
    void rdSetStreamOptions(sid, { displayIndex }).then(
      (updated) => {
        lastMetaBySessionId.set(sid, updated);
        setMeta(updated);
        showNotice("info", tr(`Switched to display ${displayIndex + 1}`, `디스플레이 ${displayIndex + 1}(으)로 전환했습니다`));
        focusRemoteInput();
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't switch displays.", "디스플레이를 전환하지 못했습니다."))),
    );
  };

  /** `mode` null restores the host display's original mode. */
  const handleSelectDisplayMode = (displayIndex: number, mode: RdDisplayMode | null) => {
    const sid = sessionIdRef.current;
    setOpenMenu(null);
    if (!sid) return;
    void rdSetDisplayMode(sid, displayIndex, mode).then(
      () => {
        showNotice(
          "info",
          mode
            ? tr(`Changing host resolution to ${mode.width}×${mode.height}`, `원격 해상도를 ${mode.width}×${mode.height}(으)로 변경하는 중`)
            : tr("Restoring host resolution", "원래 해상도로 복원하는 중"),
        );
        focusRemoteInput();
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't change the host resolution.", "원격 해상도를 변경하지 못했습니다."))),
    );
  };

  const handleMatchWindowResolution = (displayIndex: number) => {
    const modes = meta?.displayModes.find((entry) => entry.displayIndex === displayIndex);
    if (!modes) return;
    const bounds = measureBounds();
    const mode = rdModeForViewport(
      modes,
      Math.round(bounds.width * bounds.scaleFactor),
      Math.round(bounds.height * bounds.scaleFactor),
    );
    if (!mode) {
      setOpenMenu(null);
      showNotice("error", tr("The host lists no resolution for this display", "이 디스플레이에 사용 가능한 해상도가 없습니다."));
      return;
    }
    handleSelectDisplayMode(displayIndex, mode);
  };

  const handleSelectQuality = (presetId: RdQualityPresetId) => {
    const preset = RD_QUALITY_PRESETS.find((item) => item.id === presetId);
    if (!preset) return;
    const sid = sessionIdRef.current;
    if (!sid) return;
    void rdSetStreamOptions(sid, preset.options).then(
      (updated) => {
        lastMetaBySessionId.set(sid, updated);
        setMeta(updated);
        setQualityPreset(presetId);
        saveRdHostQuality(hostId, presetId);
        showNotice("info", tr(`Quality: ${preset.label}`, `화질: ${preset.label}`));
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't change stream quality.", "스트림 화질을 변경하지 못했습니다."))),
    );
  };

  const changeStreamSetting = (options: RdStreamOptions) => {
    const sid = sessionIdRef.current;
    if (!sid) return;
    void rdSetStreamOptions(sid, options).then(
      (updated) => {
        lastMetaBySessionId.set(sid, updated);
        setMeta(updated);
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't update stream settings.", "스트림 설정을 변경하지 못했습니다."))),
    );
  };

  const handleRefreshFrame = () => {
    const sid = sessionIdRef.current;
    setOpenMenu(null);
    if (!sid) return;
    void rdRequestKeyframe(sid).then(
      () => showNotice("info", tr("Keyframe requested", "키프레임을 요청했습니다")),
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't refresh the video frame.", "비디오 프레임을 새로 고치지 못했습니다."))),
    );
  };

  const handleSendClipboardText = (text: string) => {
    const sid = sessionIdRef.current;
    if (!sid || !text) return;
    if (new TextEncoder().encode(text).byteLength > RD_MAX_CLIPBOARD_TEXT_BYTES) {
      showNotice(
        "error",
        tr(
          "Clipboard text exceeds the 4 KiB remote desktop limit.",
          "클립보드 텍스트가 원격 데스크톱 한도(4 KiB)를 초과했습니다.",
        ),
      );
      return;
    }
    void rdSendClipboard(sid, text).then(
      () => {
        setClipboardDraft("");
        showNotice("info", tr("Sent to remote clipboard", "원격 클립보드로 보냈습니다"));
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't send to the remote clipboard.", "원격 클립보드로 보내지 못했습니다."))),
    );
  };

  const handleSendLocalClipboard = () => {
    void rdReadLocalClipboard().then(
      (text) => {
        if (!text) {
          showNotice("info", tr("Local clipboard is empty", "로컬 클립보드가 비어 있습니다"));
          return;
        }
        handleSendClipboardText(text);
      },
      () => showNotice("error", tr("Could not read local clipboard; paste text below.", "로컬 클립보드를 읽지 못했습니다. 아래에 텍스트를 붙여넣으세요.")),
    );
  };

  const handleCopyRemoteClipboard = () => {
    if (!remoteClipboard) return;
    void rdWriteLocalClipboard(remoteClipboard).then(
      () => {
        setHasUnreadClipboard(false);
        showNotice("info", tr("Copied remote clipboard", "원격 클립보드를 복사했습니다"));
      },
      () => showNotice("error", tr("Could not write to local clipboard.", "로컬 클립보드에 복사하지 못했습니다.")),
    );
  };

  const handleSendLocalClipboardImage = (pngBase64?: string) => {
    const sid = sessionIdRef.current;
    if (!sid) return;
    void rdSendClipboardImage(sid, pngBase64).then(
      (bytes) => {
        showNotice("info", tr(`Sent clipboard image (${formatByteSize(bytes)})`, `클립보드 이미지를 보냈습니다 (${formatByteSize(bytes)})`));
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't send the clipboard image.", "클립보드 이미지를 보내지 못했습니다."))),
    );
  };

  const handleCopyRemoteClipboardImage = () => {
    if (!remoteClipboardImage) return;
    void rdCopyClipboardImage(remoteClipboardImage.base64).then(
      () => {
        setHasUnreadClipboard(false);
        showNotice("info", tr("Copied remote image to clipboard", "원격 이미지를 클립보드에 복사했습니다"));
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't copy the remote image.", "원격 이미지를 복사하지 못했습니다."))),
    );
  };

  const handleClipboardPaste = (event: ClipboardEvent<HTMLElement>) => {
    const sid = sessionIdRef.current;
    if (!sid || !clipboardAllowed) return;
    const items = event.clipboardData?.items;
    if (!items) return;
    for (const item of Array.from(items)) {
      if (item.type.startsWith("image/")) {
        const blob = item.getAsFile();
        if (!blob) continue;
        event.preventDefault();
        void readFileAsBase64(blob).then(
          (base64) => handleSendLocalClipboardImage(base64),
          () => showNotice("error", tr("Could not read pasted image.", "붙여넣은 이미지를 읽지 못했습니다.")),
        );
        return;
      }
    }
  };

  const uploadFilesToRemote = async (files: File[]) => {
    const sid = sessionIdRef.current;
    if (!sid || files.length === 0) return;
    setTransferBusy(true);
    let uploadedCount = 0;
    try {
      for (const file of files) {
        const base64 = await readFileAsBase64(file);
        const result = await rdUploadFile(sid, file.name, base64);
        uploadedCount += 1;
        setFileTransfers((prev) => [
          {
            id: `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
            direction: "upload" as const,
            name: file.name,
            path: result.remotePath,
            bytes: result.byteLength,
          },
          ...prev,
        ].slice(0, 8));
      }
      showNotice(
        "info",
        uploadedCount === 1
          ? tr(`Uploaded ${files[0]?.name ?? "file"}`, `${files[0]?.name ?? "파일"} 업로드 완료`)
          : tr(`Uploaded ${uploadedCount} files`, `파일 ${uploadedCount}개 업로드 완료`),
      );
    } catch (error: unknown) {
      showNotice("error", rdUserErrorText(error, tr("Couldn't upload the file.", "파일을 업로드하지 못했습니다.")));
    } finally {
      setTransferBusy(false);
    }
  };

  const handleFileInputChange = (event: ChangeEvent<HTMLInputElement>) => {
    const list = event.target.files ? Array.from(event.target.files) : [];
    event.target.value = "";
    if (list.length > 0) void uploadFilesToRemote(list);
  };

  const handleDownloadRemoteFile = () => {
    const sid = sessionIdRef.current;
    const target = downloadPathDraft.trim();
    if (!sid || !target) return;
    setTransferBusy(true);
    void rdDownloadFile(sid, target).then(
      (result) => {
        setDownloadPathDraft("");
        const fileName = result.remotePath.split(/[\\/]/).pop() || result.remotePath;
        setFileTransfers((prev) => [
          {
            id: `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
            direction: "download" as const,
            name: fileName,
            path: result.localPath,
            bytes: result.byteLength,
          },
          ...prev,
        ].slice(0, 8));
        showNotice("info", tr(`Saved ${fileName} to Downloads`, `${fileName}을(를) 다운로드 폴더에 저장했습니다`));
      },
      (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't download the file.", "파일을 다운로드하지 못했습니다."))),
    ).finally(() => setTransferBusy(false));
  };

  const hasDraggedFiles = (event: DragEvent<HTMLDivElement>): boolean =>
    Array.from(event.dataTransfer?.types ?? []).includes("Files");

  const handlePaneDragEnter = (event: DragEvent<HTMLDivElement>) => {
    if (!isConnected || !hasDraggedFiles(event)) return;
    event.preventDefault();
    dragDepthRef.current += 1;
    setFileDragActive(true);
  };

  const handlePaneDragOver = (event: DragEvent<HTMLDivElement>) => {
    if (!isConnected || !hasDraggedFiles(event)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "copy";
  };

  const handlePaneDragLeave = (event: DragEvent<HTMLDivElement>) => {
    if (!fileDragActive) return;
    event.preventDefault();
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) setFileDragActive(false);
  };

  const handlePaneDrop = (event: DragEvent<HTMLDivElement>) => {
    if (!isConnected || !hasDraggedFiles(event)) return;
    event.preventDefault();
    dragDepthRef.current = 0;
    setFileDragActive(false);
    const files = Array.from(event.dataTransfer?.files ?? []);
    if (files.length > 0) void uploadFilesToRemote(files);
  };

  const handleToggleAudio = () => {
    const nextMuted = !audioMuted;
    setAudioMuted(nextMuted);
    audioRef.current?.setMuted(nextMuted);
    const sid = sessionIdRef.current;
    if (!sid) return;
    void rdSetAudioMuted(sid, nextMuted).catch((error: unknown) => {
      showNotice("error", rdUserErrorText(error, tr("Couldn't update audio settings.", "오디오 설정을 변경하지 못했습니다.")));
    });
  };

  const handleToggleFullscreen = () => {
    if (isFullscreen) exitFullscreen();
    else enterFullscreen();
  };

  const handleMinimizeControls = () => {
    if (showOverlay) return;
    setOpenMenu(null);
    setDetailsOpen(false);
    setLauncherPinned(false);
    hoverExpandBlockedRef.current = pointerInsideControlsRef.current;
    setLauncherVisible(false);
    const active = document.activeElement;
    if (active instanceof HTMLElement && controlsRef.current?.contains(active)) {
      active.blur();
    }
    if (inputEnabled) {
      focusRemoteInput();
    }
  };

  const toggleMenu = (menu: Exclude<OpenMenu, null>, trigger: HTMLElement | null) => {
    if (openMenu === menu) {
      setOpenMenu(null);
      return;
    }
    const root = rootRef.current;
    if (root && trigger) {
      setMenuPlacement(computeToolbarMenuPlacement(trigger.getBoundingClientRect(), root.getBoundingClientRect()));
    } else {
      setMenuPlacement({ vertical: "down", horizontal: "right" });
    }
    setOpenMenu(menu);
  };

  const handleDisconnect = () => {
    clearAutoRetryTimer();
    userDisconnectedRef.current = true;
    hadEstablishedRef.current = false;
    autoRetryAttemptRef.current = 0;
    setAutoReconnecting(false);
    exitFullscreen();
    releasePointerCapture();
    releasePressedKeys();
    const sid = sessionIdRef.current;
    if (sid) lastMetaBySessionId.delete(sid);
    void remoteDesktopStore.disconnect(hostId);
  };

  const handleReconnect = () => {
    clearAutoRetryTimer();
    userDisconnectedRef.current = false;
    autoRetryAttemptRef.current = 0;
    setAutoReconnecting(false);
    setOpenMenu(null);
    if (status === "connected" || status === "connecting") {
      const sid = sessionIdRef.current;
      if (sid) lastMetaBySessionId.delete(sid);
      void remoteDesktopStore.disconnect(hostId).then(() => remoteDesktopStore.connect(hostId, label));
      return;
    }
    void remoteDesktopStore.connect(hostId, label);
  };

  const isReconnecting = wireState === "reconnecting" || autoReconnecting;
  const waitingForVideo = status === "connected" && !hasFrame && !nativePresented;
  const isErrorOverlay = !isReconnecting && status === "error";
  const statusText = isReconnecting
    ? reconnectingText()
    : waitingForVideo
      ? tr("Waiting for video", "화면을 기다리는 중")
      : status === "idle" && !wireState
        ? tr("Disconnected", "연결 끊김")
        : wireState === "ended" && session?.reason
          ? `${STATUS_LABEL.ended} ${session.reason}`
          : wireState
            ? STATUS_LABEL[wireState]
            : STATUS_LABEL.connecting;
  const canRetry = !isReconnecting && (status === "error" || status === "idle" || wireState === "ended");
  // A frozen frame is arbitrary image content, so the overlay needs its own opaque scrim for
  // readable status text. The panel uses semantic colors in both themes.
  const scrim = hasFrame || nativePresented;
  const statusColor = isErrorOverlay ? "text-destructive" : "text-foreground";
  const displays = meta?.displays ?? [];
  const activeDisplayModes = meta?.displayModes.find((entry) => entry.displayIndex === (meta?.activeDisplay ?? 0)) ?? null;
  const clipboardAllowed = clipboardEnabled && (meta?.clipboardAllowed ?? true);
  const telemetry = formatTelemetry(meta, frameSize);
  // The interactive canvas stays hit-testable from the moment the session connects: in wgpu
  // mode it is a transparent event surface over the native view and never gets a bitmap.
  const canvasVisible = hasFrame || isConnected;
  // macOS places the native view beneath a transparent WKWebView, so an opaque pane background
  // would hide it; index.css paints var(--terminal) instead until the surface presents.
  const nativeSurfaceOwnsPixels = presentBackend === "wgpu" && nativePresented;

  const changePresentation = (mode: RdFitMode) => {
    const sid = sessionIdRef.current;
    if (!sid) return;
    // The native surface draws fit and stretch itself; only 1:1 needs DOM-sized JPEG frames.
    void rdSetOptions(sid, { canvasPresentation: mode === "actual", stretchPresentation: mode === "stretch" }).then(() => {
      setFitMode(mode);
      setOpenMenu(null);
    }, (error: unknown) => showNotice("error", rdUserErrorText(error, tr("Couldn't change the view scale.", "화면 배율을 변경하지 못했습니다."))));
  };

  useEffect(() => {
    if (!detailsOpen) return;
    let cancelled = false;
    void rdListAudioDevices().then(
      (devices) => {
        if (!cancelled) setAudioDevices(Array.isArray(devices) ? devices : []);
      },
      () => undefined,
    );
    return () => {
      cancelled = true;
    };
  }, [detailsOpen]);

  useEffect(() => {
    if (detailsOpen || openMenu || launcherPinned || showOverlay || confirmDisconnect) {
      setLauncherVisible(true);
      return;
    }
    const timer = setTimeout(() => setLauncherVisible(false), 2500);
    return () => clearTimeout(timer);
  }, [detailsOpen, openMenu, launcherPinned, showOverlay, confirmDisconnect, launcherVisible]);

  const toolbarBtn = (active = false) =>
    `inline-flex h-9 min-w-9 items-center justify-center gap-1.5 rounded-md px-2 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-45 md:h-7 md:min-w-0 md:text-[11.5px] ${
      active
        ? "bg-accent text-accent-foreground"
        : "text-foreground/80 hover:bg-surface-hover hover:text-foreground"
    }`;

  const detailSelectClass =
    "h-9 w-full appearance-none rounded-md border border-input bg-background px-2.5 pr-7 text-[12px] font-medium text-foreground transition-colors hover:border-foreground/30 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 md:h-7 md:text-[11.5px]";

  const menuPositionClass = `${menuPlacement.vertical === "up" ? "bottom-full mb-1.5" : "top-full mt-1.5"} ${menuPlacement.horizontal === "left" ? "left-0" : "right-0"}`;

  return (
    <div
      ref={rootRef}
      className={`${
        isFullscreen && !nativeFullscreen
          ? "fixed inset-0 z-50 flex min-h-0 min-w-0 flex-col overflow-hidden"
          : "relative flex h-full w-full min-h-0 min-w-0 flex-col overflow-hidden"
      }${nativeSurfaceOwnsPixels ? "" : " bg-black"}`}
      data-testid="remote-desktop-pane"
      data-rd-state={status}
      data-rd-fullscreen={isFullscreen ? "true" : "false"}
      data-rd-fullscreen-capture={fullscreenCapturing ? "true" : "false"}
      data-rd-native={presentBackend === "wgpu" ? "true" : "false"}
      data-rd-presented={nativePresented ? "true" : "false"}
      data-rd-interactive={paneInteractive ? "true" : "false"}
      data-rd-surface-visible={surfaceVisible ? "true" : "false"}
      data-native-terminal-input-owner={inputOwner ? "true" : "false"}
      data-native-terminal-wheel-owner={isFullscreen && !nativeFullscreen && inputOwner ? "true" : "false"}
      data-rd-pointer-locked={pointerLocked ? "true" : "false"}
      data-rd-cursor={remoteCursor}
      onDragEnter={handlePaneDragEnter}
      onDragOver={handlePaneDragOver}
      onDragLeave={handlePaneDragLeave}
      onDrop={handlePaneDrop}
      onPaste={handleClipboardPaste}
    >
      <Dialog open={confirmDisconnect} onOpenChange={setConfirmDisconnect}>
        <DialogContent className="max-w-sm gap-4 border-border bg-popover p-5 shadow-elevation-4">
          <div className="flex items-start gap-3 pr-6">
            <span className="mt-0.5 flex size-9 shrink-0 items-center justify-center rounded-lg border border-destructive/25 bg-destructive/10 text-destructive">
              <Power className="size-4" aria-hidden="true" />
            </span>
            <div className="space-y-1">
              <DialogTitle className="text-[14px] font-semibold tracking-tight text-foreground">
                {tr("End this session?", "이 세션을 종료할까요?")}
              </DialogTitle>
              <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/75">
                {tr("Disconnect from ", "")}
                <span className="font-medium text-foreground">{label}</span>
                {tr(" and return to Computers.", "에서 연결을 끊고 컴퓨터 목록으로 돌아갑니다.")}
              </DialogDescription>
            </div>
          </div>
          <div className="flex justify-end gap-2 border-t border-border pt-3">
            <Button type="button" variant="outline" size="sm" className="h-9 md:h-8" onClick={() => setConfirmDisconnect(false)}>
              {tr("Cancel", "취소")}
            </Button>
            <Button type="button" variant="destructive" size="sm" className="h-9 md:h-8" onClick={() => { setConfirmDisconnect(false); handleDisconnect(); }}>
              {tr("End session", "세션 종료")}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      <div
        ref={controlsRef}
        data-testid="remote-desktop-session-controls"
        data-rd-controls-docked={dockControlsInFlow ? "true" : "false"}
        className={
          dockControlsInFlow
            ? cn(
              "relative z-40 flex shrink-0 border-b border-border bg-background px-3 py-1.5",
              toolbarPosition
                ? toolbarPosition.x < 0.34
                  ? "justify-start"
                  : toolbarPosition.x > 0.66
                    ? "justify-end"
                    : "justify-center"
                : "justify-center",
            )
            : toolbarPosition
              ? cn(
                "pointer-events-none absolute z-40",
                launcherVisible ? "w-fit max-w-[min(70rem,calc(100%-1.5rem))]" : "w-max",
              )
              : "pointer-events-none absolute inset-x-3 top-3 z-40 mx-auto w-fit max-w-[min(70rem,calc(100%-1.5rem))]"
        }
        style={!dockControlsInFlow && toolbarPosition ? { left: controlsOffset?.left ?? 0, top: controlsOffset?.top ?? 0 } : undefined}
        onPointerDown={handleControlsPointerDown}
        onPointerMove={handleControlsPointerMove}
        onPointerUp={finishControlsDrag}
        onPointerCancel={finishControlsDrag}
        onClickCapture={(event) => {
          if (!suppressControlsClickRef.current) return;
          suppressControlsClickRef.current = false;
          event.preventDefault();
          event.stopPropagation();
        }}
        onDoubleClick={resetControlsPosition}
        onMouseEnter={() => {
          pointerInsideControlsRef.current = true;
          if (hoverExpandBlockedRef.current) return;
          setLauncherPinned(true);
          setLauncherVisible(true);
        }}
        onMouseLeave={() => {
          pointerInsideControlsRef.current = false;
          hoverExpandBlockedRef.current = false;
          setLauncherPinned(false);
        }}
        onFocusCapture={() => setLauncherPinned(true)}
        onBlurCapture={(event) => { if (!event.currentTarget.contains(event.relatedTarget)) setLauncherPinned(false); }}
      >
        {!launcherVisible ? (
          <button
            type="button"
            aria-label={tr("Session controls", "세션 제어")}
            title={dockControlsInFlow ? undefined : tr("Drag to move, double-click to reset", "끌어서 이동하고 두 번 클릭해 초기화")}
            data-rd-drag-handle={dockControlsInFlow ? undefined : ""}
            onClick={() => {
              hoverExpandBlockedRef.current = false;
              setLauncherVisible(true);
            }}
            className={cn(
              "pointer-events-auto flex h-9 items-center gap-2 rounded-full border border-border bg-popover pl-2.5 pr-3 text-[12px] font-medium text-popover-foreground shadow-elevation-3 transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-8",
              !dockControlsInFlow && "mx-auto",
            )}
          >
            <span className={`size-2 shrink-0 rounded-full ${statusDotClass(status, wireState, isReconnecting)}`} aria-hidden />
            <span className="max-w-[180px] truncate font-semibold text-foreground">{meta?.hostName || label}</span>
            {meta?.route ? (
              <span className="inline-flex shrink-0 items-center gap-1 rounded-full border border-border bg-background px-1.5 py-0.5 text-[12px] font-medium leading-none text-foreground/80 md:text-[10px]">
                <span
                  aria-hidden="true"
                  className={cn(
                    "size-1.5 rounded-full",
                    meta.route === "direct" ? "bg-status-success" : "bg-status-warning",
                  )}
                />
                {meta.route === "direct" ? tr("Direct", "직접 연결") : tr("Relay", "중계")}
              </span>
            ) : null}
            <ChevronDown aria-hidden="true" className="size-3.5 text-foreground/75" />
          </button>
        ) : null}

        <div
          hidden={!launcherVisible}
          className={cn(
            "pointer-events-auto overflow-visible rounded-xl border border-border bg-popover text-popover-foreground shadow-elevation-4",
            dockControlsInFlow && "w-fit max-w-full",
          )}
        >
          <div
            ref={toolbarRef}
            data-testid="remote-desktop-stream-toolbar"
            role="group"
            aria-label={tr("Session controls", "세션 제어")}
            className={cn(
              "relative z-30 flex min-h-10 shrink-0 flex-wrap items-center justify-between gap-x-2 gap-y-1.5 px-2.5 py-1.5 text-[12px]",
              !dockControlsInFlow && "cursor-grab active:cursor-grabbing",
            )}
            title={dockControlsInFlow ? undefined : tr("Drag to move, double-click to reset", "끌어서 이동하고 두 번 클릭해 초기화")}
          >
            <div className="flex min-w-0 items-center gap-1.5">
              {!dockControlsInFlow ? (
                <GripVertical aria-hidden="true" className="-ml-0.5 size-3.5 shrink-0 text-foreground/55" />
              ) : null}
              <span
                className={`size-2 shrink-0 rounded-full ${statusDotClass(status, wireState, isReconnecting)}`}
                aria-hidden
              />
              <span className="max-w-[150px] truncate font-semibold text-foreground">
                {meta?.hostName || label}
              </span>
              <span data-testid="rd-connection-state" className="shrink-0 text-[12px] font-medium text-foreground/75 md:text-[11px]">
                {isReconnecting
                  ? reconnectingText()
                  : wireState
                    ? STATUS_LABEL[wireState]
                    : status === "error"
                      ? tr("Failed", "실패")
                      : status === "idle"
                        ? tr("Disconnected", "연결 끊김")
                        : tr("Connecting…", "연결 중…")}
              </span>
              {meta?.route ? (
                <span
                  data-testid="rd-route-badge"
                  className={cn(
                    "shrink-0 rounded-full border px-2 py-0.5 text-[12px] font-medium leading-none md:text-[10.5px]",
                    meta.route === "direct"
                      ? "border-status-success-border/40 bg-status-success-container text-status-success-on"
                      : "border-status-warning-border/40 bg-status-warning-container text-status-warning-on",
                  )}
                >
                  {meta.route === "direct" ? tr("Direct", "직접 연결") : tr("Relay", "중계")}
                </span>
              ) : null}
              {!canRetry ? (
                // As wide as "3840×2160 · 120 fps · 999 ms" from the start, so no button moves
                // under the pointer when numbers arrive or change.
                <span
                  data-testid="rd-telemetry"
                  className="hidden w-[28ch] shrink-0 truncate font-mono text-[12px] tabular-nums text-foreground/80 sm:inline-block md:text-[11px]"
                >
                  {isConnected ? telemetry : null}
                </span>
              ) : null}
              {notice ? (
                <span
                  data-testid="rd-toolbar-notice"
                  role={notice.tone === "error" ? "alert" : "status"}
                  className={`max-w-[180px] truncate text-[12px] font-medium md:text-[11px] ${
                    notice.tone === "error" ? "text-destructive" : "text-foreground/80"
                  }`}
                >
                  {notice.text}
                </span>
              ) : null}
            </div>

            <span className="hidden h-4 w-px shrink-0 bg-border lg:block" aria-hidden />

            <div className="flex shrink-0 items-center gap-0.5">
              <button
                type="button"
                data-testid="rd-session-details-toggle"
                aria-label={tr("More session controls", "세션 제어 더 보기")}
                aria-expanded={detailsOpen}
                className={toolbarBtn(detailsOpen)}
                onClick={() => setDetailsOpen((open) => !open)}
              >
                <ChevronDown
                  aria-hidden="true"
                  className={cn("size-3.5 transition-transform duration-150 motion-reduce:transition-none", detailsOpen && "rotate-180")}
                />
                <span className="hidden md:inline">{tr("Details", "세부 설정")}</span>
              </button>

              <div className="relative">
                <button
                  type="button"
                  data-testid="rd-display-trigger"
                  aria-label={tr("Select display", "디스플레이 선택")}
                  aria-expanded={openMenu === "display"}
                  disabled={!isConnected}
                  title={
                    displays.length > 1
                      ? tr(`Switch display (${displays.length} available)`, `디스플레이 전환 (${displays.length}개 사용 가능)`)
                      : tr("Display info", "디스플레이 정보")
                  }
                  className={toolbarBtn(openMenu === "display")}
                  onClick={(event) => toggleMenu("display", event.currentTarget)}
                >
                  <Monitor className="size-3.5" aria-hidden />
                  <span className="hidden md:inline">
                    {displays.length > 1
                      ? tr(`Display ${(meta?.activeDisplay ?? 0) + 1}`, `디스플레이 ${(meta?.activeDisplay ?? 0) + 1}`)
                      : tr("Display", "디스플레이")}
                  </span>
                </button>
                {openMenu === "display" ? (
                  <div
                    data-testid="rd-display-menu"
                    data-menu-vertical={menuPlacement.vertical}
                    data-menu-horizontal={menuPlacement.horizontal}
                    className={cn(
                      "absolute z-40 max-h-[min(65vh,calc(100vh-8rem))] w-80 overflow-y-auto rounded-xl border border-border bg-popover p-2 text-popover-foreground shadow-elevation-4 scrollbar-sleek animate-enter motion-reduce:animate-none",
                      menuPositionClass,
                    )}
                  >
                    <div className="px-2 pb-1 pt-0.5 text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                      {tr("Remote displays", "원격 디스플레이")}
                    </div>
                    {displays.length === 0 ? (
                      <div className="px-2 py-1.5 text-[12px] text-foreground/75 md:text-[11.5px]">
                        {tr("Primary display", "기본 디스플레이")} ({frameSize ? `${frameSize.width}×${frameSize.height}` : tr("active", "활성")})
                      </div>
                    ) : (
                      <div className="space-y-0.5">
                        {displays.map((d) => {
                          const active = (meta?.activeDisplay ?? 0) === d.index;
                          return (
                            <button
                              key={d.index}
                              type="button"
                              data-testid={`rd-display-option-${d.index}`}
                              disabled={!meta?.supportsStreamOptions && !active}
                              className={cn(
                                "flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50 md:min-h-0",
                                active
                                  ? "bg-accent/60 font-medium text-foreground"
                                  : "text-foreground/90 hover:bg-surface-hover",
                              )}
                              onClick={() => handleSelectDisplay(d.index)}
                            >
                              <span className="flex min-w-0 items-center gap-1.5">
                                <span className="truncate">{d.name || tr(`Display ${d.index + 1}`, `디스플레이 ${d.index + 1}`)}</span>
                                {d.primary ? (
                                  <span className="shrink-0 rounded border border-border bg-background px-1.5 py-0.5 text-[12px] font-medium leading-none text-foreground/80 md:text-[10px]">
                                    {tr("Primary", "기본")}
                                  </span>
                                ) : null}
                              </span>
                              <span className="flex shrink-0 items-center gap-1.5 font-mono text-[12px] tabular-nums text-foreground/75 md:text-[11px]">
                                {d.width}×{d.height}
                                {active ? <Check className="size-3.5 text-foreground" aria-hidden /> : null}
                              </span>
                            </button>
                          );
                        })}
                      </div>
                    )}
                    {activeDisplayModes ? (
                      <div data-testid="rd-resolution-section" className="mt-2 border-t border-border pt-2">
                        <div className="px-2 pb-1 text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                          {tr("Host resolution", "호스트 해상도")}
                        </div>
                        <div className="mb-1.5 space-y-0.5 border-b border-border/60 pb-1.5">
                          <button
                            type="button"
                            data-testid="rd-resolution-match"
                            disabled={!isConnected}
                            className="flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50 md:min-h-0"
                            onClick={() => handleMatchWindowResolution(activeDisplayModes.displayIndex)}
                          >
                            {tr("Match this window", "이 창에 맞추기")}
                          </button>
                          {activeDisplayModes.changed ? (
                            <button
                              type="button"
                              data-testid="rd-resolution-restore"
                              disabled={!isConnected}
                              className="flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50 md:min-h-0"
                              onClick={() => handleSelectDisplayMode(activeDisplayModes.displayIndex, null)}
                            >
                              {tr("Restore original", "원래 해상도로 복원")}
                            </button>
                          ) : null}
                        </div>
                        <div className="max-h-56 space-y-0.5 overflow-y-auto scrollbar-sleek">
                          {activeDisplayModes.modes.map((mode, index) => {
                            const current = rdDisplayModesEqual(mode, activeDisplayModes.current);
                            return (
                              <button
                                key={index}
                                type="button"
                                data-testid={`rd-resolution-option-${index}`}
                                disabled={!isConnected || current}
                                className={cn(
                                  "flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left font-mono text-[12px] tabular-nums transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0 md:text-[11px]",
                                  current
                                    ? "cursor-default bg-accent/60 font-medium text-foreground"
                                    : "text-foreground/90 hover:bg-surface-hover disabled:opacity-50",
                                )}
                                onClick={() => handleSelectDisplayMode(activeDisplayModes.displayIndex, mode)}
                              >
                                <span className="truncate">{formatRdDisplayMode(mode)}</span>
                                {current ? <Check className="size-3.5 shrink-0 text-foreground" aria-hidden /> : null}
                              </button>
                            );
                          })}
                        </div>
                      </div>
                    ) : null}
                  </div>
                ) : null}
              </div>

              <div className="relative">
                <button
                  type="button"
                  data-testid="rd-keys-trigger"
                  aria-label={tr("Send special keys", "특수 키 보내기")}
                  aria-expanded={openMenu === "keys"}
                  disabled={!isConnected}
                  title={tr("Special keys & shortcut capture", "특수 키 및 단축키 캡처")}
                  className={toolbarBtn(openMenu === "keys")}
                  onClick={(event) => toggleMenu("keys", event.currentTarget)}
                >
                  <Keyboard className="size-3.5" aria-hidden />
                  <span className="hidden md:inline">{tr("Keys", "키 입력")}</span>
                </button>
                {openMenu === "keys" ? (
                  <div
                    data-testid="rd-keys-menu"
                    data-menu-vertical={menuPlacement.vertical}
                    data-menu-horizontal={menuPlacement.horizontal}
                    className={cn(
                      "absolute z-40 max-h-[min(65vh,calc(100vh-8rem))] w-64 overflow-y-auto rounded-xl border border-border bg-popover p-2 text-popover-foreground shadow-elevation-4 scrollbar-sleek animate-enter motion-reduce:animate-none",
                      menuPositionClass,
                    )}
                  >
                    <div className="space-y-0.5">
                      <button
                        type="button"
                        data-testid="rd-capture-shortcuts-toggle"
                        className="flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0"
                        onClick={() => setCaptureShortcuts((cur) => !cur)}
                      >
                        <span>{tr("Capture app shortcuts", "앱 단축키 캡처")}</span>
                        {captureShortcuts ? <Check className="size-3.5 shrink-0 text-status-success" aria-hidden /> : null}
                      </button>
                      <button
                        type="button"
                        data-testid="rd-remap-cmd-ctrl-toggle"
                        aria-pressed={remapCmdToCtrl}
                        className="flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0"
                        onClick={() => {
                          setRemapCmdToCtrl((cur) => {
                            const next = !cur;
                            writeRdInputPreference("remapCmdToCtrl", next);
                            return next;
                          });
                        }}
                      >
                        <span className="flex flex-col">
                          <span className="font-medium">{tr("Remap Cmd ↔ Ctrl", "Cmd ↔ Ctrl 매핑")}</span>
                          {isCrossOsRemapApplicable(isMacHost(), meta?.hostOs) ? (
                            <span data-testid="rd-remap-active-hint" className="text-[12px] text-foreground/75 md:text-[10.5px]">
                              {remapCmdToCtrl
                                ? tr("Active for cross-OS host", "다른 OS 호스트에 적용 중")
                                : tr("Off for cross-OS host", "다른 OS 호스트에서 꺼짐")}
                            </span>
                          ) : null}
                        </span>
                        {remapCmdToCtrl ? <Check className="size-3.5 shrink-0 text-status-success" aria-hidden /> : null}
                      </button>
                      <button
                        type="button"
                        data-testid="rd-ime-mode-toggle"
                        className="flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0"
                        onClick={() => {
                          setImeMode((cur) => {
                            const next: RdImeMode = cur === "local" ? "remote" : "local";
                            writeRdInputPreference("imeMode", next);
                            return next;
                          });
                        }}
                      >
                        <span className="flex flex-col">
                          <span className="font-medium">{tr("IME mode", "입력기(IME) 모드")}</span>
                          <span data-testid="rd-ime-mode-label" className="text-[12px] text-foreground/75 md:text-[10.5px]">
                            {imeMode === "local"
                              ? tr("Local IME (Unicode)", "로컬 입력기 (유니코드)")
                              : tr("Remote IME (Raw keys)", "원격 입력기 (원시 키)")}
                          </span>
                        </span>
                      </button>
                    </div>
                    <div className="my-2 h-px bg-border" />
                    <div className="px-1.5 pb-1.5 text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                      {tr("Send key chord", "키 조합 보내기")}
                    </div>
                    <div className="grid grid-cols-2 gap-1 px-0.5">
                      {SPECIAL_KEY_ITEMS.map((item) => {
                        const isSas = item.action === "ctrlAltDel";
                        return (
                          <button
                            key={item.action}
                            type="button"
                            data-testid={`rd-key-${item.action}`}
                            className={cn(
                              "flex min-h-9 items-center rounded-md border border-border/80 bg-background px-2 py-1.5 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0 md:text-[11.5px]",
                              isSas ? "col-span-2 justify-between gap-2" : "justify-center text-center",
                            )}
                            onClick={() => handleSendSpecialKey(item.action, item.label)}
                          >
                            <span className="truncate">{item.label}</span>
                            {item.hint ? (
                              <span className="shrink-0 rounded border border-border bg-muted/70 px-1.5 py-0.5 font-mono text-[12px] font-medium leading-none text-foreground/80 md:text-[10px]">
                                {item.hint}
                              </span>
                            ) : null}
                          </button>
                        );
                      })}
                    </div>
                    <div className="my-2 h-px bg-border" />
                    <div className="space-y-1.5 px-1 pb-0.5">
                      <span className="block text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                        {tr("Unicode / IME input", "유니코드 / 입력기 입력")}
                      </span>
                      <div className="flex items-center gap-1.5">
                        <Input
                          type="text"
                          data-testid="rd-ime-input"
                          aria-label={tr("Type Unicode or IME text", "유니코드 또는 입력기 텍스트 입력")}
                          placeholder={tr("Unicode / IME…", "유니코드 / 입력기…")}
                          value={imeDraft}
                          onChange={(event) => setImeDraft(event.target.value)}
                          onKeyDown={(event) => {
                            if (event.key === "Enter" && !event.nativeEvent.isComposing && imeDraft) {
                              event.preventDefault();
                              handleSendUnicodeText(imeDraft);
                            }
                          }}
                          className="h-9 text-[12px] md:h-7"
                        />
                        <Button
                          type="button"
                          size="sm"
                          className="h-9 px-2.5 text-[12px] md:h-7 md:text-[11.5px]"
                          data-testid="rd-ime-send"
                          disabled={!imeDraft}
                          onClick={() => handleSendUnicodeText(imeDraft)}
                        >
                          {tr("Send", "보내기")}
                        </Button>
                      </div>
                    </div>
                  </div>
                ) : null}
              </div>

              <div className="relative">
                <button
                  type="button"
                  data-testid="rd-quality-trigger"
                  aria-label={tr("View and quality settings", "화면 및 화질 설정")}
                  aria-expanded={openMenu === "quality"}
                  disabled={!isConnected}
                  title={tr("Scale & stream quality", "화면 배율 및 스트림 화질")}
                  className={toolbarBtn(openMenu === "quality")}
                  onClick={(event) => toggleMenu("quality", event.currentTarget)}
                >
                  <SlidersHorizontal className="size-3.5" aria-hidden />
                  <span className="hidden lg:inline">
                    {fitMode === "fit" ? tr("Fit", "맞춤") : fitMode === "stretch" ? tr("Stretch", "늘리기") : "1:1"}
                  </span>
                </button>
                {openMenu === "quality" ? (
                  <div
                    data-testid="rd-quality-menu"
                    data-menu-vertical={menuPlacement.vertical}
                    data-menu-horizontal={menuPlacement.horizontal}
                    className={cn(
                      "absolute z-40 max-h-[min(65vh,calc(100vh-8rem))] w-72 overflow-y-auto rounded-xl border border-border bg-popover p-2 text-popover-foreground shadow-elevation-4 scrollbar-sleek animate-enter motion-reduce:animate-none",
                      menuPositionClass,
                    )}
                  >
                    <div className="px-2 pb-1 pt-0.5 text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                      {tr("View scale", "화면 배율")}
                    </div>
                    <div className="space-y-0.5">
                      <button
                        type="button"
                        data-testid="rd-scale-fit"
                        className={cn(
                          "flex min-h-9 w-full items-center justify-between rounded-md px-2 py-1.5 text-left text-[12px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0",
                          fitMode === "fit"
                            ? "bg-accent/60 font-medium text-foreground"
                            : "text-foreground/90 hover:bg-surface-hover",
                        )}
                        onClick={() => changePresentation("fit")}
                      >
                        <span>{tr("Fit to pane", "창에 맞추기")}</span>
                        {fitMode === "fit" ? <Check className="size-3.5 text-foreground" aria-hidden /> : null}
                      </button>
                      <button
                        type="button"
                        data-testid="rd-scale-actual"
                        className={cn(
                          "flex min-h-9 w-full items-center justify-between rounded-md px-2 py-1.5 text-left text-[12px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0",
                          fitMode === "actual"
                            ? "bg-accent/60 font-medium text-foreground"
                            : "text-foreground/90 hover:bg-surface-hover",
                        )}
                        onClick={() => changePresentation("actual")}
                      >
                        <span>{tr("1:1 Actual size", "1:1 실제 크기")}</span>
                        {fitMode === "actual" ? <Check className="size-3.5 text-foreground" aria-hidden /> : null}
                      </button>
                      <button
                        type="button"
                        data-testid="rd-scale-stretch"
                        className={cn(
                          "flex min-h-9 w-full items-center justify-between rounded-md px-2 py-1.5 text-left text-[12px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0",
                          fitMode === "stretch"
                            ? "bg-accent/60 font-medium text-foreground"
                            : "text-foreground/90 hover:bg-surface-hover",
                        )}
                        onClick={() => changePresentation("stretch")}
                      >
                        <span>{tr("Stretch", "늘리기")}</span>
                        {fitMode === "stretch" ? <Check aria-hidden="true" className="size-3.5 text-foreground" /> : null}
                      </button>
                    </div>

                    <div className="my-2 h-px bg-border" />
                    <div className="px-2 pb-1 text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                      {tr("Stream quality", "스트림 화질")}
                    </div>
                    <div className="space-y-0.5">
                      {RD_QUALITY_PRESETS.map((preset) => {
                        const selected = qualityPreset === preset.id;
                        return (
                          <button
                            key={preset.id}
                            type="button"
                            data-testid={`rd-quality-${preset.id}`}
                            disabled={!meta?.supportsStreamOptions}
                            title={!meta?.supportsStreamOptions ? tr("This host does not support stream quality changes", "이 호스트는 스트림 화질 변경을 지원하지 않습니다") : undefined}
                            className={cn(
                              "flex min-h-9 w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50 md:min-h-0",
                              selected
                                ? "bg-accent/60 text-foreground"
                                : "text-foreground/90 hover:bg-surface-hover",
                            )}
                            onClick={() => {
                              handleSelectQuality(preset.id);
                              setOpenMenu(null);
                            }}
                          >
                            <span className="flex min-w-0 flex-col">
                              <span className="font-medium leading-tight">{preset.label}</span>
                              <span className="text-[12px] leading-snug text-foreground/75 md:text-[10.5px]">{preset.description}</span>
                            </span>
                            {selected ? <Check className="size-3.5 shrink-0 text-foreground" aria-hidden /> : null}
                          </button>
                        );
                      })}
                    </div>

                    <div className="my-2 h-px bg-border" />
                    <fieldset disabled={!meta?.supportsStreamOptions} className="space-y-2.5 px-2 py-1 text-[12px] disabled:opacity-50">
                      <legend className="text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
                        {tr("Stream settings", "스트림 설정")}
                      </legend>
                      <label className="flex items-center justify-between gap-2 text-[12px] font-medium text-foreground md:text-[11.5px]">
                        <span>{tr("Frame rate", "프레임 속도")}</span>
                        <span className="relative">
                          <select
                            aria-label={tr("Stream frame rate", "스트림 프레임 속도")}
                            className="h-9 appearance-none rounded-md border border-input bg-background px-2.5 pr-7 text-[12px] font-medium tabular-nums text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-7 md:text-[11.5px]"
                            value={meta?.targetFps ?? 60}
                            onChange={(event) => changeStreamSetting({ fps: Number(event.target.value) })}
                          >
                            {[30, 60, 120].map((fps) => <option key={fps} value={fps}>{fps} fps</option>)}
                            {meta?.targetFps && ![30, 60, 120].includes(meta.targetFps) ? <option value={meta.targetFps}>{meta.targetFps} fps</option> : null}
                          </select>
                          <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-2 top-1/2 size-3 -translate-y-1/2 text-foreground/70" />
                        </span>
                      </label>
                      <div role="group" aria-label={tr("Bitrate ceiling", "최대 비트레이트")} className="space-y-1.5">
                        <p className="text-[12px] font-medium text-foreground/80 md:text-[11.5px]">{tr("Bitrate ceiling", "최대 비트레이트")}</p>
                        <div className="grid grid-cols-2 gap-1.5">
                          {[8, 25, 50, 100].map((mbps) => (
                            <Button
                              key={mbps}
                              type="button"
                              size="sm"
                              variant="outline"
                              className="h-9 w-full justify-center rounded-md px-2 font-mono text-[12px] font-medium tabular-nums text-foreground md:h-7 md:text-[11px]"
                              onClick={() => changeStreamSetting({ bitrate: mbps * 1_000_000 })}
                            >
                              {mbps} Mbps
                            </Button>
                          ))}
                        </div>
                      </div>
                    </fieldset>

                    <div className="my-2 h-px bg-border" />
                    <button
                      type="button"
                      data-testid="rd-request-keyframe"
                      className="flex min-h-9 w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:min-h-0"
                      onClick={handleRefreshFrame}
                    >
                      <RefreshCw className="size-3.5 text-foreground/80" aria-hidden />
                      <span>{tr("Refresh keyframe", "화면 새로 고침")}</span>
                    </button>
                  </div>
                ) : null}
              </div>

              <div className="relative">
                <button
                  type="button"
                  data-testid="rd-clipboard-trigger"
                  aria-label={tr("Clipboard sync", "클립보드 동기화")}
                  aria-expanded={openMenu === "clipboard"}
                  disabled={!isConnected}
                  title={clipboardAllowed ? tr("Clipboard sync", "클립보드 동기화") : tr("Clipboard disabled by host", "호스트에서 클립보드가 꺼져 있음")}
                  className={toolbarBtn(openMenu === "clipboard")}
                  onClick={(event) => {
                    setHasUnreadClipboard(false);
                    toggleMenu("clipboard", event.currentTarget);
                  }}
                >
                  <span className="relative inline-flex">
                    <Clipboard className="size-3.5" aria-hidden />
                    {hasUnreadClipboard ? (
                      <span
                        data-testid="rd-clipboard-unread"
                        className="absolute -right-0.5 -top-0.5 size-1.5 rounded-full bg-status-success"
                      />
                    ) : null}
                  </span>
                </button>
                {openMenu === "clipboard" ? (
                  <div
                    data-testid="rd-clipboard-menu"
                    data-menu-vertical={menuPlacement.vertical}
                    data-menu-horizontal={menuPlacement.horizontal}
                    className={cn(
                      "absolute z-40 max-h-[min(65vh,calc(100vh-8rem))] w-72 overflow-y-auto rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-elevation-4 scrollbar-sleek animate-enter motion-reduce:animate-none",
                      menuPositionClass,
                    )}
                  >
                    <div className="mb-2.5 flex items-center justify-between">
                      <span className="text-[12px] font-semibold text-foreground">{tr("Clipboard", "클립보드")}</span>
                      {!clipboardAllowed ? (
                        <span className="text-[12px] font-medium text-foreground/75 md:text-[11px]">{tr("Disabled on host", "호스트에서 꺼짐")}</span>
                      ) : null}
                    </div>
                    <div className="flex flex-col gap-2">
                      <div className="grid grid-cols-2 gap-1.5">
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          data-testid="rd-clipboard-send-local"
                          disabled={!clipboardAllowed}
                          className="h-9 justify-center gap-1.5 px-2 text-[12px] md:h-7 md:text-[11.5px]"
                          onClick={handleSendLocalClipboard}
                        >
                          <Clipboard className="size-3.5" aria-hidden="true" />
                          {tr("Send text", "텍스트 보내기")}
                        </Button>
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          data-testid="rd-clipboard-send-image"
                          disabled={!clipboardAllowed}
                          className="h-9 justify-center gap-1.5 px-2 text-[12px] md:h-7 md:text-[11.5px]"
                          onClick={() => handleSendLocalClipboardImage()}
                        >
                          <ImageIcon className="size-3.5" aria-hidden="true" />
                          {tr("Send image", "이미지 보내기")}
                        </Button>
                      </div>
                      <div className="flex items-center gap-1.5">
                        <Input
                          type="text"
                          data-testid="rd-clipboard-input"
                          aria-label={tr("Text to send to remote clipboard", "원격 클립보드로 보낼 텍스트")}
                          placeholder={tr("Paste text/image or type…", "텍스트·이미지를 붙여넣거나 입력…")}
                          disabled={!clipboardAllowed}
                          value={clipboardDraft}
                          onChange={(event) => setClipboardDraft(event.target.value)}
                          onKeyDown={(event) => {
                            if (event.key === "Enter" && clipboardDraft.trim()) {
                              event.preventDefault();
                              handleSendClipboardText(clipboardDraft);
                            }
                          }}
                          className="h-9 text-[12px] md:h-7"
                        />
                        <Button
                          type="button"
                          size="sm"
                          className="h-9 px-2.5 text-[12px] md:h-7 md:text-[11.5px]"
                          data-testid="rd-clipboard-send-text"
                          disabled={!clipboardAllowed || !clipboardDraft}
                          onClick={() => handleSendClipboardText(clipboardDraft)}
                        >
                          {tr("Send", "보내기")}
                        </Button>
                      </div>
                      {remoteClipboardImage !== null ? (
                        <div className="rounded-lg border border-border/80 bg-background/85 p-2.5">
                          <div className="mb-1.5 flex items-center justify-between gap-2">
                            <span className="text-[12px] font-medium text-foreground/75 md:text-[11px]">
                              {tr(`Remote image (${formatByteSize(remoteClipboardImage.bytes)})`, `원격 이미지 (${formatByteSize(remoteClipboardImage.bytes)})`)}
                            </span>
                            <button
                              type="button"
                              data-testid="rd-clipboard-copy-remote-image"
                              className="inline-flex h-9 items-center rounded-md border border-border bg-popover px-2 text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-6 md:text-[10.5px]"
                              onClick={handleCopyRemoteClipboardImage}
                            >
                              {tr("Copy image", "이미지 복사")}
                            </button>
                          </div>
                          {remoteClipboardImage.url ? (
                            <img
                              src={remoteClipboardImage.url}
                              alt={tr("Remote clipboard preview", "원격 클립보드 미리보기")}
                              data-testid="rd-clipboard-remote-image-preview"
                              className="max-h-28 w-full rounded border border-border object-contain"
                            />
                          ) : (
                            <p
                              data-testid="rd-clipboard-remote-image-preview"
                              className="text-[12px] text-foreground/75 md:text-[11px]"
                            >
                              {tr(`PNG image ready (${formatByteSize(remoteClipboardImage.bytes)})`, `PNG 이미지 준비됨 (${formatByteSize(remoteClipboardImage.bytes)})`)}
                            </p>
                          )}
                        </div>
                      ) : null}
                      {remoteClipboard !== null ? (
                        <div className="rounded-lg border border-border/80 bg-background/85 p-2.5">
                          <div className="mb-1.5 flex items-center justify-between gap-2">
                            <span className="text-[12px] font-medium text-foreground/75 md:text-[11px]">{tr("From remote", "원격에서 받음")}</span>
                            <button
                              type="button"
                              data-testid="rd-clipboard-copy-remote"
                              className="inline-flex h-9 items-center rounded-md border border-border bg-popover px-2 text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-6 md:text-[10.5px]"
                              onClick={handleCopyRemoteClipboard}
                            >
                              {tr("Copy", "복사")}
                            </button>
                          </div>
                          <p
                            data-testid="rd-clipboard-remote-preview"
                            className="max-h-20 overflow-auto whitespace-pre-wrap break-words font-mono text-[12px] text-foreground md:text-[11px]"
                          >
                            {remoteClipboard}
                          </p>
                        </div>
                      ) : null}
                    </div>
                  </div>
                ) : null}
              </div>

              <div className="relative">
                <input
                  ref={fileInputRef}
                  type="file"
                  multiple
                  data-testid="rd-files-input"
                  aria-label={tr("Choose files to upload", "업로드할 파일 선택")}
                  className="hidden"
                  onChange={handleFileInputChange}
                />
                <button
                  type="button"
                  data-testid="rd-files-trigger"
                  aria-label={tr("File transfer", "파일 전송")}
                  aria-expanded={openMenu === "files"}
                  disabled={!isConnected}
                  title={tr("Upload or download files", "파일 업로드 또는 다운로드")}
                  className={toolbarBtn(openMenu === "files")}
                  onClick={(event) => toggleMenu("files", event.currentTarget)}
                >
                  <FolderUp className="size-3.5" aria-hidden />
                  <span className="hidden lg:inline">{tr("Files", "파일")}</span>
                </button>
                {openMenu === "files" ? (
                  <div
                    data-testid="rd-files-menu"
                    data-menu-vertical={menuPlacement.vertical}
                    data-menu-horizontal={menuPlacement.horizontal}
                    className={cn(
                      "absolute z-40 max-h-[min(65vh,calc(100vh-8rem))] w-80 overflow-y-auto rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-elevation-4 scrollbar-sleek animate-enter motion-reduce:animate-none",
                      menuPositionClass,
                    )}
                  >
                    <div className="mb-2.5 flex items-center justify-between gap-2">
                      <span className="text-[12px] font-semibold text-foreground">{tr("File transfer", "파일 전송")}</span>
                      {transferBusy ? (
                        <span className="text-[12px] font-medium text-foreground/75 md:text-[11px]">{tr("Transferring…", "전송 중…")}</span>
                      ) : null}
                    </div>
                    <div className="space-y-3">
                      <div className="space-y-2 rounded-lg border border-dashed border-border bg-background/75 p-2.5 text-center">
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          data-testid="rd-files-upload-btn"
                          disabled={transferBusy}
                          className="h-9 w-full justify-center gap-1.5 text-[12px] md:h-7 md:text-[11.5px]"
                          onClick={() => fileInputRef.current?.click()}
                        >
                          <Upload className="size-3.5" aria-hidden="true" />
                          {tr("Choose files to upload", "업로드할 파일 선택")}
                        </Button>
                        <p className="text-[12px] leading-snug text-foreground/75 md:text-[11px]">
                          {tr("Or drag and drop files anywhere onto the remote desktop.", "또는 파일을 원격 데스크톱 화면에 끌어다 놓으세요.")}
                        </p>
                      </div>

                      <div className="h-px bg-border" />

                      <div className="space-y-1.5">
                        <span className="block text-[12px] font-semibold text-foreground/80 md:text-[11px]">
                          {tr("Download from remote", "원격에서 다운로드")}
                        </span>
                        <div className="flex items-center gap-1.5">
                          <Input
                            type="text"
                            data-testid="rd-files-download-input"
                            aria-label={tr("Remote file path to download", "다운로드할 원격 파일 경로")}
                            placeholder="~/Downloads/file.txt"
                            disabled={transferBusy}
                            value={downloadPathDraft}
                            onChange={(event) => setDownloadPathDraft(event.target.value)}
                            onKeyDown={(event) => {
                              if (event.key === "Enter" && downloadPathDraft.trim()) {
                                event.preventDefault();
                                handleDownloadRemoteFile();
                              }
                            }}
                            className="h-9 font-mono text-[12px] md:h-7 md:text-[11.5px]"
                          />
                          <Button
                            type="button"
                            size="sm"
                            className="h-9 gap-1 px-2.5 text-[12px] md:h-7 md:text-[11.5px]"
                            data-testid="rd-files-download-btn"
                            disabled={transferBusy || !downloadPathDraft.trim()}
                            onClick={handleDownloadRemoteFile}
                          >
                            <Download className="size-3" aria-hidden="true" />
                            {tr("Get", "받기")}
                          </Button>
                        </div>
                      </div>

                      {fileTransfers.length > 0 ? (
                        <>
                          <div className="h-px bg-border" />
                          <ul
                            data-testid="rd-files-history"
                            aria-label={tr("Recent file transfers", "최근 파일 전송")}
                            className="max-h-36 space-y-1.5 overflow-y-auto scrollbar-sleek"
                          >
                            {fileTransfers.map((item) => (
                              <li
                                key={item.id}
                                className="rounded-lg border border-border/80 bg-background/85 px-2.5 py-2 text-[12px] md:text-[11px]"
                              >
                                <div className="flex items-center justify-between gap-2">
                                  <span className="inline-flex min-w-0 items-center gap-1.5 font-medium text-foreground">
                                    {item.direction === "upload" ? (
                                      <Upload className="size-3 shrink-0 text-foreground/75" aria-hidden="true" />
                                    ) : (
                                      <Download className="size-3 shrink-0 text-foreground/75" aria-hidden="true" />
                                    )}
                                    <span className="truncate">{item.name}</span>
                                  </span>
                                  <span className="shrink-0 font-mono tabular-nums text-foreground/75">
                                    {formatByteSize(item.bytes)}
                                  </span>
                                </div>
                                <div className="mt-1 flex items-center justify-between gap-2">
                                  <span className="truncate font-mono text-foreground/75" title={item.path}>
                                    {item.path}
                                  </span>
                                  <button
                                    type="button"
                                    className="inline-flex h-9 shrink-0 items-center rounded border border-border bg-popover px-2 text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-5 md:px-1.5 md:text-[10.5px]"
                                    onClick={() => {
                                      void rdWriteLocalClipboard(item.path).then(
                                        () => showNotice("info", tr("Copied file path", "파일 경로를 복사했습니다")),
                                        () => undefined,
                                      );
                                    }}
                                  >
                                    {tr("Copy path", "경로 복사")}
                                  </button>
                                </div>
                              </li>
                            ))}
                          </ul>
                        </>
                      ) : null}
                    </div>
                  </div>
                ) : null}
              </div>

              <span className="mx-1 h-4 w-px bg-border" aria-hidden />

              <button
                type="button"
                data-testid="rd-audio-toggle"
                aria-label={audioMuted ? tr("Unmute remote audio", "원격 오디오 음소거 해제") : tr("Mute remote audio", "원격 오디오 음소거")}
                aria-pressed={audioMuted}
                disabled={!isConnected}
                title={audioMuted ? tr("Unmute remote audio", "원격 오디오 음소거 해제") : tr("Mute remote audio", "원격 오디오 음소거")}
                className={toolbarBtn(audioMuted)}
                onClick={handleToggleAudio}
              >
                {audioMuted ? <VolumeX className="size-3.5" aria-hidden /> : <Volume2 className="size-3.5" aria-hidden />}
              </button>

              <RdMicButton
                rdSessionId={rdSessionId}
                connected={isConnected}
                className={cn(toolbarBtn(false), "justify-center px-0")}
                onError={showMicError}
              />

              <button
                type="button"
                data-testid="rd-fullscreen-toggle"
                aria-label={isFullscreen ? tr("Exit fullscreen", "전체 화면 종료") : tr("Enter fullscreen", "전체 화면")}
                aria-pressed={isFullscreen}
                title={isFullscreen ? tr("Exit fullscreen (Ctrl+Shift+Alt+F)", "전체 화면 종료 (Ctrl+Shift+Alt+F)") : tr("Fullscreen", "전체 화면")}
                className={toolbarBtn(isFullscreen)}
                onClick={handleToggleFullscreen}
              >
                {isFullscreen ? <Minimize2 className="size-3.5" aria-hidden /> : <Maximize2 className="size-3.5" aria-hidden />}
              </button>

              <button
                type="button"
                data-testid="rd-controls-minimize"
                aria-label={tr("Minimize session controls", "세션 제어 최소화")}
                title={tr("Minimize controls", "제어 막대 최소화")}
                disabled={showOverlay}
                className={toolbarBtn(false)}
                onClick={handleMinimizeControls}
              >
                <ChevronUp className="size-3.5" aria-hidden />
              </button>

              <span className="mx-1 h-4 w-px bg-border" aria-hidden />

              <button
                type="button"
                data-testid="rd-reconnect-btn"
                aria-label={tr("Reconnect remote desktop", "원격 데스크톱 다시 연결")}
                title={tr("Reconnect", "다시 연결")}
                className={toolbarBtn(false)}
                onClick={handleReconnect}
              >
                <RefreshCw className="size-3.5" aria-hidden />
              </button>

              {!canRetry ? (
                <button
                  type="button"
                  data-testid="rd-disconnect-btn"
                  aria-label={tr("Disconnect remote desktop", "원격 데스크톱 연결 끊기")}
                  title={tr("Disconnect", "연결 끊기")}
                  className="inline-flex h-9 min-w-9 items-center justify-center gap-1 rounded-md px-2 text-[12px] font-medium text-foreground/80 transition-colors hover:bg-destructive/15 hover:text-destructive focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-7 md:min-w-0 md:text-[11.5px]"
                  onClick={() => {
                    if (isConnected) { releasePressedKeys(); exitPointerLock(); setConfirmDisconnect(true); }
                    else handleDisconnect();
                  }}
                >
                  <Power className="size-3.5" aria-hidden />
                  <span className="hidden sm:inline">{tr("Disconnect", "연결 끊기")}</span>
                </button>
              ) : null}
            </div>
          </div>

          <div
            hidden={!detailsOpen}
            data-testid="rd-session-details"
            className="relative z-20 max-h-[calc(100vh-24rem)] shrink-0 overflow-y-auto scrollbar-sleek rounded-b-xl border-t border-border bg-popover px-3.5 py-3 md:max-h-none md:overflow-visible"
          >
            <h2 className="mb-2 text-[12px] font-semibold uppercase tracking-[0.06em] text-foreground/75 md:text-[10.5px]">
              {tr("Session details", "세션 세부 설정")}
            </h2>
            <RemoteDesktopToolbar
              rdSessionId={rdSessionId}
              connected={isConnected}
              playoutMode={playoutMode}
              scaleMode={scaleMode}
              audioMuted={audioMuted}
              audioVolume={audioVolume}
              statsOpen={statsOpen}
              pointerLocked={pointerLocked}
              refreshHz={refreshHz}
              onPlayoutModeChange={changePlayoutMode}
              onScaleModeChange={changeScaleMode}
              onAudioChange={changeAudio}
              onToggleStats={toggleStats}
              onTogglePointerLock={togglePointerLock}
            />
            <div className="mt-2.5 grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-6">
              <label className="flex flex-col gap-1 text-[12px] font-medium text-foreground/80 md:text-[11px]">
                <span>{tr("Cursor", "커서")}</span>
                <span className="relative">
                  <select
                    aria-label={tr("Cursor presentation", "커서 표시 방식")}
                    value={cursorMode}
                    onChange={(event) => setCursorMode(event.target.value as typeof cursorMode)}
                    className={detailSelectClass}
                  >
                    <option value="local">{tr("Local", "로컬")}</option>
                    <option value="remote">{tr("Remote", "원격")}</option>
                    <option value="hidden">{tr("Hidden", "숨김")}</option>
                  </select>
                  <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-2 top-1/2 size-3.5 -translate-y-1/2 text-foreground/70" />
                </span>
              </label>

              <label className="flex flex-col gap-1 text-[12px] font-medium text-foreground/80 md:text-[11px]">
                <span>{tr("Scroll", "스크롤")}</span>
                <span className="relative">
                  <select
                    aria-label={tr("Scroll sensitivity", "스크롤 감도")}
                    value={scrollSensitivity}
                    onChange={(event) => setScrollSensitivity(Number(event.target.value))}
                    className={detailSelectClass}
                  >
                    {[0.25, 0.5, 1, 2, 4].map((value) => <option key={value} value={value}>{value}x</option>)}
                  </select>
                  <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-2 top-1/2 size-3.5 -translate-y-1/2 text-foreground/70" />
                </span>
              </label>

              <label className="flex flex-col gap-1 text-[12px] font-medium text-foreground/80 md:text-[11px]">
                <span>{tr("Codec", "코덱")}</span>
                <span className="relative">
                  <select
                    aria-label={tr("Stream codec", "스트림 코덱")}
                    disabled={!isConnected || !meta?.supportsStreamOptions}
                    defaultValue="auto"
                    onChange={(event) => {
                      if (!rdSessionId) return;
                      void rdSetOptions(rdSessionId, { codec: event.target.value as "auto" | "h264" | "hevc" }).catch((error: unknown) =>
                        showNotice("error", rdUserErrorText(error, tr("Couldn't change the video codec.", "비디오 코덱을 변경하지 못했습니다."))),
                      );
                    }}
                    className={detailSelectClass}
                  >
                    <option value="auto">{tr("Auto", "자동")}</option>
                    <option value="h264">H.264</option>
                    <option value="hevc">HEVC</option>
                  </select>
                  <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-2 top-1/2 size-3.5 -translate-y-1/2 text-foreground/70" />
                </span>
              </label>

              <label className="flex flex-col gap-1 text-[12px] font-medium text-foreground/80 md:text-[11px]">
                <span>{tr("Audio output", "오디오 출력")}</span>
                <span className="relative">
                  <select
                    aria-label={tr("Audio output device", "오디오 출력 장치")}
                    value={selectedAudioDevice}
                    disabled={!isConnected || audioDevices.length === 0}
                    onChange={(event) => {
                      const nextDevice = event.target.value;
                      if (!rdSessionId) return;
                      void rdSetAudioDevice(rdSessionId, nextDevice || null).then(
                        () => setSelectedAudioDevice(nextDevice),
                        (error: unknown) =>
                          showNotice("error", rdUserErrorText(error, tr("Couldn't switch the audio output.", "오디오 출력을 변경하지 못했습니다."))),
                      );
                    }}
                    className={detailSelectClass}
                  >
                    <option value="">{tr("System default", "시스템 기본값")}</option>
                    {audioDevices.map((device) => (
                      <option key={device.name} value={device.name}>
                        {device.isDefault ? tr(`${device.name} (Default)`, `${device.name} (기본)`) : device.name}
                      </option>
                    ))}
                  </select>
                  <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-2 top-1/2 size-3.5 -translate-y-1/2 text-foreground/70" />
                </span>
              </label>

              <RdMicDeviceSelect
                rdSessionId={rdSessionId}
                connected={isConnected}
                open={detailsOpen}
                className={detailSelectClass}
                onError={showMicError}
              />

              <div className="flex flex-col justify-end">
                <label
                  className={cn(
                    "relative flex h-9 cursor-pointer select-none items-center gap-2 rounded-md border border-input bg-background px-2.5 text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover md:h-7 md:text-[11.5px]",
                    !isConnected && "cursor-not-allowed opacity-50",
                  )}
                >
                  <input
                    type="checkbox"
                    aria-label={tr("Share clipboard", "클립보드 공유")}
                    checked={clipboardEnabled}
                    disabled={!isConnected}
                    onChange={(event) => {
                      const enabled = event.target.checked;
                      if (!rdSessionId) return;
                      void rdSetOptions(rdSessionId, { clipboardEnabled: enabled }).then(
                        () => setClipboardEnabled(enabled),
                        (error: unknown) =>
                          showNotice("error", rdUserErrorText(error, tr("Couldn't update clipboard sharing.", "클립보드 공유 설정을 변경하지 못했습니다."))),
                      );
                    }}
                    className="peer sr-only"
                  />
                  <span
                    aria-hidden="true"
                    className="flex size-4 shrink-0 items-center justify-center rounded border border-input bg-popover text-transparent transition-colors peer-checked:border-primary peer-checked:bg-primary peer-checked:text-primary-foreground peer-focus-visible:ring-1 peer-focus-visible:ring-ring"
                  >
                    <Check className="size-3 stroke-[2.5]" />
                  </span>
                  <span className="truncate">{tr("Share clipboard", "클립보드 공유")}</span>
                </label>
              </div>
            </div>
          </div>
        </div>
      </div>

      <div
        ref={containerRef}
        className={
          fitMode === "actual"
            ? "relative flex min-h-0 min-w-0 flex-1 overflow-auto"
            : "relative flex min-h-0 min-w-0 flex-1 items-center justify-center overflow-hidden"
        }
      >
        <textarea
          ref={imeProxyRef}
          data-testid="remote-desktop-ime-proxy"
          data-rd-capture-keys={capturingKeys ? "true" : "false"}
          aria-label={tr(`Keyboard input for ${label}`, `${label} 키보드 입력`)}
          tabIndex={-1}
          autoComplete="off"
          autoCorrect="off"
          autoCapitalize="off"
          spellCheck={false}
          className="pointer-events-none absolute left-0 top-0 h-px w-px resize-none overflow-hidden border-0 p-0 opacity-0"
          onKeyDown={(event) => handleKey(event, true)}
          onKeyUp={(event) => handleKey(event, false)}
          onCompositionStart={handleCompositionStart}
          onCompositionUpdate={handleCompositionUpdate}
          onCompositionEnd={handleCompositionEnd}
          onChange={handleImeProxyChange}
          onPaste={handleImeProxyPaste}
          onFocus={() => setInputFocused(true)}
          onBlur={handleInputBlur}
        />
        <canvas
          ref={canvasRef}
          tabIndex={0}
          role="img"
          aria-label={tr(`Remote desktop of ${label}`, `${label} 원격 데스크톱`)}
          data-testid="remote-desktop-canvas"
          data-rd-capture-keys={capturingKeys ? "true" : "false"}
          data-rd-fit-mode={fitMode}
          className={
            fitMode === "actual"
              ? "shrink-0 touch-none outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring"
              : cn("h-full w-full touch-none outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring", fitMode === "stretch" ? "object-fill" : "object-contain")
          }
          style={{
            pointerEvents: occluded || !visible ? "none" : undefined,
            visibility: canvasVisible ? "visible" : "hidden",
            cursor: pointerLocked ? undefined : cursorMode === "hidden" ? "none" : cursorMode === "local" ? "default" : remoteCursor,
            ...(fitMode === "actual" && frameSize
              ? { width: `${frameSize.width}px`, height: `${frameSize.height}px` }
              : {}),
          }}
          onPointerDown={handlePointerDown}
          onPointerUp={handlePointerUp}
          onPointerCancel={handlePointerUp}
          onPointerMove={handlePointerMove}
          onContextMenu={(event) => event.preventDefault()}
          onKeyDown={(event) => handleKey(event, true)}
          onKeyUp={(event) => handleKey(event, false)}
          onCompositionStart={handleCompositionStart}
          onCompositionUpdate={handleCompositionUpdate}
          onCompositionEnd={handleCompositionEnd}
          onFocus={() => { setInputFocused(true); if (inputEnabled && !pointerLocked) focusRemoteInput(); }}
          onBlur={handleInputBlur}
        />
        {preeditText.length > 0 ? (
          <div
            data-testid="rd-ime-preedit"
            aria-live="polite"
            className="pointer-events-none absolute bottom-4 left-1/2 z-30 -translate-x-1/2 rounded-md border border-border bg-popover px-2.5 py-1 text-[13px] font-medium text-popover-foreground shadow-elevation-3"
          >
            {preeditText}
          </div>
        ) : null}
        {fileDragActive ? (
          <div
            data-testid="rd-file-drop-overlay"
            className="pointer-events-none absolute inset-4 z-30 flex flex-col items-center justify-center gap-2 rounded-2xl border border-dashed border-border bg-popover p-6 text-center shadow-elevation-4"
          >
            <Upload aria-hidden="true" className="size-7 text-foreground" />
            <p className="text-[14px] font-semibold text-foreground">
              {tr(`Drop files to upload to ${label}`, `${label}에 업로드할 파일을 여기에 놓으세요`)}
            </p>
            <p className="text-[12px] text-foreground/75">
              {tr("Files are uploaded securely to the remote host's temporary paste folder.", "파일은 원격 호스트의 임시 붙여넣기 폴더에 안전하게 업로드됩니다.")}
            </p>
          </div>
        ) : null}
        <RemoteDesktopStatsOverlay
          rdSessionId={rdSessionId}
          open={statsOpen}
          visible={surfaceVisible}
          className={detailsOpen ? "hidden md:block" : undefined}
        />
        {renderError ? (
          <div className="absolute bottom-4 left-4 z-20 flex items-center gap-3 rounded-lg border border-border bg-popover px-3.5 py-2.5 shadow-elevation-3">
            <ErrorNote error={renderError} className="text-[12.5px]" />
            <Button type="button" size="sm" variant="outline" className="h-9 shrink-0 text-[12px] md:h-7 md:text-[11px]" onClick={() => { setRenderError(null); handleRefreshFrame(); }}>
              {tr("Retry video", "화면 다시 시도")}
            </Button>
          </div>
        ) : null}
        {showOverlay ? (
          <div
            data-testid="remote-desktop-overlay"
            data-scrim={scrim ? "true" : "false"}
            className={cn(
              "absolute inset-0 z-30 flex flex-col items-center justify-center p-6 text-center bg-background/95",
              scrim && "bg-background/95 backdrop-blur-sm",
            )}
          >
            <div className="flex w-full max-w-sm flex-col items-center gap-3.5 rounded-2xl border border-border bg-panel p-6 shadow-elevation-4">
              {isReconnecting ? (
                <>
                  <span className="flex size-12 items-center justify-center rounded-xl border border-border bg-background">
                    <LoaderCircle aria-hidden="true" className="size-6 animate-spin text-primary motion-reduce:animate-none" />
                  </span>
                  <p
                    role="status"
                    data-testid="remote-desktop-status"
                    className="max-w-xs text-[20px] font-semibold leading-snug tracking-tight text-foreground"
                  >
                    {reconnectingText()}
                  </p>
                </>
              ) : (
                <>
                  <span className="flex size-12 items-center justify-center rounded-xl border border-border bg-background">
                    {isErrorOverlay ? (
                      <AlertCircle aria-hidden="true" className="size-6 text-destructive" />
                    ) : canRetry ? (
                      <Monitor aria-hidden="true" className="size-6 text-foreground/75" />
                    ) : (
                      <LoaderCircle aria-hidden="true" className="size-6 animate-spin text-primary motion-reduce:animate-none" />
                    )}
                  </span>

                  <div className="space-y-1">
                    <p className="text-[12px] font-medium text-foreground/75">{label}</p>
                    {isErrorOverlay ? (
                      <ErrorNote
                        error={rdPlainError(
                          session?.error ?? { code: "RD_CONNECT_FAILED", message: "" },
                          tr("Couldn't connect to the remote desktop.", "원격 데스크톱에 연결하지 못했습니다."),
                        )}
                        data-testid="remote-desktop-status"
                        className="max-w-xs text-[15px] font-semibold leading-snug tracking-tight"
                      />
                    ) : (
                      <p
                        role="status"
                        data-testid="remote-desktop-status"
                        className={cn("max-w-xs text-[20px] font-semibold leading-snug tracking-tight", statusColor)}
                      >
                        {statusText}
                      </p>
                    )}
                  </div>

                  {!canRetry ? (
                    <>
                      <p className="text-[12.5px] text-foreground/75">
                        {waitingForVideo
                          ? tr("Connected. Waiting for the first frame.", "연결되었습니다. 첫 화면을 기다리는 중입니다.")
                          : tr("Establishing a secure session", "보안 세션을 설정하는 중입니다")}
                      </p>
                      <ol aria-label={tr("Connection progress", "연결 진행 상태")} className="flex items-center text-[12px] md:text-[11.5px]">
                        <li
                          aria-current={!waitingForVideo ? "step" : undefined}
                          className={cn(
                            "inline-flex items-center gap-1 rounded-full border px-3 py-1 font-medium",
                            waitingForVideo
                              ? "border-status-success-border/40 bg-status-success-container text-status-success-on"
                              : "border-border bg-accent text-foreground",
                          )}
                        >
                          {waitingForVideo ? <Check aria-hidden="true" className="size-3" /> : null}
                          {tr("Connect", "연결")}
                        </li>
                        <li
                          aria-hidden="true"
                          className={cn(
                            "h-px w-6 shrink-0 transition-colors",
                            waitingForVideo ? "bg-status-success-border/60" : "bg-border",
                          )}
                        />
                        <li
                          aria-current={waitingForVideo ? "step" : undefined}
                          className={cn(
                            "inline-flex items-center gap-1 rounded-full border px-3 py-1 font-medium",
                            waitingForVideo
                              ? "border-border bg-accent text-foreground"
                              : "border-border bg-background text-foreground/75",
                          )}
                        >
                          {tr("First frame", "첫 화면")}
                        </li>
                      </ol>
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="mt-1 h-9 px-4 text-[12px] md:h-8"
                        data-testid="rd-cancel-connect"
                        onClick={handleDisconnect}
                      >
                        {tr("Cancel", "취소")}
                      </Button>
                    </>
                  ) : null}

                  {canRetry ? (
                    <Button
                      type="button"
                      size="sm"
                      variant="default"
                      className="pointer-events-auto mt-1 h-9 px-4 text-[12px] md:h-8"
                      onClick={handleReconnect}
                    >
                      {tr("Reconnect", "다시 연결")}
                    </Button>
                  ) : null}
                </>
              )}
            </div>
          </div>
        ) : null}
      </div>

      {/* In flow, not over the video: off macOS the native video window covers its whole box. */}
      {status === "connected" && (meta?.inputUnavailable || meta?.inputAllowed === false) ? (
        <div
          role="status"
          data-testid="rd-view-only"
          data-reason={meta.inputUnavailable ? "unavailable" : "not-allowed"}
          className="shrink-0 border-t border-border/60 bg-background px-3 py-1.5 text-center text-[12.5px] leading-snug text-foreground"
        >
          {meta.inputUnavailable
            ? tr(
                "View only: this machine cannot accept keyboard or mouse input. Check remote desktop hosting on that machine, then reconnect.",
                "보기 전용: 이 컴퓨터는 키보드나 마우스 입력을 받을 수 없습니다. 해당 컴퓨터의 원격 데스크톱 설정을 확인한 뒤 다시 연결하세요.",
              )
            : tr(
                "View only: keyboard and mouse control is not allowed on this connection.",
                "보기 전용: 이 연결에서는 키보드와 마우스 제어가 허용되지 않습니다.",
              )}
        </div>
      ) : null}
    </div>
  );
}
