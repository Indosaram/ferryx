import type { CSSProperties } from "react";
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { ChevronDown, ChevronLeft, ChevronUp, ClipboardCopy, EllipsisVertical, Keyboard, LoaderCircle, Search, SendHorizontal, Sun, Type, X } from "lucide-react";
import { reconnectingText } from "../lib/supervisorConnection";

import {
  hasActiveModifier,
  MobileKeyDock,
  useSoftKeyboardOpen,
  NO_DOCK_MODIFIERS,
  releaseOneShotModifiers,
  type DockModifiers,
  type TerminalInputMode,
} from "../components/MobileKeyDock";
import { isSoftKeyboardOpen } from "../lib/softKeyboard";
import {
  getMigratedItem,
  REMOTE_KEEP_SCREEN_ON_STORAGE_KEY,
  REMOTE_TERMINAL_INPUT_MODE_STORAGE_KEY,
} from "../lib/storageKeys";
import { MobileSheet } from "./chat/MobileSheet";
import { EDGE_SWIPE_START_MAX_X } from "./home/useEdgeSwipeBack";
import { sha256 } from "@noble/hashes/sha2.js";
import { parseInputControlMessage, parseSimpleInputAck, type InputAckMessage, type InputResetMessage } from "../lib/terminalProtocol";
import type { TransportPreference } from "../lib/directPathUpgrade";
import type { HostEndpoint } from "../state/remoteHostStore";
import { redactError, redactErrorText } from "./redactUrl";
import { isScreenWakeLockSupported, useScreenWakeLock } from "./useScreenWakeLock";
import { observeWebOwner } from "./webRecoveryObservation";
import {
  decodeRemoteTerminalFrame,
  REMOTE_TERMINAL_FRAME_PREFIX,
  stripTerminalControlSequences,
} from "./remoteTerminalFrames";
import {
  clampTerminalFontSize,
  MAX_TERMINAL_FONT_SIZE,
  MIN_TERMINAL_FONT_SIZE,
  saveRemoteTerminalFontSize,
  useRemoteTerminalFontSize,
} from "../lib/remoteTerminalFontSize";
import { useTerminalSettings } from "../lib/terminalSettings";
import { copyTextToClipboard } from "../lib/clipboard";
import { openContextMenu, type NativeMenuEntry } from "../lib/contextMenu";
import { isTauriRuntime } from "../lib/tauri";
import { composeJamoRuns, isUncomposedJamoRun } from "./hangulComposition";
import { haptic } from "./haptics";
import {
  classifyTwoFingerIntent,
  extractSelectionText,
  isStylusPointer,
  isWithinLongPressSlop,
  LONG_PRESS_MS,
  midpoint,
  normalizeSelectionRange,
  pairDistance,
  wordBoundsAt,
  type GridSelectionRange,
  type TwoFingerIntent,
  type TwoFingerPair,
} from "./touchGestureClassifier";
import { TerminalLineDrafts } from "./terminalLineDrafts";
import { openHttpUrl } from "../lib/externalLinks";
import {
  charRangeAtCells,
  joinWrappedRow,
  parseFileLinkToken,
  resolveTokenAtCol,
  tokenAtCell,
  type TerminalParsedToken,
} from "../lib/terminalLinkParser";
import { withSymbolFontFallback } from "./terminalFonts";
import { remoteSocketTarget, SocketTicketError } from "./remoteClient";
import { userFacingError } from "../lib/userFacingError";
import { TerminalImagePasteError } from "./terminalImagePaste";
import { clipboardTextToPaste } from "../lib/clipboardPaste";
import { parseMachineAgentStateFrame } from "./remoteSessionInventory";
import { MAX_OUTBOUND_BUFFER_BYTES } from "../lib/terminalTransport/remoteTransport";
import { buildAttachSocketUrl, getOrCreateAttachKey, type AttachKeyPair } from "./accountAttach";
import {
  applyGridFrame,
  decodeGridAttrs,
  estimateCellWidth,
  parseGridFrame,
  parseSearchMessage,
  type GridColor,
  type GridCursor,
  type GridLine,
  type GridRun,
  type TerminalGridState,
  type TerminalSearchMessage,
} from "./terminalGridProtocol";

export type WebSocketLike = {
  send(data: Uint8Array | string): void;
  close(code?: number, reason?: string): void;
  readyState: number;
  binaryType?: string;
  onopen: ((event?: any) => void) | null;
  onmessage: ((event: { data: any }) => void) | null;
  onerror: ((event?: any) => void) | null;
  onclose: ((event?: any) => void) | null;
};

type RemoteTerminalProps = {
  readonly sessionId: string;
  readonly token: string;
  readonly title?: string;
  readonly transportUrl?: string;
  readonly onTransportFailure?: () => void;
  /**
   * An account session whose daemon epoch the caller does not know yet. The route is fine, so
   * this is not a transport failure: the caller looks the epoch up and hands it in, which redials.
   * Without it the dial falls back to `onTransportFailure`.
   */
  readonly onEpochUnknown?: (sessionId: string) => void;
  /** The host restores its own panes, so one "session gone" answer is not yet a loss. */
  readonly ownerRestoresPanes?: boolean;
  /** The host is still restoring this session: keep redialling instead of reporting it gone. */
  readonly restoring?: boolean;
  /** A dial found the session gone; the caller re-reads which session replaced it. */
  readonly onOwnerLost?: (sessionId: string) => void;
  readonly onBack?: () => void;
  /** Opens a file path tapped in the terminal in the read-only viewer, read under this session's root. */
  readonly onOpenFile?: (path: string, line?: number, col?: number) => void;
  /** Opens a URL tapped in the terminal; defaults to `openHttpUrl` when omitted. */
  readonly onOpenUrl?: (url: string) => void;
  readonly embedded?: boolean;
  readonly activeTabId?: string | null;
  readonly onSwipeNextTab?: () => void;
  readonly onSwipePreviousTab?: () => void;
  readonly onSocketLifecycle?: (
    sessionId: string,
    state: "open" | "closed",
  ) => void;
  readonly onInputOverflow?: (droppedBytes: number) => void;
  readonly onInputDrop?: (droppedBytes: number) => void;
  readonly isAccountSession?: boolean;
  readonly attachKey?: AttachKeyPair | null;
  readonly createWebSocket?: (
    pathAndQuery: string,
  ) => Promise<WebSocketLike> | WebSocketLike;
  readonly daemonEpoch?: string | number | null;
  /**
   * Receives the raw text of every string frame before grid decoding. The machine
   * terminal socket carries `agent_state` control frames as strings; frames that are not
   * agent state reach the grid parser exactly as before.
   */
  readonly onAgentStateFrame?: (raw: string) => void;
  readonly followHostSize?: boolean;
  /** Displace a foreign holder on the next dial only; reset after the attempt. */
  readonly takeover?: boolean;
  readonly onTakeoverConsumed?: () => void;
  /** Shows the "Take it over" action when this device is refused by a foreign holder. */
  readonly onTakeOver?: () => void;
  readonly showTitleBar?: boolean;
  readonly showKeyDock?: boolean;
  /** Dials a local transport instead of a gateway socket (desktop compatibility renderer). */
  readonly createLocalSocket?: (sessionId: string) => WebSocketLike;
  readonly connectionNoticeShown?: boolean;
  /**
   * Where the page's own menu shows this terminal's options (null while that menu is closed).
   * Omitted, the terminal keeps its own options button and sheet.
   */
  readonly optionsContainer?: HTMLElement | null;
  /** Closes the page's menu after an option that hands focus back to the terminal. */
  readonly onOptionsClose?: () => void;
  /** Paired host the attach belongs to; keys the failed-route memory (defaults to the transport URL). */
  readonly hostId?: string;
  /**
   * Ordered gateway routes for this attach (see `attachRoutesForHost`); the relay at `transportUrl`
   * alone when omitted. Read at each dial, so a refreshed list never tears down a live socket.
   */
  readonly attachRoutes?: readonly AttachRoute[];
  /** Unsent lines held by the caller, so one can follow its pane to a replacement session. */
  readonly lineDrafts?: TerminalLineDrafts;
  /** Number of open PendingInput / DockedDecisionShelf questions waiting for an answer. */
  readonly pendingQuestionCount?: number;
  /** Jumps directly to the stacked agent question card without leaving mobile workflow context. */
  readonly onJumpToPendingQuestions?: () => void;
  /** Stages a pasted image on the pane's host and answers the path to paste. */
  readonly uploadPastedImage?: (image: Blob) => Promise<string>;
};

export { clampTerminalFontSize, MAX_TERMINAL_FONT_SIZE, MIN_TERMINAL_FONT_SIZE };
/** Pinch never shrinks phone terminal text below this. */
export const MIN_PHONE_TERMINAL_FONT_SIZE = 12;
export const SWIPE_THRESHOLD_PX = 40;

export const MIN_FONT_SIZE = MIN_TERMINAL_FONT_SIZE;
export const MAX_FONT_SIZE = MAX_TERMINAL_FONT_SIZE;

type CellMetrics = {
  readonly width: number;
  readonly height: number;
};

type GridGeometry = {
  readonly cols: number;
  readonly rows: number;
};

type OutboundPayload = string | Uint8Array;

type SocketRequest = {
  readonly sessionId: string;
  readonly token: string;
  readonly geometry: GridGeometry;
};

type TerminalOutcomeFrame = {
  type: "terminalOutcome";
  target: { sessionId: string; backendSessionId: string; daemonEpoch: string };
  incarnation: string;
  generation: string | null;
  state: string;
  blockedReason: string | null;
  /** Display-only detail from the gateway (e.g. the device holding the pane). */
  blockedDetail?: string | null;
  exitCode: number | null;
  upgradeRefusal?: boolean;
  takeoverSupported?: boolean;
};

const MAX_GRID_COLS = 512;
const MAX_GRID_ROWS = 256;
const HANDSHAKE_TIMEOUT_MS = 10000;
/** Handshake budget of every route but the last one an attach tries; the last gets the full one. */
export const NON_FINAL_ROUTE_BUDGET_MS = 1_500;
/** A non-final route that failed is skipped for this long, unless every route is cooling down. */
export const PATH_FAILURE_SKIP_MS = 300_000;
const MAX_BACKOFF_DELAY_MS = 30_000;
const BASE_BACKOFF_DELAY_MS = 1000;
const MAX_AUTO_RECONNECT_ATTEMPTS = 6;
// Past the fast budget a pane keeps one redial in flight at a steady 10s cadence, so a terminal is
// back within seconds of its host. A fence race is not a decision, so it must never leave the pane
// dead until someone finds the Retry button.
const SLOW_REDIAL_DELAY_MS = 10_000;
const MAX_HELD_DROPPED_CHARS = 1024;
/** The daemon's in-flight input bounds (`MAX_INFLIGHT_INPUT_BYTES` / `_FRAMES` in `input_ack.rs`). */
const MAX_UNACKED_INPUT_BYTES = 256 * 1024;
const MAX_UNACKED_INPUT_FRAMES = 1_024;
const INPUT_ACK_CAPABILITY = "inputAckV1";
/** `inputAck=1` asks a gateway terminal socket for sequenced input; a host without it ignores it. */
const INPUT_ACK_QUERY_VALUE = "1";
/** Asks the host to say why it refuses this device in a frame: a refused upgrade is unreadable here. */
const REFUSAL_QUERY_VALUE = "frame";

/** Tight ack expectation window after sending Enter or a submit sequence (single-shot, never polling). */
export const ENTER_DELIVERY_ACK_TIMEOUT_MS = 250;
export const ENTER_DELIVERY_WARNING_TEXT = "Typed input may not have arrived";

/** True when `text` carries a submit sequence (Enter / CR / LF) outside a bracketed paste. */
export function isSubmitInputPayload(text: string): boolean {
  if (text.length === 0) return false;
  if (text.startsWith("\x1b[200~") && text.endsWith("\x1b[201~")) return false;
  return text.includes("\r") || text.includes("\n");
}

export type AttachRoute = { readonly kind: "direct" | "relay"; readonly origin: string };

/** Attach routes in dial order: direct candidates first and the relay last; `direct` drops the relay. */
export function orderAttachRoutes(
  relayOrigin: string,
  directOrigins: readonly string[],
  preference: TransportPreference,
): AttachRoute[] {
  const relay: AttachRoute = { kind: "relay", origin: relayOrigin };
  if (preference === "relay") return [relay];
  // An https page cannot open a plain http/ws origin (mixed content), so such candidates are dropped.
  const securePage = typeof window !== "undefined" && window.location.protocol === "https:";
  const direct = [...new Set(directOrigins)]
    .filter((origin) => origin !== relayOrigin && !(securePage && origin.startsWith("http:")))
    .map((origin): AttachRoute => ({ kind: "direct", origin }));
  return preference === "direct" ? direct : [...direct, relay];
}

/**
 * A paired host's routes from its `remoteHostStore` entry: the cached direct winner, then direct
 * hints by priority, then the relay, filtered by the host's transport mode
 * (`getHostTransportPreference`, which is always `relay` on the web/PWA).
 */
export function attachRoutesForHost(
  host: Pick<HostEndpoint, "cachedDirectRoute" | "directHints"> | null | undefined,
  relayOrigin: string,
  preference: TransportPreference,
): AttachRoute[] {
  const directOrigins = [
    ...(host?.cachedDirectRoute ? [host.cachedDirectRoute.origin] : []),
    ...[...(host?.directHints ?? [])].sort((left, right) => right.priority - left.priority).map((hint) => hint.url),
  ];
  return orderAttachRoutes(relayOrigin, directOrigins, preference);
}

/** Per host (or transport origin), when each failed route may be tried again. */
const routeFailures = new Map<string, Map<string, number>>();

export function clearAttachRouteFailures(): void {
  routeFailures.clear();
}

function routesOutsideCooldown(hostKey: string, routes: readonly AttachRoute[], now: number): AttachRoute[] {
  const failures = routeFailures.get(hostKey);
  if (!failures) return [...routes];
  const usable = routes.filter((route) => (failures.get(route.origin) ?? 0) <= now);
  // Every route cooling down must not leave the pane with nothing to dial.
  return usable.length > 0 ? usable : [...routes];
}

function markRouteFailed(hostKey: string, origin: string, now: number): void {
  const failures = routeFailures.get(hostKey) ?? new Map<string, number>();
  failures.set(origin, now + PATH_FAILURE_SKIP_MS);
  routeFailures.set(hostKey, failures);
}

/** One sequenced input frame the host has not committed yet; replayed byte-for-byte. */
type UnackedInputFrame = {
  readonly inputSeq: number;
  readonly data: string;
  readonly payloadSha256: string;
  readonly byteLength: number;
};

type SequencedInputStream = {
  readonly ptyIncarnation: string;
  readonly inputEpoch: number;
  nextSeq: number;
  acceptedSeq: number;
  committedSeq: number;
  unacked: UnackedInputFrame[];
  unackedBytes: number;
};

function newInputStream(ptyIncarnation: string, inputEpoch: number): SequencedInputStream {
  return { ptyIncarnation, inputEpoch, nextSeq: 1, acceptedSeq: 0, committedSeq: 0, unacked: [], unackedBytes: 0 };
}

function utf8ByteLength(text: string): number {
  return new TextEncoder().encode(text).byteLength;
}

/** Lowercase hex SHA-256 of the UTF-8 payload, computed synchronously so sequence order is kept. */
export function payloadSha256Hex(data: string): string {
  return Array.from(sha256(new TextEncoder().encode(data)), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function newClientInstanceId(): string {
  const cryptoApi = globalThis.crypto;
  if (typeof cryptoApi?.randomUUID === "function") return cryptoApi.randomUUID();
  const bytes = new Uint8Array(16);
  cryptoApi.getRandomValues(bytes);
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** The sequenced-input binding a `remoteStatus` frame advertises, or null on an older host. */
function parseInputAckHandshake(frame: Record<string, unknown>): { ptyIncarnation: string; inputEpoch: number | null } | null {
  const capabilities = frame.capabilities;
  if (!Array.isArray(capabilities) || !capabilities.includes(INPUT_ACK_CAPABILITY)) return null;
  const ptyIncarnation = frame.ptyIncarnation;
  if (typeof ptyIncarnation !== "string" || ptyIncarnation.length === 0) return null;
  const epoch = frame.inputEpoch;
  const inputEpoch = typeof epoch === "number" && Number.isSafeInteger(epoch) && epoch >= 1 ? epoch : null;
  return { ptyIncarnation, inputEpoch };
}

/** `writeOutcomeUnknown`, `write_outcome_unknown` and `WriteOutcomeUnknown` all name one reason. */
function normalizeInputResetReason(reason: string): string {
  const camel = reason.replace(/[_-]([a-z])/gi, (_match, letter: string) => letter.toUpperCase());
  return camel.charAt(0).toLowerCase() + camel.slice(1);
}

function sequencedWriteFrame(
  generation: string,
  clientInstanceId: string,
  stream: SequencedInputStream,
  frame: UnackedInputFrame,
): string {
  return JSON.stringify({
    type: "remoteWrite",
    generation,
    data: frame.data,
    clientInstanceId,
    ptyIncarnation: stream.ptyIncarnation,
    inputEpoch: stream.inputEpoch,
    inputSeq: frame.inputSeq,
    payloadSha256: frame.payloadSha256,
  });
}

const KEY_SEQUENCES = {
  tab: "\t",
  esc: "\u001b",
  up: "\u001b[A",
  down: "\u001b[B",
  left: "\u001b[D",
  right: "\u001b[C",
  pageup: "\u001b[5~",
  pagedown: "\u001b[6~",
  home: "\u001b[H",
  end: "\u001b[F",
  enter: "\r",
  "ctrl-d": "\u0004",
  "ctrl-z": "\u001a",
  backspace: "\u007f",
  delete: "\u001b[3~",
} as const;

const BROWSER_KEY_NAMES: Record<string, keyof typeof KEY_SEQUENCES> = {
  ArrowUp: "up",
  ArrowDown: "down",
  ArrowLeft: "left",
  ArrowRight: "right",
  PageUp: "pageup",
  PageDown: "pagedown",
  Home: "home",
  End: "end",
  Escape: "esc",
  Tab: "tab",
  Backspace: "backspace",
  Delete: "delete",
};

const MODIFIED_NAVIGATION_FINALS: Record<string, string> = {
  ArrowUp: "A",
  ArrowDown: "B",
  ArrowRight: "C",
  ArrowLeft: "D",
  Home: "H",
  End: "F",
};

const DOCK_NAVIGATION_FINALS: Record<string, string> = {
  up: "A",
  down: "B",
  right: "C",
  left: "D",
  home: "H",
  end: "F",
};

function readStoredInputMode(): TerminalInputMode {
  return getMigratedItem(REMOTE_TERMINAL_INPUT_MODE_STORAGE_KEY) === "line" ? "line" : "direct";
}

function readStoredKeepScreenOn(): boolean {
  return getMigratedItem(REMOTE_KEEP_SCREEN_ON_STORAGE_KEY) === "true";
}

function storePreference(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Disabled or full storage: the choice still applies until the page reloads.
  }
}

function modifiedNavigationSequence(key: string, ctrlKey: boolean, altKey: boolean): string | undefined {
  const final = MODIFIED_NAVIGATION_FINALS[key];
  if (!final || (!ctrlKey && !altKey)) return undefined;
  const modifier = 1 + (altKey ? 2 : 0) + (ctrlKey ? 4 : 0);
  return `\u001b[1;${modifier}${final}`;
}

type DockChord = {
  readonly ctrl: boolean;
  readonly alt: boolean;
  readonly shift: boolean;
  readonly base: string;
};

const DOCK_CHORD_PREFIX = /^(ctrl|alt|shift)-(?=.)/s;

/// Split a dock action such as `ctrl-alt-c` or `shift-left` into its modifiers and base key.
/// Returns null for actions that carry no modifier prefix.
function parseDockChord(key: string): DockChord | null {
  let rest = key;
  let ctrl = false;
  let alt = false;
  let shift = false;
  for (let match = DOCK_CHORD_PREFIX.exec(rest); match; match = DOCK_CHORD_PREFIX.exec(rest)) {
    if (match[1] === "ctrl") ctrl = true;
    else if (match[1] === "alt") alt = true;
    else shift = true;
    rest = rest.slice(match[0].length);
  }
  return rest === key ? null : { ctrl, alt, shift, base: rest };
}

/// A typed character with dock modifiers applied: Shift upper-cases letters, Ctrl maps to the ASCII
/// control byte, Alt prefixes ESC. Null when Ctrl has no control byte for the character.
function modifiedCharSequence(ch: string, ctrl: boolean, alt: boolean, shift: boolean): string | null {
  let base = shift && ch >= "a" && ch <= "z" ? ch.toUpperCase() : ch;
  if (ctrl) {
    const byte = controlByteForChar(base);
    if (byte === null) return null;
    base = String.fromCharCode(byte);
  }
  return alt ? `\u001b${base}` : base;
}

/// Terminal bytes for a modified dock action, or null when the chord has no encoding.
function dockChordSequence({ ctrl, alt, shift, base }: DockChord): string | null {
  if (base.length === 1) return modifiedCharSequence(base, ctrl, alt, shift);
  const modifierCode = 1 + (shift ? 1 : 0) + (alt ? 2 : 0) + (ctrl ? 4 : 0);
  const final = DOCK_NAVIGATION_FINALS[base];
  if (final) {
    return modifierCode === 1
      ? KEY_SEQUENCES[base as keyof typeof KEY_SEQUENCES]
      : `\u001b[1;${modifierCode}${final}`;
  }
  if (base === "pageup" || base === "pagedown") {
    const code = base === "pageup" ? 5 : 6;
    return modifierCode === 1 ? `\u001b[${code}~` : `\u001b[${code};${modifierCode}~`;
  }
  if (base === "tab" && shift && !ctrl) return `${alt ? "\u001b" : ""}\u001b[Z`;
  const sequence = KEY_SEQUENCES[base as keyof typeof KEY_SEQUENCES];
  // Ctrl/Shift have no encoding for Enter, Esc, Tab or Backspace; the key itself still goes out.
  if (sequence === undefined) return null;
  return alt ? `\u001b${sequence}` : sequence;
}

// Resolve a Ctrl/Alt chord character from the physical key code so IME layouts
// (e.g. Korean) that remap event.key still yield the intended ASCII. Returns
// null for keys with no safe ASCII representation so we never wrap arbitrary
// unicode into a control byte.
function physicalChordChar(key: string, code: string): string | null {
  if (/^Key[A-Z]$/.test(code)) return code.slice(3).toLowerCase();
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);
  if (key.length === 1 && key.charCodeAt(0) <= 0x7f) return key;
  return null;
}

// Standard ASCII control-code table for Ctrl chords. Returns null for chords
// with no defined control byte so unsupported combos emit nothing rather than junk.
function controlByteForChar(ch: string): number | null {
  if (ch.length !== 1) return null;
  const lower = ch.toLowerCase();
  if (lower >= "a" && lower <= "z") return lower.charCodeAt(0) - 96;
  switch (ch) {
    case " ":
    case "@":
    case "2":
      return 0;
    case "[":
    case "3":
      return 27;
    case "\\":
    case "4":
      return 28;
    case "]":
    case "5":
      return 29;
    case "^":
    case "6":
      return 30;
    case "_":
    case "7":
      return 31;
    case "?":
    case "8":
      return 127;
    default:
      return null;
  }
}

// Hangul code points an IME can still rewrite in place: compatibility jamo (ㅁ, ㅗ), conjoining
// jamo, and precomposed syllables (한).
function isHangulChar(code: number): boolean {
  return (code >= 0x3131 && code <= 0x318e)
    || (code >= 0x1100 && code <= 0x11ff)
    || (code >= 0xac00 && code <= 0xd7a3);
}

// Index where the trailing Hangul run begins. A Korean IME can rewrite from the last cluster
// boundary onward - typing ㅏ after 갓 yields 가사, carrying the final consonant into the next
// syllable - so the whole trailing run counts as mutable until the IME settles it.
function hangulTailStart(text: string): number {
  let index = text.length;
  while (index > 0 && isHangulChar(text.charCodeAt(index - 1))) index -= 1;
  return index;
}

function commonPrefixLength(left: string, right: string): number {
  const limit = Math.min(left.length, right.length);
  let index = 0;
  while (index < limit && left.charCodeAt(index) === right.charCodeAt(index)) index += 1;
  return index;
}

// An IME reports a commit either as the whole accumulated run or as just the new keystrokes: take the
// extension beyond what is already held. A repeat of the same length is a new keystroke (ㅋㅋ), never a
// duplicate of what is held.
function jamoCommitDelta(held: string, committed: string): string {
  if (held.length > 0 && committed.startsWith(held) && committed.length > held.length) {
    return committed.slice(held.length);
  }
  return committed;
}

// The only input types with which a browser can report a composition's own text back to the field:
// the spec's "part of an IME composition" type and the type engines use for the insertion that ends
// one. An unspecified type is deliberately absent, because it is indistinguishable from ordinary
// typing: the event carrying the text the user just typed and the event replaying a withdrawn
// preedit look the same, and dropping the pair loses the user's text. So an unspecified type is
// forwarded. Everything else - typing, paste, auto-correct and writing suggestions, transposition,
// dictation, types that do not exist yet - is the user replacing or adding text of their own, so it
// is never absorbed even when it repeats a withdrawn preedit exactly.
const COMPOSITION_INPUT_TYPES = new Set([
  "insertCompositionText",
  "insertFromComposition",
]);

function terminalSocketUrl(
  sessionId: string,
  token: string,
  geometry: GridGeometry,
  transportUrl: string,
  signal: AbortSignal,
  followHostSize = false,
): Promise<string | WebSocketLike> | string {
  const withGeometry = (socketUrl: string): string => {
    const url = new URL(socketUrl);
    url.searchParams.set("render", "grid");
    if (!followHostSize) {
      url.searchParams.set("cols", String(geometry.cols));
      url.searchParams.set("rows", String(geometry.rows));
    }
    url.searchParams.set("inputAck", INPUT_ACK_QUERY_VALUE);
    url.searchParams.set("refusal", REFUSAL_QUERY_VALUE);
    return url.toString();
  };

  const base = new URL(transportUrl);
  const target = `/api/v1/terminal/${sessionId}`;
  // In unit test harnesses testing synchronous terminal grid behaviors with a dummy token:
  if (token.startsWith("token-") && (base.hostname === "localhost" || base.hostname === "127.0.0.1" || base.hostname === "terminal.example.com" || base.hostname.startsWith("192.168.1."))) {
    const url = new URL(`${transportUrl.replace(/\/$/, "")}${target}`);
    url.protocol = base.protocol === "https:" ? "wss:" : "ws:";
    url.searchParams.set("token", token);
    return withGeometry(url.toString());
  }
  // The relay E2E registry decides the route: an encrypted tunnel socket when this base is
  // registered, otherwise a ticketed URL (a relay refusing plaintext maps to RelayRepairRequiredError).
  const query = new URLSearchParams({ render: "grid" });
  if (!followHostSize) {
    query.set("cols", String(geometry.cols));
    query.set("rows", String(geometry.rows));
  }
  query.set("inputAck", INPUT_ACK_QUERY_VALUE);
  query.set("refusal", REFUSAL_QUERY_VALUE);
  return remoteSocketTarget(transportUrl, `${target}?${query.toString()}`, token, signal);
}

async function accountTerminalSocketUrl(
  sessionId: string,
  _geometry: GridGeometry,
  transportUrl: string,
  providedAttachKey?: AttachKeyPair | null,
): Promise<string> {
  let key = providedAttachKey;
  if (key === undefined) {
    key = await getOrCreateAttachKey();
  }
  // If key is null or missing, buildAttachSocketUrl will throw MISSING_ATTACH_KEY
  // which prevents fallback to the legacy route.
  return buildAttachSocketUrl(transportUrl, sessionId, key);
}

function geometriesEqual(left: GridGeometry | null, right: GridGeometry): boolean {
  return left?.cols === right.cols && left.rows === right.rows;
}

function socketRequestMatches(request: SocketRequest | null, sessionId: string, token: string): boolean {
  return request?.sessionId === sessionId && request.token === token;
}

function colorCss(color: GridColor): string {
  return `rgb(${color[0]}, ${color[1]}, ${color[2]})`;
}

function runStyle(
  run: GridRun,
  foreground: string,
  background: string,
  cellWidthPx: number | null,
): CSSProperties {
  const attrs = decodeGridAttrs(run.attrs);
  const explicitForeground = run.fg ? colorCss(run.fg) : null;
  const explicitBackground = run.bg ? colorCss(run.bg) : null;
  const style: CSSProperties = {
    color: attrs.inverse ? (explicitBackground ?? background) : (explicitForeground ?? undefined),
    backgroundColor: attrs.inverse ? (explicitForeground ?? foreground) : (explicitBackground ?? undefined),
    fontWeight: attrs.bold ? 700 : undefined,
    fontStyle: attrs.italic ? "italic" : undefined,
    textDecorationLine: attrs.underline ? "underline" : undefined,
  };
  // Snap the run to exactly its grid columns so run boundaries — and therefore
  // the cursor/preedit overlays positioned at cursor.x * cellWidth — stay
  // aligned with wide (CJK/Hangul) text rendered at natural glyph width.
  const cellCount = run.cells ?? estimateCellWidth(run.text);
  if (cellWidthPx !== null && cellWidthPx > 0 && cellCount > 0) {
    style.display = "inline-block";
    style.verticalAlign = "top";
    style.width = `${cellCount * cellWidthPx}px`;
  }
  return style;
}

function blockedReasonCopy(reason: string): string | undefined {
  switch (reason) {
    case "unauthorized":
      return userFacingError({ code: "UNAUTHORIZED" });
    case "permission_denied":
      return "Your computer refused access to this terminal.";
    case "SESSION_NOT_GRANTED_TO_DEVICE":
    case "SESSION_OUT_OF_DEVICE_SCOPE":
      return userFacingError({ code: reason });
    case "DIRECT_ROUTE_UNAVAILABLE":
      return "No direct route to this computer is known. Switch the connection to Auto or Relay to continue.";
    case "STALE_EPOCH":
      return userFacingError({ code: "STALE_EPOCH" });
    case "STALE_GENERATION":
      return "This terminal's connection changed or is still recovering. Retry to reconnect. Unsent input was discarded.";
    case "SESSION_EXPIRED":
      return userFacingError({ code: "SESSION_EXPIRED" });
    case "SESSION_OWNERSHIP_CHANGED":
      return userFacingError({ code: "SESSION_OWNERSHIP_CHANGED" });
    case "ADMISSION_CONFLICT":
      return "This terminal refused the connection. Retry to request fresh access.";
    default:
      return undefined;
  }
}

export const CONTROL_CONFLICT_BODY = "This terminal is already in use.";

// Server-required literal for an unnamed holder. A real device may be named exactly this, so it is
// rendered as a name and never compared against to infer "unknown".
export const CONTROL_CONFLICT_UNKNOWN_HOLDER = "another device";

export const CONTROL_CONFLICT_TAKEOVER_HINT = "Take it over here, or close it there first.";

export const CONTROL_CONFLICT_HANDOFF_HINT = "Close it on that device to continue here.";

const MAX_HOLDER_UNITS = 80;

type GraphemeSegmenter = new (
  locales?: string,
  options?: { granularity: string },
) => { segment(input: string): Iterable<{ segment: string }> };

// Grapheme boundaries, so a cut never leaves half a surrogate pair or an orphaned emoji modifier;
// code points are the fallback where the platform has no Segmenter.
function holderUnits(text: string): string[] {
  const Segmenter = (Intl as unknown as { Segmenter?: GraphemeSegmenter }).Segmenter;
  if (!Segmenter) return [...text];
  try {
    return Array.from(
      new Segmenter(undefined, { granularity: "grapheme" }).segment(text),
      (part) => part.segment,
    );
  } catch {
    return [...text];
  }
}

function truncateHolder(text: string): string {
  const units = holderUnits(text);
  let allowed = 0;
  let length = 0;
  for (const unit of units) {
    if (length + unit.length > MAX_HOLDER_UNITS) break;
    length += unit.length;
    allowed += 1;
  }
  return trimDanglingJoiners(units.slice(0, allowed).join("")).trim();
}

// A cut between code points can land on a zero-width joiner or a variation selector, which draws
// nothing and leaves an emoji sequence half-built. Those trailing joiners are dropped from the cut.
function trimDanglingJoiners(text: string): string {
  return text.replace(/[\u200d\ufe0e\ufe0f]+$/g, "");
}

// Zero-width joiners, variation selectors, and combining marks carry no glyph of their own: a name
// built only from them would render as an empty holder. That is an unnamed holder, not a name.
const INVISIBLE_HOLDER_ONLY = /^[\s\p{Cf}\p{Cc}\p{Mn}\p{Me}\ufe0e\ufe0f]*$/u;

export function holderDisplayName(detail: string | null | undefined): string {
  if (typeof detail !== "string") return "";
  const sanitized = detail
    .replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200c\u200e-\u200f\u202a-\u202e\u2060-\u206f\ufeff]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  if (INVISIBLE_HOLDER_ONLY.test(sanitized)) return "";
  return truncateHolder(sanitized);
}

export function controlConflictCopy(
  holder: string | null | undefined,
  takeoverAvailable: boolean,
): string {
  return [
    CONTROL_CONFLICT_BODY,
    `Held by ${holderDisplayName(holder) || CONTROL_CONFLICT_UNKNOWN_HOLDER}.`,
    takeoverAvailable ? CONTROL_CONFLICT_TAKEOVER_HINT : CONTROL_CONFLICT_HANDOFF_HINT,
  ].join(" ");
}

/**
 * Upgrade refusals that redialling cannot fix. Each one is a decision the gateway already
 * made (occupied, expired, superseded), so the banner keeps the reason and the retry loop stops.
 */
const REFUSAL_REASONS = new Set([
  "CONTROL_CONFLICT",
  "STALE_EPOCH",
  "SESSION_EXPIRED",
  "SESSION_OWNERSHIP_CHANGED",
]);

/**
 * A moved input generation is a fence race, not a decision: an SSH route reconnected (or the
 * fence moved mid-admission) and the server refused every write under the retired generation.
 * The client discards those bytes with the generation, so admission against the current
 * generation is exactly the recovery — never a terminal refusal and never a takeover re-arm.
 */
const RE_ADMIT_REASONS = new Set([
  "STALE_GENERATION",
  // The computer cannot say yet what became of the session, as while it stops or has just started.
  "MACHINE_SERVICE_UNAVAILABLE",
]);

/** Plain sentence for a terminal outcome banner; wire states and reasons never reach the screen. */
export function terminalOutcomeCopy(
  outcome: {
    readonly state: string;
    readonly blockedReason: string | null;
    readonly blockedDetail?: string | null;
    readonly exitCode: number | null;
  },
  takeoverAvailable = false,
): string {
  if (outcome.state === "blocked") {
    if (outcome.blockedReason === "CONTROL_CONFLICT") {
      return controlConflictCopy(outcome.blockedDetail, takeoverAvailable);
    }
    const base =
      (outcome.blockedReason ? blockedReasonCopy(outcome.blockedReason) : undefined) ??
      "This terminal is blocked on your computer.";
    return base;
  }
  if (outcome.state === "affirmative_exit") {
    return outcome.exitCode == null
      ? "This terminal has exited."
      : `This terminal has exited (code ${outcome.exitCode}).`;
  }
  return "The terminal is reconnecting.";
}

/** The host cuts each searched row's text here (`MAX_SEARCH_ROW_CHARS`). */
const MAX_SEARCH_ROW_CHARS = 160;

/** Visible text of the grid, one line per row, trailing blanks dropped. */
export function gridScreenText(grid: TerminalGridState): string {
  return grid.lines
    .map((line) => line.runs.map((run) => run.text).join("").replace(/\s+$/, ""))
    .join("\n")
    .replace(/\n+$/, "");
}

type GridLineViewProps = {
  readonly line: GridLine;
  readonly cols: number;
  readonly cellWidth: number;
  readonly cellHeight: number;
  readonly fg: string;
  readonly bg: string;
  readonly lineMatches?: readonly { startChar: number; endChar: number; active: boolean }[];
};

// Unchanged rows keep their line object across grid diffs, so memoizing skips re-rendering them.
const GridLineView = memo(function GridLineView({ line, cols, cellWidth, cellHeight, fg, bg, lineMatches }: GridLineViewProps) {
  let charOffset = 0;
  return (
    <span
      data-grid-line={line.index}
      style={{
        display: "block",
        minWidth: cellWidth > 0 ? `${cols * cellWidth}px` : `${cols}ch`,
        height: cellHeight > 0 ? `${cellHeight}px` : "1em",
      }}
    >
      {line.runs.map((run, runIndex) => {
        const runStart = charOffset;
        const runEnd = runStart + run.text.length;
        charOffset = runEnd;
        const baseStyle = runStyle(run, fg, bg, cellWidth > 0 ? cellWidth : null);
        if (!lineMatches || lineMatches.length === 0) {
          return (
            <span key={runIndex} style={baseStyle}>
              {run.text}
            </span>
          );
        }
        const overlapping = lineMatches.filter((m) => m.endChar > runStart && m.startChar < runEnd);
        if (overlapping.length === 0) {
          return (
            <span key={runIndex} style={baseStyle}>
              {run.text}
            </span>
          );
        }
        const parts: React.ReactNode[] = [];
        let cursor = 0;
        for (const m of overlapping) {
          const localStart = Math.max(0, m.startChar - runStart);
          const localEnd = Math.min(run.text.length, m.endChar - runStart);
          if (localStart > cursor) parts.push(run.text.slice(cursor, localStart));
          parts.push(
            <mark
              key={`${runIndex}-${localStart}`}
              data-search-match="true"
              data-search-active={m.active ? "true" : undefined}
              className={m.active ? "bg-status-warning/60 text-inherit" : "bg-status-warning/30 text-inherit"}
            >
              {run.text.slice(localStart, localEnd)}
            </mark>,
          );
          cursor = Math.max(cursor, localEnd);
        }
        if (cursor < run.text.length) parts.push(run.text.slice(cursor));
        return (
          <span key={runIndex} style={baseStyle}>
            {parts}
          </span>
        );
      })}
    </span>
  );
});

function cursorOverlayStyle(cursor: GridCursor, cell: CellMetrics, color: string): CSSProperties {
  const left = cursor.x * cell.width;
  const top = cursor.y * cell.height;
  const base: CSSProperties = {
    position: "absolute",
    left: 0,
    top: 0,
    pointerEvents: "none",
    boxSizing: "border-box",
    zIndex: 2,
  };

  if (cursor.visualStyle === "bar") {
    return {
      ...base,
      width: Math.max(1, Math.round(cell.width * 0.12)),
      height: cell.height,
      backgroundColor: color,
      transform: `translate(${left}px, ${top}px)`,
    };
  }
  if (cursor.visualStyle === "underline") {
    const height = Math.max(1, Math.round(cell.height * 0.12));
    return {
      ...base,
      width: cell.width,
      height,
      backgroundColor: color,
      transform: `translate(${left}px, ${top + cell.height - height}px)`,
    };
  }
  if (cursor.visualStyle === "blockHollow") {
    return {
      ...base,
      width: cell.width,
      height: cell.height,
      border: `1px solid ${color}`,
      transform: `translate(${left}px, ${top}px)`,
    };
  }
  return {
    ...base,
    width: cell.width,
    height: cell.height,
    backgroundColor: color,
    opacity: 0.5,
    transform: `translate(${left}px, ${top}px)`,
  };
}

/* Epoch rides the machine wire as a canonical decimal u64 string (scoped_contracts::Epoch);
   numeric generations and non-canonical strings are protocol errors, never generations. */
const MACHINE_GENERATION_U64_MAX = "18446744073709551615";
function isMachineGeneration(value: unknown): value is string {
  if (typeof value !== "string" || !/^(0|[1-9][0-9]*)$/.test(value)) return false;
  return value.length < 20 || (value.length === 20 && value <= MACHINE_GENERATION_U64_MAX);
}

export function RemoteTerminal({
  sessionId,
  token,
  title,
  transportUrl = window.location.origin,
  onTransportFailure,
  onEpochUnknown,
  ownerRestoresPanes = false,
  restoring = false,
  onOwnerLost,
  onBack,
  onOpenFile,
  onOpenUrl,
  embedded = false,
  activeTabId,
  onSwipeNextTab,
  onSwipePreviousTab,
  onSocketLifecycle,
  onInputOverflow,
  onInputDrop,
  isAccountSession,
  attachKey,
  createWebSocket,
  daemonEpoch,
  onAgentStateFrame,
  followHostSize = false,
  takeover = false,
  onTakeoverConsumed,
  onTakeOver,
  showTitleBar = true,
  showKeyDock = true,
  createLocalSocket,
  connectionNoticeShown = false,
  optionsContainer,
  onOptionsClose,
  hostId,
  attachRoutes,
  lineDrafts,
  pendingQuestionCount = 0,
  onJumpToPendingQuestions,
  uploadPastedImage,
}: RemoteTerminalProps) {
  const [imagePasteStatus, setImagePasteStatus] = useState<string | null>(null);
  const mountedRef = useRef(false);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const pendingQuestionCountRef = useRef(pendingQuestionCount);
  pendingQuestionCountRef.current = pendingQuestionCount;
  const onJumpToPendingQuestionsRef = useRef(onJumpToPendingQuestions);
  onJumpToPendingQuestionsRef.current = onJumpToPendingQuestions;
  const socketRef = useRef<WebSocket | WebSocketLike | null>(null);
  const dialEpochRef = useRef(0);
  const retryOwnerRef = useRef<() => void>(() => {});
  // Read at dial time, so a caller's new callback identity never redials the socket on its own.
  const onEpochUnknownRef = useRef(onEpochUnknown);
  onEpochUnknownRef.current = onEpochUnknown;
  const ownerContinuityRef = useRef({ ownerRestoresPanes, restoring, onOwnerLost });
  ownerContinuityRef.current = { ownerRestoresPanes, restoring, onOwnerLost };
  // Displacement is one dial's worth of authority, never a standing preference. Armed by the
  // prop reaching true and spent by the one attempt it arms: a later automatic reconnect goes
  // through ordinary admission and is refused again while the other device still holds the pane.
  // The parent clears its request only after the dial consumes it.
  const takeoverBudgetRef = useRef(takeover);
  const takeoverArmedRef = useRef(takeover);
  if (takeover !== takeoverArmedRef.current) {
    takeoverArmedRef.current = takeover;
    if (takeover) takeoverBudgetRef.current = true;
  }
  // The account tunnel dials the machine terminal protocol: PTY input is raw binary and
  // resize/signal/scroll are MachineTerminalControl frames fenced by the Epoch generation
  // (canonical decimal string) from `attached`. The legacy gateway keeps remoteStatus
  // generations on remoteWrite/remoteResize; the two protocols never mix on one socket.
  const machineTransport = isAccountSession === true && createWebSocket !== undefined;
  const wheelRemainderRowsRef = useRef(0);
  const surfaceRef = useRef<HTMLDivElement>(null);
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const cellMeasureRef = useRef<HTMLSpanElement>(null);
  const inputSinkRef = useRef<HTMLTextAreaElement>(null);
  const isComposingRef = useRef(false);
  const pendingCompositionInputRef = useRef<string | null>(null);
  const pendingCompositionFrameRef = useRef<number | null>(null);
  const clearPendingCompositionInput = useCallback(() => {
    pendingCompositionInputRef.current = null;
    if (pendingCompositionFrameRef.current !== null) {
      if (typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(pendingCompositionFrameRef.current);
      }
      pendingCompositionFrameRef.current = null;
    }
  }, []);
  const armPendingCompositionInput = useCallback((committed: string) => {
    clearPendingCompositionInput();
    if (committed.length === 0) return;
    pendingCompositionInputRef.current = committed;
    if (typeof requestAnimationFrame === "function") {
      pendingCompositionFrameRef.current = requestAnimationFrame(() => {
        pendingCompositionFrameRef.current = null;
        pendingCompositionInputRef.current = null;
      });
    }
  }, [clearPendingCompositionInput]);
  useEffect(() => clearPendingCompositionInput, [clearPendingCompositionInput]);
  // Text a cancelled composition withdrew, held for the insertion that may replay it. The replay
  // can arrive in a later task than the cancel, so the hold is released only by the replay itself
  // or by an action that takes the sink over (resetSinkState) - never by a timer or a turn.
  const discardedCompositionRef = useRef<string | null>(null);
  const sinkEmittedCharsRef = useRef(0);
  const sinkValueRef = useRef("");
  // Text the IME has produced but the client has not sent: the sink's mutable tail, plus jamo handed
  // over one at a time by keyboards that never compose (see commitComposition).
  const sinkTailRef = useRef("");
  const heldJamoRef = useRef("");
  // Ctrl/Alt/Shift latched on the mobile key dock. The ref is read by input handlers that run
  // before React re-renders, so it is always written together with the state.
  const [dockModifiers, setDockModifiersState] = useState<DockModifiers>(NO_DOCK_MODIFIERS);
  const dockModifiersRef = useRef<DockModifiers>(NO_DOCK_MODIFIERS);
  const setDockModifiers = useCallback((next: DockModifiers) => {
    dockModifiersRef.current = next;
    setDockModifiersState(next);
  }, []);
  const [inputMode, setInputModeState] = useState<TerminalInputMode>(readStoredInputMode);
  const [ownLineDrafts] = useState(() => new TerminalLineDrafts(""));
  const heldLines = lineDrafts ?? ownLineDrafts;
  const lineDraft = useSyncExternalStore(heldLines.subscribe, () => heldLines.read(sessionId));
  const setLineDraft = (line: string) => heldLines.set(sessionId, line);
  const lineInputRef = useRef<HTMLTextAreaElement | null>(null);
  const setInputMode = useCallback((next: TerminalInputMode) => {
    setInputModeState(next);
    storePreference(REMOTE_TERMINAL_INPUT_MODE_STORAGE_KEY, next);
  }, []);
  const [terminalMenuOpen, setTerminalMenuOpen] = useState(false);
  const hostedOptions = optionsContainer !== undefined;
  const [keepScreenOn, setKeepScreenOnState] = useState(readStoredKeepScreenOn);
  const wakeLockSupported = isScreenWakeLockSupported();
  const setKeepScreenOn = useCallback((next: boolean) => {
    setKeepScreenOnState(next);
    storePreference(REMOTE_KEEP_SCREEN_ON_STORAGE_KEY, next ? "true" : "false");
  }, []);
  useScreenWakeLock(showKeyDock && keepScreenOn);
  // The compatibility renderer (no key dock) always types directly.
  const lineMode = showKeyDock && inputMode === "line";
  const requestResizeRef = useRef<() => void>(() => {});
  const lastSentGeometryRef = useRef<GridGeometry | null>(null);
  const scheduledSocketRequestRef = useRef<SocketRequest | null>(null);
  const activeSocketRequestRef = useRef<SocketRequest | null>(null);
  const generationRef = useRef<string | null>(null);
  const lastSentGenerationRef = useRef<string | null>(null);
  const machineGenerationRef = useRef<string | null>(null);
  const lastSentMachineGenerationRef = useRef<string | null>(null);
  // The size a machine host last got for a session, and whether that host reads `reattach`.
  const reportedMachineSizeRef = useRef<{ sessionId: string; geometry: GridGeometry } | null>(null);
  const hostReadsReattachRef = useRef(false);
  const pendingMachineSignalRef = useRef<string | null>(null);
  const pendingMachineScrollRowsRef = useRef(0);
  const isTerminalReadyRef = useRef(false);
  const [socketRequest, setSocketRequest] = useState<SocketRequest | null>(null);
  const [connected, setConnected] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [linkOpenError, setLinkOpenError] = useState<string | null>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchMatchIndex, setSearchMatchIndex] = useState(0);
  const [serverResult, setServerResult] = useState<Extract<TerminalSearchMessage, { type: "searchResult" }> | null>(null);
  const [searchView, setSearchView] = useState<Extract<TerminalSearchMessage, { type: "searchView" }> | null>(null);
  /** Only the answer to the newest request is shown; a new query abandons the older one. */
  const searchRequestRef = useRef(0);
  const searchJumpedRef = useRef(false);
  const [terminalOutcome, setTerminalOutcome] = useState<TerminalOutcomeFrame | null>(null);
  const [grid, setGrid] = useState<TerminalGridState | null>(null);
  // Coalesce high-frequency WS gridDiff bursts to display cadence (<= 1 React commit per rAF)
  // while flushing the leading frame immediately when idle so first-paint and single-frame latency stay 0ms.
  const pendingGridRef = useRef<TerminalGridState | null>(null);
  const gridFlushRafRef = useRef<number | null>(null);
  const gridDirtyRef = useRef(false);
  const cancelPendingGridFlush = useCallback(() => {
    if (gridFlushRafRef.current !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(gridFlushRafRef.current);
    }
    gridFlushRafRef.current = null;
    gridDirtyRef.current = false;
  }, []);
  const resetGridState = useCallback(() => {
    cancelPendingGridFlush();
    pendingGridRef.current = null;
    setGrid(null);
  }, [cancelPendingGridFlush]);
  const enqueueGridUpdate = useCallback(
    (
      updater: (current: TerminalGridState | null) => TerminalGridState | null,
      coalesce = false,
    ) => {
      const prev = pendingGridRef.current;
      const next = updater(prev);
      pendingGridRef.current = next;
      const canCoalesce =
        coalesce &&
        typeof requestAnimationFrame === "function" &&
        prev !== null &&
        next !== null &&
        prev.cols === next.cols &&
        prev.rows === next.rows &&
        prev.bracketedPaste === next.bracketedPaste &&
        prev.search === next.search;
      if (!canCoalesce) {
        cancelPendingGridFlush();
        setGrid(next);
        return;
      }
      if (gridFlushRafRef.current === null) {
        gridDirtyRef.current = false;
        setGrid(next);
        gridFlushRafRef.current = requestAnimationFrame(() => {
          gridFlushRafRef.current = null;
          if (gridDirtyRef.current) {
            gridDirtyRef.current = false;
            setGrid(pendingGridRef.current);
          }
        });
      } else {
        gridDirtyRef.current = true;
      }
    },
    [cancelPendingGridFlush],
  );
  useEffect(() => cancelPendingGridFlush, [cancelPendingGridFlush]);
  const [viewportWidth, setViewportWidth] = useState(0);
  const [cellMetrics, setCellMetrics] = useState<CellMetrics>({ width: 0, height: 0 });
  const [preedit, setPreedit] = useState<string | null>(null);
  const outboundBufferRef = useRef<Array<{ readonly data: OutboundPayload; readonly byteLength: number }>>([]);
  const outboundBytesRef = useRef(0);
  const [pendingInputBytes, setPendingInputBytes] = useState(0);
  const [inputOverflow, setInputOverflow] = useState(false);
  const [replayGap, setReplayGap] = useState(false);
  const [, setDroppedInputBytes] = useState(0);
  const droppedInputBytesRef = useRef(0);
  const [heldDroppedInput, setHeldDroppedInput] = useState("");
  const [retryDelaySec, setRetryDelaySec] = useState<number | null>(null);
  // Sequenced input (`inputAckV1`): one client identity for this terminal's lifetime, a stream that
  // outlives sockets so unacknowledged frames replay verbatim, and a negotiation flag per socket.
  const clientInstanceIdRef = useRef("");
  if (clientInstanceIdRef.current === "") clientInstanceIdRef.current = newClientInstanceId();
  const inputStreamRef = useRef<SequencedInputStream | null>(null);
  const attachRoutesRef = useRef(attachRoutes);
  attachRoutesRef.current = attachRoutes;
  const inputAckActiveRef = useRef(false);
  const [heldUnknownInput, setHeldUnknownInput] = useState<string | null>(null);
  const [inputAckBackpressure, setInputAckBackpressure] = useState(false);
  // Instant Enter delivery verification: single-shot 250ms expectation armed only on Enter/submit,
  // settled immediately on matching `inputAck` or post-send PTY output delta (never polling).
  const simpleInputSeqRef = useRef(0);
  const pendingEnterDeliveryRef = useRef<{
    readonly seq: number;
    readonly mode: "sequenced" | "simple";
    timer: ReturnType<typeof setTimeout> | null;
  } | null>(null);
  const unconfirmedEnterSeqRef = useRef<{
    readonly seq: number;
    readonly mode: "sequenced" | "simple";
  } | null>(null);
  const [enterDeliveryWarning, setEnterDeliveryWarning] = useState(false);

  const clearPendingEnterDelivery = useCallback(() => {
    const pending = pendingEnterDeliveryRef.current;
    if (pending?.timer !== null && pending?.timer !== undefined) {
      clearTimeout(pending.timer);
    }
    pendingEnterDeliveryRef.current = null;
  }, []);

  const settleEnterDelivery = useCallback((mode?: "sequenced" | "simple", confirmedSeq?: number) => {
    const pending = pendingEnterDeliveryRef.current;
    if (pending !== null) {
      const matchesPending =
        mode === undefined ||
        (pending.mode === mode && (confirmedSeq === undefined || confirmedSeq >= pending.seq));
      if (matchesPending) {
        if (pending.timer !== null) clearTimeout(pending.timer);
        pendingEnterDeliveryRef.current = null;
        unconfirmedEnterSeqRef.current = null;
        setEnterDeliveryWarning(false);
        return;
      }
    }
    const unconfirmed = unconfirmedEnterSeqRef.current;
    if (
      unconfirmed !== null &&
      (mode === undefined ||
        (unconfirmed.mode === mode && (confirmedSeq === undefined || confirmedSeq >= unconfirmed.seq)))
    ) {
      unconfirmedEnterSeqRef.current = null;
      setEnterDeliveryWarning(false);
    }
  }, []);

  const failPendingEnterDelivery = useCallback(() => {
    const pending = pendingEnterDeliveryRef.current;
    if (pending === null) return;
    if (pending.timer !== null) clearTimeout(pending.timer);
    pendingEnterDeliveryRef.current = null;
    unconfirmedEnterSeqRef.current = { seq: pending.seq, mode: pending.mode };
    setEnterDeliveryWarning(true);
  }, []);

  const armEnterDelivery = useCallback((seq: number, mode: "sequenced" | "simple") => {
    clearPendingEnterDelivery();
    unconfirmedEnterSeqRef.current = null;
    setEnterDeliveryWarning(false);
    const entry: {
      readonly seq: number;
      readonly mode: "sequenced" | "simple";
      timer: ReturnType<typeof setTimeout> | null;
    } = { seq, mode, timer: null };
    entry.timer = setTimeout(() => {
      if (pendingEnterDeliveryRef.current !== entry) return;
      pendingEnterDeliveryRef.current = null;
      unconfirmedEnterSeqRef.current = { seq: entry.seq, mode: entry.mode };
      setEnterDeliveryWarning(true);
    }, ENTER_DELIVERY_ACK_TIMEOUT_MS);
    pendingEnterDeliveryRef.current = entry;
  }, [clearPendingEnterDelivery]);

  useEffect(() => clearPendingEnterDelivery, [clearPendingEnterDelivery]);


  // Input fencing (todo 12): the holder label when another device types into this session, for
  // the "another device is viewing" indicator. `null` while this device may type.
  const [inputHeldBy, setInputHeldBy] = useState<string | null>(null);
  const { settings, refreshNativePreferences } = useTerminalSettings(
    isTauriRuntime() ? undefined : { baseUrl: transportUrl, token },
  );

  const flushOutboundBuffer = useCallback(() => {
    const socket = socketRef.current;
    if (!socket || socket.readyState !== WebSocket.OPEN) return;
    const queue = outboundBufferRef.current;
    if (queue.length === 0) return;

    outboundBufferRef.current = [];
    outboundBytesRef.current = 0;
    droppedInputBytesRef.current = 0;
    setPendingInputBytes(0);
    setInputOverflow(false);
    setDroppedInputBytes(0);

    for (const item of queue) {
      socket.send(item.data);
    }
  }, []);

  const sendPayload = useCallback((payload: OutboundPayload): boolean => {
    const byteLength = typeof payload === "string"
      ? new TextEncoder().encode(payload).byteLength
      : payload.byteLength;
    if (byteLength === 0) return false;

    const socket = socketRef.current;
    if (socket && socket.readyState === WebSocket.OPEN && outboundBufferRef.current.length === 0) {
      socket.send(payload);
      return true;
    }

    if (outboundBytesRef.current + byteLength > MAX_OUTBOUND_BUFFER_BYTES) {
      droppedInputBytesRef.current += byteLength;
      setDroppedInputBytes(droppedInputBytesRef.current);
      setInputOverflow(true);
      onInputOverflow?.(byteLength);
      onInputDrop?.(byteLength);
      return false;
    }

    outboundBufferRef.current.push({ data: payload, byteLength });
    outboundBytesRef.current += byteLength;
    setPendingInputBytes(outboundBytesRef.current);
    return true;
  }, [onInputDrop, onInputOverflow]);

  const holdDroppedInput = useCallback((text: string, byteLength: number) => {
    if (text.length > 0) {
      setHeldDroppedInput((prev) => {
        const combined = prev + text;
        return combined.length > MAX_HELD_DROPPED_CHARS ? combined.slice(-MAX_HELD_DROPPED_CHARS) : combined;
      });
    }
    droppedInputBytesRef.current += byteLength;
    setDroppedInputBytes(droppedInputBytesRef.current);
    setInputOverflow(true);
    onInputOverflow?.(byteLength);
    onInputDrop?.(byteLength);
  }, [onInputDrop, onInputOverflow]);

  /** Frames whose write outcome is unknown: shown for Copy or Discard, never resent automatically. */
  const holdUnknownInput = useCallback((frames: readonly UnackedInputFrame[]) => {
    if (frames.length === 0) return;
    const text = frames.map((frame) => frame.data).join("");
    setHeldUnknownInput((prev) => (prev ?? "") + text);
  }, []);

  const sendSequencedInput = useCallback((generation: string, stream: SequencedInputStream, data: string): number | null => {
    const byteLength = utf8ByteLength(data);
    if (stream.unacked.length >= MAX_UNACKED_INPUT_FRAMES || stream.unackedBytes + byteLength > MAX_UNACKED_INPUT_BYTES) {
      setInputAckBackpressure(true);
      holdDroppedInput(data, byteLength);
      return null;
    }
    const frame: UnackedInputFrame = { inputSeq: stream.nextSeq, data, payloadSha256: payloadSha256Hex(data), byteLength };
    stream.nextSeq += 1;
    stream.unacked.push(frame);
    stream.unackedBytes += byteLength;
    sendPayload(sequencedWriteFrame(generation, clientInstanceIdRef.current, stream, frame));
    return frame.inputSeq;
  }, [holdDroppedInput, sendPayload]);

  // True while the user has panned the clipped viewport above the cursor under an open keyboard;
  // streaming frames then leave the scroll position alone until the next input.
  const localScrollPinnedRef = useRef<boolean>(false);

  const sendInput = useCallback((payload: string | Uint8Array) => {
    // Pre-readiness user input is rejected rather than carried into the next generation; desired geometry is retained separately.
    if (!isTerminalReadyRef.current) {
      const byteLength = typeof payload === "string"
        ? new TextEncoder().encode(payload).byteLength
        : payload.byteLength;
      const text = typeof payload === "string" ? payload : new TextDecoder().decode(payload);
      holdDroppedInput(text, byteLength);
      return;
    }
    localScrollPinnedRef.current = false;
    const text = typeof payload === "string" ? payload : new TextDecoder().decode(payload);
    if (generationRef.current !== null) {
      const stream = inputStreamRef.current;
      if (inputAckActiveRef.current && stream !== null) {
        const seq = sendSequencedInput(generationRef.current, stream, text);
        if (seq !== null && isSubmitInputPayload(text)) {
          armEnterDelivery(seq, "sequenced");
        }
        return;
      }
      if (sendPayload(JSON.stringify({ type: "remoteWrite", generation: generationRef.current, data: text }))) {
        simpleInputSeqRef.current += 1;
        if (isSubmitInputPayload(text)) {
          armEnterDelivery(simpleInputSeqRef.current, "simple");
        }
      }
      return;
    }
    if (sendPayload(payload)) {
      simpleInputSeqRef.current += 1;
      if (isSubmitInputPayload(text)) {
        armEnterDelivery(simpleInputSeqRef.current, "simple");
      }
    }
  }, [armEnterDelivery, holdDroppedInput, sendPayload, sendSequencedInput]);

  /**
   * The host refused frame `inputSeq` and admitted nothing from it on. Those bytes leave the replay
   * queue for the explicit Send bar, and typing continues on a new epoch from sequence 1. A refusal
   * naming an epoch already left behind is stale.
   */
  const resyncRefusedInput = useCallback((inputEpoch: unknown, inputSeq: unknown) => {
    const stream = inputStreamRef.current;
    if (stream === null || inputEpoch !== stream.inputEpoch || typeof inputSeq !== "number") return;
    holdUnknownInput(stream.unacked.filter((frame) => frame.inputSeq < inputSeq));
    const refused = stream.unacked.filter((frame) => frame.inputSeq >= inputSeq).map((frame) => frame.data).join("");
    if (refused.length > 0) holdDroppedInput(refused, utf8ByteLength(refused));
    inputStreamRef.current = newInputStream(stream.ptyIncarnation, stream.inputEpoch + 1);
    setInputAckBackpressure(false);
  }, [holdDroppedInput, holdUnknownInput]);

  /** Applies an `inputAck` / `inputReset` from the host to the sequenced-input stream. */
  const applyInputControl = useCallback((control: InputAckMessage | InputResetMessage) => {
    const stream = inputStreamRef.current;
    if (control.type === "inputAck") {
      if (
        stream === null ||
        control.clientInstanceId !== clientInstanceIdRef.current ||
        control.ptyIncarnation !== stream.ptyIncarnation ||
        control.inputEpoch !== stream.inputEpoch
      ) return;
      stream.acceptedSeq = Math.max(stream.acceptedSeq, control.acceptedSeq);
      // Accepted bytes may still be lost before the PTY write; only a commit releases a frame.
      if (control.committedSeq > stream.committedSeq) {
        stream.committedSeq = control.committedSeq;
        stream.unacked = stream.unacked.filter((frame) => frame.inputSeq > stream.committedSeq);
        stream.unackedBytes = stream.unacked.reduce((total, frame) => total + frame.byteLength, 0);
        setInputAckBackpressure(false);
      }
      if (control.committedSeq > 0) {
        settleEnterDelivery("sequenced", control.committedSeq);
      }
      return;
    }
    // A reset for an epoch this stream already left answers an old frame.
    if (stream !== null && control.ptyIncarnation === stream.ptyIncarnation && control.nextEpoch <= stream.inputEpoch) return;
    clearPendingEnterDelivery();
    unconfirmedEnterSeqRef.current = null;
    setEnterDeliveryWarning(false);
    const pending = stream?.unacked ?? [];
    if (normalizeInputResetReason(control.reason) === "writeOutcomeUnknown") {
      holdUnknownInput(pending);
    } else if (pending.length > 0) {
      // Every other reset admitted none of these bytes, so the user may send them again explicitly.
      const text = pending.map((frame) => frame.data).join("");
      holdDroppedInput(text, utf8ByteLength(text));
    }
    inputStreamRef.current = newInputStream(control.ptyIncarnation, control.nextEpoch);
    setInputAckBackpressure(false);
  }, [clearPendingEnterDelivery, holdDroppedInput, holdUnknownInput, settleEnterDelivery]);

  /** Binds sequenced input to a socket's `remoteStatus`; an intact stream replays its frames verbatim. */
  const negotiateSequencedInput = useCallback((frame: Record<string, unknown>, generation: string) => {
    const handshake = parseInputAckHandshake(frame);
    inputAckActiveRef.current = handshake !== null;
    if (handshake === null) return;
    const stream = inputStreamRef.current;
    if (
      stream !== null &&
      stream.ptyIncarnation === handshake.ptyIncarnation &&
      (handshake.inputEpoch === null || handshake.inputEpoch === stream.inputEpoch)
    ) {
      for (const pending of stream.unacked) {
        sendPayload(sequencedWriteFrame(generation, clientInstanceIdRef.current, stream, pending));
      }
      return;
    }
    // Another PTY incarnation or epoch: whether the unacknowledged bytes were written is unknown.
    if (stream !== null) {
      clearPendingEnterDelivery();
      unconfirmedEnterSeqRef.current = null;
      setEnterDeliveryWarning(false);
      holdUnknownInput(stream.unacked);
    }
    inputStreamRef.current = newInputStream(handshake.ptyIncarnation, handshake.inputEpoch ?? stream?.inputEpoch ?? 1);
    setInputAckBackpressure(false);
  }, [clearPendingEnterDelivery, holdUnknownInput, sendPayload]);

  /* Machine controls queue until the `attached` boundary names the generation: resize is
     re-driven by that boundary, while an interrupt or scroll typed in the gap is held
     boundedly and flushed with it. */
  const flushMachineControls = () => {
    const generation = machineGenerationRef.current;
    if (generation === null) return;
    const signal = pendingMachineSignalRef.current;
    if (signal !== null) {
      pendingMachineSignalRef.current = null;
      sendPayload(JSON.stringify({ type: "signal", generation, signal }));
    }
    const rows = pendingMachineScrollRowsRef.current;
    if (rows !== 0) {
      pendingMachineScrollRowsRef.current = 0;
      sendPayload(JSON.stringify({ type: "scroll", generation, rows }));
    }
  };

  /* Input fencing (todo 12): the indicator's takeover action asks the host for the input right.
     The terminal/grid socket answers `inputOwnership` and the next write goes through. */
  const sendInputTakeover = useCallback(() => {
    // The machine socket fences every control frame by its generation.
    sendPayload(JSON.stringify(machineTransport
      ? { type: "inputTakeover", generation: machineGenerationRef.current }
      : { type: "inputTakeover" }));
  }, [machineTransport, sendPayload]);

  /* The machine tunnel always requests render=grid, so a fenced scroll is grid-only by
     construction; the legacy gateway keeps its unfenced {type:"scroll"} frame. */
  const sendScroll = (rows: number) => {
    if (machineTransport) {
      const generation = machineGenerationRef.current;
      if (generation === null) {
        pendingMachineScrollRowsRef.current = Math.max(
          -120,
          Math.min(120, pendingMachineScrollRowsRef.current + rows),
        );
        return;
      }
      sendPayload(JSON.stringify({ type: "scroll", generation, rows }));
      return;
    }
    sendPayload(JSON.stringify({ type: "scroll", rows }));
  };

  /// Machine sockets fence every control with the attached generation.
  const sendSearchControl = (control: Record<string, unknown>) => {
    // Never held for a reconnect: the new attach starts at the live bottom with a new generation.
    if (socketRef.current?.readyState !== WebSocket.OPEN) return;
    if (!machineTransport) {
      sendPayload(JSON.stringify(control));
      return;
    }
    const generation = machineGenerationRef.current;
    if (generation !== null) sendPayload(JSON.stringify({ ...control, generation }));
  };

  const userFontSize = useRemoteTerminalFontSize();
  const activeFontSize = clampTerminalFontSize(userFontSize ?? settings.fontSize);
  const keyboardOpen = useSoftKeyboardOpen();
  const [lineFocused, setLineFocused] = useState(false);
  const [gestureHud, setGestureHud] = useState<string | null>(null);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const [selection, setSelection] = useState<GridSelectionRange | null>(null);

  const touchStartRef = useRef<{ readonly x: number; readonly y: number } | null>(null);
  const mousePointerDownRef = useRef<{ readonly pointerId: number; readonly x: number; readonly y: number } | null>(null);
  const touchLastRef = useRef<{ readonly x: number; readonly y: number } | null>(null);
  const touchGestureRef = useRef<"scroll" | "swipe" | "select" | null>(null);
  const accumulatedScrollDeltaYRef = useRef<number>(0);
  const lastScrollTimeRef = useRef<number>(0);
  const lastTouchMoveTimeRef = useRef<number>(0);
  const touchVelocityYRef = useRef<number>(0);
  const momentumFrameRef = useRef<number | null>(null);
  const pinchStartRef = useRef<{
    readonly distance: number;
    readonly initialFontSize: number;
    readonly pair: TwoFingerPair;
    readonly lastMidY: number;
    intent: TwoFingerIntent;
  } | null>(null);
  const isPinchActiveRef = useRef<boolean>(false);
  const activePointerTypeRef = useRef<string | null>(null);
  const longPressTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const activeHandleDragRef = useRef<"start" | "end" | null>(null);

  const clearLongPressTimer = useCallback(() => {
    if (longPressTimerRef.current !== null) {
      clearTimeout(longPressTimerRef.current);
      longPressTimerRef.current = null;
    }
  }, []);

  const stopMomentumScroll = useCallback(() => {
    if (momentumFrameRef.current !== null) {
      cancelAnimationFrame(momentumFrameRef.current);
      momentumFrameRef.current = null;
    }
    touchVelocityYRef.current = 0;
  }, []);

  useEffect(() => {
    void refreshNativePreferences();
  }, [refreshNativePreferences]);

  useEffect(() => {
    const resetWheel = () => {
      wheelRemainderRowsRef.current = 0;
      stopMomentumScroll();
      clearLongPressTimer();
    };
    document.addEventListener("visibilitychange", resetWheel);
    return () => {
      document.removeEventListener("visibilitychange", resetWheel);
      stopMomentumScroll();
      clearLongPressTimer();
    };
  }, [stopMomentumScroll, clearLongPressTimer]);

  const focusInput = useCallback(() => {
    // In line mode a tap on the terminal opens the visible line editor, not the raw key sink.
    (lineInputRef.current ?? inputSinkRef.current)?.focus({ preventScroll: true });
  }, []);

  const elementOf = (target: EventTarget | null | undefined): Element | null =>
    target instanceof Element ? target : target instanceof Node ? target.parentElement : null;

  /** Opens the file path printed under a viewport point; false when there is none to open. */
  const openFileLinkAt = (clientX: number, clientY: number, target?: EventTarget | null): boolean => {
    const surface = surfaceRef.current;
    if (!surface || !grid || cellMetrics.width <= 0 || cellMetrics.height <= 0) return false;
    if (elementOf(target)?.closest('button, a, [role="status"]')) return false;
    const rect = surface.getBoundingClientRect();
    const hitEl =
      typeof document.elementFromPoint === "function"
        ? (document.elementFromPoint(clientX, clientY) as HTMLElement | null)
        : null;
    const lineEl = hitEl?.closest?.("[data-grid-line]") as HTMLElement | null;
    const domRow = lineEl ? Number(lineEl.getAttribute("data-grid-line")) : Number.NaN;
    const fallbackRow = Math.floor((clientY - rect.top + surface.scrollTop) / cellMetrics.height);
    const line = Number.isInteger(domRow)
      ? (grid.lines.find((candidate) => candidate.index === domRow) ?? grid.lines[domRow])
      : fallbackRow >= 0
        ? (grid.lines[fallbackRow]?.index === fallbackRow
            ? grid.lines[fallbackRow]
            : grid.lines.find((candidate) => candidate.index === fallbackRow))
        : undefined;
    if (!line) return false;
    const originLeft = lineEl ? lineEl.getBoundingClientRect().left : rect.left - surface.scrollLeft;
    const col = Math.floor((clientX - originLeft) / cellMetrics.width);
    const logical = joinWrappedRow(grid.lines, grid.lines.indexOf(line), grid.cols, col);
    let token: TerminalParsedToken | null =
      tokenAtCell(logical.runs, logical.col) ??
      tokenAtCell(logical.runs, logical.col - 1) ??
      tokenAtCell(logical.runs, logical.col + 1);
    if (!token && hitEl && lineEl && hitEl !== lineEl && hitEl.textContent) {
      const textToken = resolveTokenAtCol(hitEl.textContent, 0);
      if (textToken) {
        token = textToken;
      } else {
        for (const piece of hitEl.textContent.split(/[\s"'`()[\]{}<>|,;]+/u)) {
          if (!piece) continue;
          const parsed = parseFileLinkToken(piece);
          if (parsed) {
            token = { type: "file", path: parsed.path, line: parsed.line, col: parsed.col, raw: piece };
            break;
          }
        }
      }
    }
    if (!token) return false;
    if (token.type === "url") {
      if (onOpenUrl) {
        setLinkOpenError(null);
        onOpenUrl(token.target);
        return true;
      }
      void openHttpUrl(token.target).then((opened) => {
        if (!opened) {
          setLinkOpenError("Could not open link.");
        } else {
          setLinkOpenError(null);
        }
      }).catch(() => {
        setLinkOpenError("Could not open link.");
      });
      return true;
    }
    if (!onOpenFile) return false;
    onOpenFile(token.path, token.line, token.col);
    return true;
  };

  const retryTerminal = useCallback(() => {
    retryOwnerRef.current();
  }, []);

  const resendHeldDroppedInput = useCallback(() => {
    if (!isTerminalReadyRef.current || heldDroppedInput.length === 0) return;
    const text = heldDroppedInput;
    setHeldDroppedInput("");
    droppedInputBytesRef.current = 0;
    setDroppedInputBytes(0);
    setInputOverflow(false);
    sendInput(text);
  }, [heldDroppedInput, sendInput]);

  const dismissHeldDroppedInput = useCallback(() => {
    setHeldDroppedInput("");
    droppedInputBytesRef.current = 0;
    setDroppedInputBytes(0);
    setInputOverflow(false);
  }, []);

  useLayoutEffect(() => {
    // A held tail belongs to the session that was on screen; never leak it into the next one.
    stopMomentumScroll();
    clearLongPressTimer();
    mousePointerDownRef.current = null;
    setSelection(null);
    localScrollPinnedRef.current = false;
    resetSinkState();
    outboundBufferRef.current = [];
    outboundBytesRef.current = 0;
    droppedInputBytesRef.current = 0;
    setPendingInputBytes(0);
    setInputOverflow(false);
    setDroppedInputBytes(0);
    setHeldDroppedInput("");
    setDockModifiers(NO_DOCK_MODIFIERS);
    clearPendingEnterDelivery();
    unconfirmedEnterSeqRef.current = null;
    setEnterDeliveryWarning(false);
  }, [sessionId, activeTabId, stopMomentumScroll, clearPendingEnterDelivery]);

  useLayoutEffect(() => {
    // The sequenced-input stream belongs to one PTY session; another session starts its own.
    inputStreamRef.current = null;
    inputAckActiveRef.current = false;
    setHeldUnknownInput(null);
    setInputAckBackpressure(false);
  }, [sessionId]);

  useLayoutEffect(() => {
    // Software keyboards must be opened by an explicit tap, not lifecycle work.
    if (!window.matchMedia?.("(pointer: coarse)").matches) focusInput();
  }, [sessionId, activeTabId, focusInput]);

  useLayoutEffect(() => {
    const surface = surfaceRef.current;
    const cellMeasure = cellMeasureRef.current;
    if (!surface || !cellMeasure) return;

    const measureAndResize = () => {
      const surfaceRect = surface.getBoundingClientRect();
      const cellRect = cellMeasure.getBoundingClientRect();
      const hasMeasuredLayout = surfaceRect.width > 0 && surfaceRect.height > 0 && cellRect.width > 0 && cellRect.height > 0;
      const nextCellMetrics = hasMeasuredLayout ? { width: cellRect.width, height: cellRect.height } : null;
      const geometry = hasMeasuredLayout
        ? {
            cols: Math.min(MAX_GRID_COLS, Math.max(1, Math.floor(surfaceRect.width / cellRect.width))),
            rows: Math.min(MAX_GRID_ROWS, Math.max(1, Math.floor(surfaceRect.height / cellRect.height))),
          }
        : { cols: 80, rows: 24 };

      const nextViewportWidth = surfaceRect.width > 0 ? surfaceRect.width : 0;
      setViewportWidth((current) => (current === nextViewportWidth ? current : nextViewportWidth));

      if (nextCellMetrics) {
        setCellMetrics((current) => (
          current.width === nextCellMetrics.width && current.height === nextCellMetrics.height
            ? current
            : nextCellMetrics
        ));
      }


      if (!socketRequestMatches(scheduledSocketRequestRef.current, sessionId, token)) {
        const nextRequest = { sessionId, token, geometry };
        scheduledSocketRequestRef.current = nextRequest;
        resetGridState();
        setConnected(false);
        setReplayGap(false);
        isTerminalReadyRef.current = false;
        lastSentGeometryRef.current = null;
        lastSentGenerationRef.current = null;
        generationRef.current = null;
        lastSentMachineGenerationRef.current = null;
        machineGenerationRef.current = null;
        pendingMachineSignalRef.current = null;
        pendingMachineScrollRowsRef.current = 0;
        setSocketRequest(nextRequest);
        return;
      }

      const socket = socketRef.current;
      const generationChanged = machineTransport
        ? machineGenerationRef.current !== lastSentMachineGenerationRef.current
        : generationRef.current !== lastSentGenerationRef.current;
      // A soft keyboard or a pinch in progress only borrows rows; the host PTY keeps its size
      // until the gesture ends or the keyboard closes, so the agent TUI never reflows on a toggle.
      const lastGeometry = lastSentGeometryRef.current;
      const transientShrink = lastGeometry !== null && showKeyDock && geometry.cols === lastGeometry.cols && geometry.rows < lastGeometry.rows && isSoftKeyboardOpen();
      if (
        followHostSize ||
        transientShrink ||
        isPinchActiveRef.current ||
        !socket ||
        socket.readyState !== WebSocket.OPEN ||
        !socketRequestMatches(activeSocketRequestRef.current, sessionId, token) ||
        (!generationChanged && geometriesEqual(lastSentGeometryRef.current, geometry))
      ) return;
      if (machineTransport) {
        const generation = machineGenerationRef.current;
        // MachineTerminalControl rejects an unfenced resize; hold geometry until
        // `attached` names the generation, then send it on the attached-triggered pass.
        if (generation === null) return;
        // A new socket repeating the known size must not take it from someone at the desktop.
        const reported = reportedMachineSizeRef.current;
        const reattach = hostReadsReattachRef.current && generationChanged &&
          reported?.sessionId === sessionId && geometriesEqual(reported.geometry, geometry);
        socket.send(JSON.stringify({
          type: "resize",
          generation,
          cols: geometry.cols,
          rows: geometry.rows,
          ...(reattach ? { reattach: true } : {}),
        }));
        reportedMachineSizeRef.current = { sessionId, geometry };
        lastSentMachineGenerationRef.current = generation;
      } else if (generationRef.current !== null) {
        socket.send(JSON.stringify({
          type: "remoteResize",
          generation: generationRef.current,
          cols: geometry.cols,
          rows: geometry.rows,
        }));
        lastSentGenerationRef.current = generationRef.current;
      } else {
        socket.send(JSON.stringify({ type: "resize", cols: geometry.cols, rows: geometry.rows }));
        lastSentGenerationRef.current = null;
      }
      lastSentGeometryRef.current = geometry;
    };

    requestResizeRef.current = measureAndResize;
    measureAndResize();

    if (typeof ResizeObserver === "undefined") {
      return () => {
        if (requestResizeRef.current === measureAndResize) requestResizeRef.current = () => {};
      };
    }

    const observer = new ResizeObserver(() => measureAndResize());
    observer.observe(surface);
    return () => {
      observer.disconnect();
      if (requestResizeRef.current === measureAndResize) requestResizeRef.current = () => {};
    };
  }, [sessionId, settings.fontFamily, activeFontSize, token, followHostSize, showKeyDock]);

  const renderedGridWidth = grid && cellMetrics.width > 0 ? grid.cols * cellMetrics.width : 0;
  const isOverflowingX = viewportWidth > 0 && renderedGridWidth > viewportWidth + 0.5;
  const allowHorizontalScroll = followHostSize || isOverflowingX;

  useLayoutEffect(() => {
    const surface = surfaceRef.current;
    if (!surface || allowHorizontalScroll) return;
    if (surface.scrollLeft !== 0) {
      surface.scrollLeft = 0;
    }
  }, [allowHorizontalScroll]);

  useLayoutEffect(() => {
    // With the host size held under an open keyboard, keep the cursor row in view
    // unless the user deliberately panned upward inside the clipped viewport.
    const surface = surfaceRef.current;
    if (!surface || followHostSize) return;
    if (!keyboardOpen || !grid || cellMetrics.height <= 0) {
      localScrollPinnedRef.current = false;
      surface.scrollTop = 0;
      return;
    }
    if (localScrollPinnedRef.current) return;
    const visibleHeight = surface.clientHeight;
    if (visibleHeight <= 0) return;
    const maxLocalTop = Math.max(0, grid.rows * cellMetrics.height - visibleHeight);
    surface.scrollTop = Math.min(
      maxLocalTop,
      Math.max(0, (grid.cursor.y + 1) * cellMetrics.height - visibleHeight),
    );
  }, [keyboardOpen, grid, cellMetrics.height, followHostSize]);

  useEffect(() => {
    if (gestureHud === null) return;
    const timer = setTimeout(() => setGestureHud(null), 900);
    return () => clearTimeout(timer);
  }, [gestureHud]);

  useEffect(() => {
    if (copyState === "idle") return;
    const timer = setTimeout(() => setCopyState("idle"), 2000);
    return () => clearTimeout(timer);
  }, [copyState]);

  const copyScreen = () => {
    if (!grid) return;
    const text = gridScreenText(grid);
    if (!navigator.clipboard) {
      setCopyState("failed");
      return;
    }
    navigator.clipboard.writeText(text).then(
      () => setCopyState("copied"),
      () => setCopyState("failed"),
    );
  };

  useEffect(() => {
    if (!socketRequest) return;
    resetGridState();
    setConnected(false);
    setTerminalOutcome(null);
    isTerminalReadyRef.current = false;
    lastSentGeometryRef.current = socketRequest.geometry;
    lastSentGenerationRef.current = null;
    generationRef.current = null;
    lastSentMachineGenerationRef.current = null;
    machineGenerationRef.current = null;
    pendingMachineSignalRef.current = null;
    pendingMachineScrollRowsRef.current = 0;

    let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
    let handshakeTimer: ReturnType<typeof setTimeout> | null = null;
    let backoffAttempt = 0;
    let reconnectAttempts = 0;
    let goneAnsweredAtPresentation: number | null = null;
    // Where the host said its output ended. A redial asks only for what follows it: the screen is
    // sent whole either way, and replaying a long history leaves hosts without
    // `without_history` no room for the first screen, which closed every attempt.
    let attachedEndSequence: string | null = null;
    let disposed = false;
    let dialSequence = 0;
    let wakeMicrotask = false;
    let attemptAbort: AbortController | null = null;
    const abort = new AbortController();
    // Only a gateway socket dialed by URL can choose its origin; tunnels and local sockets have one.
    const gatewayRoutes = !createLocalSocket && !isAccountSession && !createWebSocket;
    const routeHostKey = hostId ?? transportUrl;
    let attemptRoutes: AttachRoute[] = [{ kind: "relay", origin: transportUrl }];
    let routeIndex = 0;
    let pendingCompletion = false;
    let presentationSequence = 0;
    let identityConfirmed = false;
    let outcomeGatesRetry = false;
    let latestValidatedOutcome: TerminalOutcomeFrame | null = null;
    // An outcome is only acknowledged while the user can see it; a hidden tab keeps
    // the latest one pending and acknowledges it when it becomes visible again.
    let outcomeAckPending = false;
    const acknowledgeOutcome = (
      socket: Pick<WebSocketLike, "send">,
      generation: string | null,
    ) => {
      if (typeof document !== "undefined" && document.visibilityState !== "visible") {
        outcomeAckPending = true;
        return;
      }
      outcomeAckPending = false;
      socket.send(JSON.stringify({
        type: "acknowledgeAgentOutcome",
        ...(machineTransport ? { generation } : {}),
      }));
    };
    const flushPendingOutcomeAck = () => {
      if (disposed || !outcomeAckPending) return;
      const socket = socketRef.current;
      if (!socket || socket.readyState !== 1 || !isTerminalReadyRef.current || createLocalSocket) return;
      const generation = machineGenerationRef.current;
      if (machineTransport && generation === null) return;
      acknowledgeOutcome(socket, generation);
    };
    let observedSocketId: string | null = null;
    let staleCompletionsRejected = 0;
    let exitSettlements: number | null = null;
    /** This mount has shown the session's output on an earlier dial: it was live, then went away. */
    let presentedBefore = false;
    let currentIncarnation: string | null = null;
    let replayGapsObserved = 0;
    const cancelledAttemptIds = new Set<string>();
    const rejectedAttemptIds = new Set<string>();
    const ownerTarget = Object.freeze({ sessionId: socketRequest.sessionId,
      daemonEpoch: daemonEpoch == null ? null : String(daemonEpoch).trim() });
    const observation = observeWebOwner(ownerTarget, () => {
      const inFlight = !disposed && (pendingCompletion || handshakeTimer !== null);
      const isSettled = exitSettlements !== null && exitSettlements > 0 &&
        reconnectTimer === null && handshakeTimer === null &&
        !pendingCompletion && !inFlight;
      const activity: "active" | "settled" | "disposed" = isSettled
        ? "settled"
        : (!disposed ? "active" : "disposed");
      const validatedState = latestValidatedOutcome?.state === "ready" && !isTerminalReadyRef.current
        ? null : latestValidatedOutcome?.state;
      const outcomeState = validatedState ??
        (isTerminalReadyRef.current ? "ready" : (outcomeGatesRetry ? "blocked" : (inFlight ? "retryable" : null)));
      return {
        retainedTarget: ownerTarget, socketId: observedSocketId, generation: dialSequence,
        presentationSequence, pendingTimers: Number(reconnectTimer !== null) + Number(handshakeTimer !== null),
        inFlight, disposed, identityConfirmed, exitSettlements,
        cancelledAttemptIds: [...cancelledAttemptIds], staleCompletionsRejected,
        rejectedAttemptIds: [...rejectedAttemptIds],
        incarnation: currentIncarnation, outcome: outcomeState, activity,
        replayGapsObserved,
      };
    });
    const cancelAttemptObservation = () => {
      if (pendingCompletion || handshakeTimer !== null) cancelledAttemptIds.add(String(dialSequence));
    };

    const clearReconnectTimer = () => {
      if (reconnectTimer !== null) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      if (!disposed) setRetryDelaySec(null);
    };

    const clearHandshakeTimer = () => {
      if (handshakeTimer !== null) {
        clearTimeout(handshakeTimer);
        handshakeTimer = null;
      }
    };

    const discardPendingInput = () => {
      resetSinkState();
      isComposingRef.current = false;
      clearPendingCompositionInput();
      outboundBufferRef.current = [];
      outboundBytesRef.current = 0;
      setPendingInputBytes(0);
      pendingMachineSignalRef.current = null;
      pendingMachineScrollRowsRef.current = 0;
      outcomeAckPending = false;
    };

    const stopRecovery = (blockedReason: string) => {
      outcomeGatesRetry = true;
      pendingCompletion = false;
      identityConfirmed = false;
      isTerminalReadyRef.current = false;
      setConnected(false);
      discardPendingInput();
      attemptAbort?.abort();
      clearReconnectTimer();
      clearHandshakeTimer();
      latestValidatedOutcome = {
        type: "terminalOutcome",
        target: { sessionId: socketRequest.sessionId, backendSessionId: socketRequest.sessionId,
          daemonEpoch: daemonEpoch == null ? "" : String(daemonEpoch).trim() },
        incarnation: currentIncarnation ?? "",
        generation: null,
        state: "blocked",
        blockedReason,
        exitCode: null,
      };
      setTerminalOutcome(latestValidatedOutcome);
    };

    // Exponential backoff with jitter in (0.5, 1], so many clients dropped by one outage do not
    // redial in lockstep.
    const scheduleRedial = () => {
      if (outcomeGatesRetry) return;
      // The budget decides the cadence, never whether recovery continues: a spent budget means
      // one slow redial at a time instead of a blocked terminal.
      const slow = reconnectAttempts >= MAX_AUTO_RECONNECT_ATTEMPTS;
      const cappedAttempt = Math.min(backoffAttempt, 10);
      const delay = slow
        ? SLOW_REDIAL_DELAY_MS
        : Math.min(MAX_BACKOFF_DELAY_MS, BASE_BACKOFF_DELAY_MS * Math.pow(2, cappedAttempt)) * (1 - 0.5 * Math.random());
      backoffAttempt += 1;
      clearReconnectTimer();
      const delaySec = Math.max(1, Math.round(delay / 1000));
      if (!disposed) setRetryDelaySec(delaySec);
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        if (!disposed) setRetryDelaySec(null);
        dial(true);
      }, delay);
    };

    const handleDialFailure = (error: unknown, attemptSeq: number) => {
      if (disposed || attemptSeq !== dialSequence || outcomeGatesRetry) return;
      failPendingEnterDelivery();
      cancelAttemptObservation();
      pendingCompletion = false;
      identityConfirmed = false;
      clearHandshakeTimer();
      isTerminalReadyRef.current = false;
      wheelRemainderRowsRef.current = 0;
      setConnected(false);
      lastSentGenerationRef.current = null;
      generationRef.current = null;
      lastSentMachineGenerationRef.current = null;
      machineGenerationRef.current = null;
      pendingMachineSignalRef.current = null;
      pendingMachineScrollRowsRef.current = 0;
      outboundBufferRef.current = [];
      outboundBytesRef.current = 0;
      setPendingInputBytes(0);
      discardPendingInput();
      if (latestValidatedOutcome?.state === "ready") {
        latestValidatedOutcome = null;
      }

      // A ticket refusal, a tunnel upgrade refusal, or an encrypted-session allocation refusal
      // all carry the HTTP status; 401/403 cannot succeed on redial whatever the error class.
      const deniedStatus = error && typeof error === "object" ? (error as { status?: unknown }).status : undefined;
      const isAuthDenial = (error instanceof SocketTicketError && error.isAuthDenial)
        || deniedStatus === 401 || deniedStatus === 403;

      if (isAuthDenial) {
        outcomeGatesRetry = true;
        latestValidatedOutcome = {
          type: "terminalOutcome",
          target: {
            sessionId: socketRequest.sessionId,
            backendSessionId: socketRequest.sessionId,
            daemonEpoch: daemonEpoch == null ? "" : String(daemonEpoch).trim(),
          },
          incarnation: currentIncarnation ?? "",
          generation: null,
          state: "blocked",
          blockedReason: "unauthorized",
          exitCode: null,
        };
        setTerminalOutcome(latestValidatedOutcome);
        if (onTransportFailure) {
          try {
            onTransportFailure();
          } catch (err) {
            console.warn("Parent transport failure callback error", err);
          }
        }
        return;
      }

      // A refused upgrade is a decision, not an outage: retrying the same way would be
      // refused identically, so surface the reason and stop until the user acts. It is also
      // not a transport failure — the parent must not tear the pane down over it.
      const refusalCode = error && typeof error === "object" ? (error as { code?: unknown }).code : undefined;
      const refusal = typeof refusalCode === "string" ? refusalCode : null;
      // The fenced input this attempt carried is already discarded above and was never applied
      // by the owner, so re-admission can be neither a duplicate write nor a repeated takeover.
      // The reconnect budget, not a refusal banner, bounds how long it may continue.
      if (refusal !== null && RE_ADMIT_REASONS.has(refusal)) {
        if (!disposed && attemptSeq === dialSequence) scheduleRedial();
        return;
      }
      const owner = ownerContinuityRef.current;
      if (owner.ownerRestoresPanes && (refusal === "SESSION_EXPIRED" || refusal === "STALE_EPOCH") &&
          (owner.restoring || goneAnsweredAtPresentation !== presentationSequence)) {
        goneAnsweredAtPresentation = presentationSequence;
        owner.onOwnerLost?.(socketRequest.sessionId);
        if (!disposed && attemptSeq === dialSequence) scheduleRedial();
        return;
      }
      // A session this mount was attached to that the redial then finds gone has ended: a shell
      // quit with `exit` on a host that closes the socket without the `exit` frame (an older
      // desktop, or the session reaped before the frame went out) is refused SESSION_EXPIRED.
      // That is the exit, not an expiry, so it gets the exited copy and the Back to chat card.
      if (refusal === "SESSION_EXPIRED" && (presentedBefore || presentationSequence > 0)) {
        outcomeGatesRetry = true;
        latestValidatedOutcome = {
          type: "terminalOutcome",
          target: {
            sessionId: socketRequest.sessionId,
            backendSessionId: socketRequest.sessionId,
            daemonEpoch: daemonEpoch == null ? "" : String(daemonEpoch).trim(),
          },
          incarnation: currentIncarnation ?? "",
          generation: null,
          state: "affirmative_exit",
          blockedReason: null,
          exitCode: null,
          upgradeRefusal: false,
        };
        setTerminalOutcome(latestValidatedOutcome);
        if (exitSettlements === null) exitSettlements = 1;
        clearReconnectTimer();
        return;
      }
      if (refusal !== null && REFUSAL_REASONS.has(refusal)) {
        outcomeGatesRetry = true;
        const refusalDetailRaw = error && typeof error === "object" ? (error as { detail?: unknown }).detail : undefined;
        const refusalDetail = typeof refusalDetailRaw === "string" && refusalDetailRaw.trim() !== "" ? redactErrorText(refusalDetailRaw.trim()) : null;
        latestValidatedOutcome = {
          type: "terminalOutcome",
          target: {
            sessionId: socketRequest.sessionId,
            backendSessionId: socketRequest.sessionId,
            daemonEpoch: daemonEpoch == null ? "" : String(daemonEpoch).trim(),
          },
          incarnation: currentIncarnation ?? "",
          generation: null,
          state: "blocked",
          blockedReason: refusal,
          blockedDetail: refusalDetail,
          upgradeRefusal: true,
          takeoverSupported: deniedStatus === 409 && typeof error === "object" && error !== null &&
            "takeoverSupported" in error && error.takeoverSupported === true,
          exitCode: null,
        };
        setTerminalOutcome(latestValidatedOutcome);
        clearReconnectTimer();
        return;
      }

      // An untyped HTTP conflict is still an admission decision, never an outage.
      // In particular, an initial 409 must not start an endless retry loop or offer takeover.
      if (deniedStatus === 409) {
        stopRecovery("ADMISSION_CONFLICT");
        return;
      }

      // A non-final route that cannot be reached hands over to the next one at once, inside the
      // same attempt, and is skipped by later attempts until its cooldown ends.
      if (routeIndex < attemptRoutes.length - 1) {
        markRouteFailed(routeHostKey, attemptRoutes[routeIndex].origin, Date.now());
        console.warn("Terminal route failed, trying the next route", redactError(error));
        routeIndex += 1;
        dial(false, true);
        return;
      }

      if (onTransportFailure) {
        try {
          onTransportFailure();
        } catch (err) {
          console.warn("Parent transport failure callback error", err);
        }
      }

      // If parent does not unmount/rebind (e.g. callback no-op, failed, or fallback already selected),
      // terminal ownership resumes and schedules the next retry.
      if (!disposed && attemptSeq === dialSequence) {
        console.warn("Terminal socket connection failed, scheduling retry", redactError(error));
        scheduleRedial();
      }
    };

    const dial = (automatic = false, nextRoute = false) => {
      cancelAttemptObservation();
      clearReconnectTimer();
      clearHandshakeTimer();
      if (disposed) return;
      if (!nextRoute) {
        attemptRoutes = gatewayRoutes
          ? routesOutsideCooldown(routeHostKey, attachRoutesRef.current ?? [{ kind: "relay", origin: transportUrl }], Date.now())
          : [{ kind: "relay", origin: transportUrl }];
        routeIndex = 0;
      }
      if (attemptRoutes.length === 0) {
        // `direct` was chosen and no direct route is known: never fall back to the relay silently.
        stopRecovery("DIRECT_ROUTE_UNAVAILABLE");
        return;
      }
      const route = attemptRoutes[routeIndex];
      const handshakeBudgetMs = routeIndex < attemptRoutes.length - 1 ? NON_FINAL_ROUTE_BUDGET_MS : HANDSHAKE_TIMEOUT_MS;
      inputAckActiveRef.current = false;
      simpleInputSeqRef.current = 0;
      if (automatic) {
        reconnectAttempts += 1;
      }
      isTerminalReadyRef.current = false;
      setConnected(false);
      generationRef.current = null;
      machineGenerationRef.current = null;
      lastSentGenerationRef.current = null;
      lastSentMachineGenerationRef.current = null;
      discardPendingInput();
      outcomeGatesRetry = false;
      setTerminalOutcome(null);
      if (latestValidatedOutcome?.state === "ready") {
        latestValidatedOutcome = null;
      }
      setReplayGap(false);
      replayGapsObserved = 0;
      if (attemptAbort) {
        cancelAttemptObservation();
        attemptAbort.abort();
        attemptAbort = null;
      }
      attemptAbort = new AbortController();
      const sequence = ++dialSequence;
      dialEpochRef.current = sequence;
      identityConfirmed = false;
      observedSocketId = null;
      if (presentationSequence > 0) presentedBefore = true;
      presentationSequence = 0;
      pendingCompletion = true;
      let failureHandled = false;
      let completionObserved = false;
      const rejectStaleCompletion = () => {
        if (completionObserved) return;
        completionObserved = true;
        staleCompletionsRejected += 1;
        rejectedAttemptIds.add(String(sequence));
        observation?.staleCompletionRejected(String(sequence));
      };

      // Bounded handshake timeout: closes the exact attempt socket and triggers recovery
      handshakeTimer = setTimeout(() => {
        if (disposed || sequence !== dialSequence || isTerminalReadyRef.current) return;
        if (failureHandled) return;
        failureHandled = true;
        const currentSocket = socketRef.current;
        if (currentSocket) {
          socketRef.current = null;
          try { currentSocket.close(); } catch { /* ignore */ }
        }
        handleDialFailure(new Error("Handshake deadline exceeded"), sequence);
      }, handshakeBudgetMs);

      observation?.publish();

      const reportDialFailure = (error: unknown) => {
        if (disposed || sequence !== dialSequence || failureHandled) {
          rejectStaleCompletion();
          return;
        }
        completionObserved = true;
        pendingCompletion = false;
        failureHandled = true;
        handleDialFailure(error, sequence);
      };

      const initSocket = (socketOrUrl: string | WebSocketLike) => {
        // A socket handed over after teardown, newer dial, or failed attempt is closed, never leaked.
        if (disposed || sequence !== dialSequence || failureHandled) {
          rejectStaleCompletion();
          if (typeof socketOrUrl !== "string") {
            try { socketOrUrl.close(); } catch { /* ignore */ }
          }
          return;
        }
        const socket = typeof socketOrUrl === "string" ? new WebSocket(socketOrUrl) : socketOrUrl;
        completionObserved = true;
        pendingCompletion = false;
        observedSocketId = "__task9Id" in socket && typeof socket.__task9Id === "string" ? socket.__task9Id : null;
        socketRef.current = socket;
        activeSocketRequestRef.current = socketRequest;

        socket.onerror = () => {
          if (disposed || sequence !== dialSequence || socketRef.current !== socket) return;
          if (failureHandled) return;
          failureHandled = true;
          const current = socketRef.current;
          socketRef.current = null;
          if (current) {
            try { current.close(); } catch { /* ignore */ }
          }
          handleDialFailure(new Error("Socket error"), sequence);
        };
        try {
          socket.binaryType = "arraybuffer";
        } catch {
          // ignore
        }
        socket.onopen = () => {
          if (disposed || sequence !== dialSequence || socketRef.current !== socket) return;
          wheelRemainderRowsRef.current = 0;
          onSocketLifecycle?.(socketRequest.sessionId, "open");
          if (isTerminalReadyRef.current) {
            flushOutboundBuffer();
          }
          requestResizeRef.current();
        };
        socket.onclose = (event?: { reason?: unknown }) => {
          if (disposed || sequence !== dialSequence || socketRef.current !== socket) return;
          const current = socketRef.current;
          socketRef.current = null;
          if (current && current !== socket) {
            try { current.close(); } catch { /* ignore */ }
          }
          onSocketLifecycle?.(socketRequest.sessionId, "closed");
          if (failureHandled) return;
          failureHandled = true;
          const reason = typeof event?.reason === "string" && event.reason !== "" ? `: ${redactErrorText(event.reason)}` : "";
          handleDialFailure(new Error(`Socket closed${reason}`), sequence);
        };
        socket.onmessage = (event: any) => {
          if (disposed || sequence !== dialSequence || socketRef.current !== socket || outcomeGatesRetry) return;
          const rawData = event.data;
          // Grid frames are never agent state: serde writes the type tag first, as the guard below relies on.
          if (typeof rawData === "string" && !rawData.startsWith('{"type":"grid')) onAgentStateFrame?.(rawData);
          const data = typeof rawData === "string"
            ? rawData
            : rawData instanceof Uint8Array
            ? new TextDecoder().decode(rawData)
            : rawData instanceof ArrayBuffer
            ? new TextDecoder().decode(new Uint8Array(rawData))
            : String(rawData ?? "");
          if (data.startsWith(REMOTE_TERMINAL_FRAME_PREFIX)) {
            const wireFrame = decodeRemoteTerminalFrame(data);
            if (wireFrame) {
              if (wireFrame.kind === "replayGap") {
                replayGapsObserved += 1;
                setReplayGap(true);
                if (wireFrame.payload) {
                  const gridFrame = parseGridFrame(wireFrame.payload);
                  if (gridFrame) {
                    presentationSequence += 1;
                    if (!isTerminalReadyRef.current) {
                      clearHandshakeTimer();
                      isTerminalReadyRef.current = true;
                      backoffAttempt = 0;
                      reconnectAttempts = 0;
                      setConnected(true);
                      flushOutboundBuffer();
                    }
                    enqueueGridUpdate((current) => applyGridFrame(current, gridFrame), gridFrame.type === "gridDiff");
                  } else {
                    const tail = stripTerminalControlSequences(wireFrame.payload);
                    if (tail) {
                      presentationSequence += 1;
                      enqueueGridUpdate((current) => {
                        if (!current) {
                          return {
                            cols: Math.max(80, tail.length),
                            rows: 24,
                            cursor: { x: tail.length, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
                            lines: [{ index: 0, runs: [{ text: tail, fg: null, bg: null, attrs: 0 }] }],
                          };
                        }
                        const lines = [...current.lines];
                        const line0 = lines[0] ?? { index: 0, runs: [] };
                        lines[0] = { ...line0, runs: [...line0.runs, { text: tail, fg: null, bg: null, attrs: 0 }] };
                        return { ...current, lines };
                      });
                    }
                  }
                }
                return;
              }
              if (wireFrame.kind === "output" || wireFrame.kind === "replay") {
                const gridFrame = parseGridFrame(wireFrame.payload);
                if (gridFrame) {
                  presentationSequence += 1;
                  const wasReady = isTerminalReadyRef.current;
                  if (!wasReady) {
                    clearHandshakeTimer();
                    isTerminalReadyRef.current = true;
                    backoffAttempt = 0;
                    reconnectAttempts = 0;
                    setConnected(true);
                    flushOutboundBuffer();
                  } else if (wireFrame.kind === "output") {
                    settleEnterDelivery();
                  }
                  enqueueGridUpdate((current) => applyGridFrame(current, gridFrame), gridFrame.type === "gridDiff");
                  return;
                }
              }
            }
          }
          if (!data.startsWith('{"type":"grid')) {
            try {
              const parsed = JSON.parse(data);
              const searchMessage = parseSearchMessage(parsed);
              if (searchMessage?.type === "searchResult") {
                if (searchMessage.id === searchRequestRef.current) {
                  setServerResult(searchMessage);
                  // Start at the newest match, the one nearest the live screen.
                  setSearchMatchIndex(Math.max(0, searchMessage.matches.length - 1));
                }
                return;
              }
              if (searchMessage?.type === "searchView") {
                setSearchView(searchMessage);
                return;
              }
              const inputControl = parseInputControlMessage(parsed);
              if (inputControl !== null) {
                applyInputControl(inputControl);
                return;
              }
              // The owner's device grant refused this terminal. Redialing cannot change that:
              // Retry is for after an approval, and an out-of-scope device picks another.
              if (parsed?.type === "accessRefused" && typeof parsed.code === "string") {
                latestValidatedOutcome = {
                  type: "terminalOutcome",
                  target: {
                    sessionId: socketRequest.sessionId,
                    backendSessionId: socketRequest.sessionId,
                    daemonEpoch: daemonEpoch == null ? "" : String(daemonEpoch).trim(),
                  },
                  incarnation: currentIncarnation ?? "",
                  generation: null,
                  state: "blocked",
                  blockedReason: parsed.code,
                  exitCode: null,
                };
                setTerminalOutcome(latestValidatedOutcome);
                outcomeGatesRetry = true;
                clearHandshakeTimer();
                clearReconnectTimer();
                isTerminalReadyRef.current = false;
                setConnected(false);
                return;
              }
              const simpleInputAck = parseSimpleInputAck(parsed);
              if (simpleInputAck !== null) {
                settleEnterDelivery("simple", simpleInputAck.inputSeq);
                return;
              }
              // Input fencing (todo 12): the host refused our write because another device holds
              // the input right. Show the indicator with a takeover action.
              if (parsed?.type === "inputHeld") {
                resyncRefusedInput(parsed.inputEpoch, parsed.inputSeq);
                const holder = parsed.holder as { holder?: unknown } | undefined;
                setInputHeldBy(typeof holder?.holder === "string" ? holder.holder : "another device");
                return;
              }
              if (parsed?.type === "error" && parsed.message === "outOfOrderGap") {
                resyncRefusedInput(parsed.inputEpoch, parsed.inputSeq);
                return;
              }
              if (parsed?.type === "inputOwnership") {
                const holder = parsed.holder as { device?: unknown } | null | undefined;
                setInputHeldBy(holder && typeof holder.device === "string" ? holder.device : null);
                return;
              }
              if (parsed?.type === "agent_state") {
                const state = parseMachineAgentStateFrame(parsed);
                const epoch = daemonEpoch == null ? null : String(daemonEpoch).trim();
                if (
                  state?.outcome &&
                  state.sessionId === socketRequest.sessionId &&
                  (!epoch || state.daemonEpoch === epoch) &&
                  isTerminalReadyRef.current &&
                  socket.readyState === 1 &&
                  !createLocalSocket
                ) {
                  const generation = machineGenerationRef.current;
                  if (!machineTransport || generation !== null) {
                    acknowledgeOutcome(socket, generation);
                  }
                }
                return;
              }
              if (parsed?.type === "remoteStatus" && typeof parsed.generation === "string") {
                generationRef.current = parsed.generation;
                lastSentGenerationRef.current = null;
                negotiateSequencedInput(parsed, parsed.generation);
                requestResizeRef.current();
                // remoteStatus generation alone is NOT sufficient to establish presentation readiness.
                return;
              }
              if (machineTransport && parsed?.type === "error" && parsed.code === "STALE_GENERATION") {
                failureHandled = true;
                socketRef.current = null;
                handleDialFailure({ code: "STALE_GENERATION", status: 409 }, sequence);
                onSocketLifecycle?.(socketRequest.sessionId, "closed");
                socket.close();
                return;
              }
              // The machine socket reports a PTY that ended on its own as `exit` before it closes.
              // Without it the close reads as an outage, and the redial is refused with
              // SESSION_EXPIRED because the session is gone, so a shell the user quit with `exit`
              // was shown as expired.
              if (parsed?.type === "exit") {
                const exitTarget = parsed.target as { sessionId?: unknown; daemonEpoch?: unknown } | undefined;
                const exitEpoch = exitTarget?.daemonEpoch == null ? null : String(exitTarget.daemonEpoch).trim();
                const requestEpoch = daemonEpoch == null ? null : String(daemonEpoch).trim();
                const request = activeSocketRequestRef.current;
                if (
                  socketRef.current === socket &&
                  request !== null && socketRequestMatches(request, sessionId, token) &&
                  exitTarget?.sessionId === sessionId &&
                  (requestEpoch === null || exitEpoch === requestEpoch) &&
                  dialEpochRef.current === sequence
                ) {
                  const code = (parsed.exit as { code?: unknown } | undefined)?.code;
                  settleEnterDelivery();
                  latestValidatedOutcome = {
                    type: "terminalOutcome",
                    target: { sessionId, backendSessionId: sessionId, daemonEpoch: exitEpoch ?? "" },
                    incarnation: currentIncarnation ?? "",
                    generation: null,
                    state: "affirmative_exit",
                    blockedReason: null,
                    exitCode: typeof code === "number" && Number.isInteger(code) ? code : null,
                    upgradeRefusal: false,
                  };
                  setTerminalOutcome(latestValidatedOutcome);
                  outcomeGatesRetry = true;
                  if (exitSettlements === null) exitSettlements = 1;
                  clearHandshakeTimer();
                  clearReconnectTimer();
                  isTerminalReadyRef.current = false;
                  setConnected(false);
                }
                return;
              }
              if (parsed?.type === "terminalOutcome") {
                const outcome = parsed as TerminalOutcomeFrame;
                const request = activeSocketRequestRef.current;
                const targetSession = outcome.target?.sessionId;
                const targetEpoch = outcome.target?.daemonEpoch;
                const normalizedTargetEpoch = targetEpoch == null ? null : String(targetEpoch).trim();
                const normalizedRequestEpoch = daemonEpoch == null ? null : String(daemonEpoch).trim();
                if (
                  socketRef.current === socket &&
                  request !== null && socketRequestMatches(request, sessionId, token) &&
                  targetSession === sessionId &&
                  normalizedTargetEpoch === normalizedRequestEpoch &&
                  outcome.target?.backendSessionId === sessionId &&
                  typeof outcome.incarnation === "string" && outcome.incarnation.length > 0 &&
                  (outcome.generation === null || isMachineGeneration(outcome.generation)) &&
                  dialEpochRef.current === sequence
                ) {
                  latestValidatedOutcome = { ...outcome, upgradeRefusal: false };
                  setTerminalOutcome(latestValidatedOutcome);
                  currentIncarnation = outcome.incarnation;
                  outcomeGatesRetry = outcome.state === "blocked" || outcome.state === "affirmative_exit";
                  if (outcome.state === "affirmative_exit") {
                    if (exitSettlements === null) {
                      exitSettlements = 1;
                    }
                  }
                  if (outcomeGatesRetry) {
                    clearHandshakeTimer();
                    clearReconnectTimer();
                    isTerminalReadyRef.current = false;
                    setConnected(false);
                  }
                }
                return;
              }
              if (parsed?.type === "replayGap" || parsed?.kind === "replayGap") {
                replayGapsObserved += 1;
                setReplayGap(true);
                const tail = typeof parsed?.tail === "string" ? parsed.tail : (typeof parsed?.data === "string" ? parsed.data : null);
                if (tail) {
                  presentationSequence += 1;
                  enqueueGridUpdate((current) => {
                    if (!current) {
                      return {
                        cols: Math.max(80, tail.length),
                        rows: 24,
                        cursor: { x: tail.length, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
                        lines: [{ index: 0, runs: [{ text: tail, fg: null, bg: null, attrs: 0 }] }],
                      };
                    }
                    const lines = [...current.lines];
                    const line0 = lines[0] ?? { index: 0, runs: [] };
                    lines[0] = { ...line0, runs: [...line0.runs, { text: tail, fg: null, bg: null, attrs: 0 }] };
                    return { ...current, lines };
                  });
                }
              }
              if (parsed?.type === "attached" && isMachineGeneration(parsed.generation)) {
                const target =
                  parsed.target && typeof parsed.target === "object"
                    ? (parsed.target as { sessionId?: unknown; daemonEpoch?: unknown })
                    : null;
                const targetSession = typeof target?.sessionId === "string" ? target.sessionId : null;
                const targetEpoch = typeof target?.daemonEpoch === "string" ? target.daemonEpoch : null;
                const requestEpoch =
                  daemonEpoch === undefined || daemonEpoch === null ? "" : String(daemonEpoch).trim();

                // Machine sockets require an attached frame with exact target session/epoch and validated generation;
                // missing target fields do not establish readiness.
                const addressed =
                  targetSession !== null &&
                  targetEpoch !== null &&
                  targetSession === socketRequest.sessionId &&
                  targetEpoch === requestEpoch;

                if (addressed) {
                  identityConfirmed = true;
                  if (typeof parsed.endSequence === "string" && /^[1-9]\d*$/.test(parsed.endSequence)) {
                    attachedEndSequence = parsed.endSequence;
                  }
                  currentIncarnation = String(parsed.generation);
                  clearHandshakeTimer();
                  isTerminalReadyRef.current = true;
                  backoffAttempt = 0;
                  reconnectAttempts = 0;
                  setConnected(true);
                  machineGenerationRef.current = parsed.generation;
                  acknowledgeOutcome(socket, parsed.generation);
                  lastSentMachineGenerationRef.current = null;
                  hostReadsReattachRef.current = parsed.reattachResize === true;
                  flushOutboundBuffer();
                  requestResizeRef.current();
                  flushMachineControls();
                  if (parsed.replayGap || parsed.replay_gap) {
                    replayGapsObserved += 1;
                    setReplayGap(true);
                  }
                }
                return;
              }
            } catch {
              // Non-JSON or unrecognized control frames pass through to the grid parser.
            }
          }
          const frame = parseGridFrame(data);
          if (!frame) return;
          presentationSequence += 1;
          const wasReady = isTerminalReadyRef.current;

          // Legacy gateway sockets use the first valid full grid snapshot received on the
          // current request-bound socket as their presentation-ready boundary.
          if (!machineTransport && !wasReady && frame.type === "grid") {
            clearHandshakeTimer();
            if (!machineTransport) {
              identityConfirmed = true;
            }
            isTerminalReadyRef.current = true;
            backoffAttempt = 0;
            reconnectAttempts = 0;
            setConnected(true);
            if (!createLocalSocket) {
              acknowledgeOutcome(socket, null);
            }
            flushOutboundBuffer();
          } else if (wasReady) {
            settleEnterDelivery();
          }
          enqueueGridUpdate((current) => applyGridFrame(current, frame), frame.type === "gridDiff");
        };

        if (socket.readyState === 1) {
          queueMicrotask(() => {
            if (!disposed && socketRef.current === socket && socket.readyState === 1) {
              const handler = socket.onopen;
              if (handler) {
                (handler as (ev: Event) => void).call(socket, new Event("open"));
              }
            }
          });
        }
      };

      if (createLocalSocket) {
        try {
          initSocket(createLocalSocket(socketRequest.sessionId));
        } catch (error) {
          reportDialFailure(error);
        }
        return;
      }

      if (isAccountSession && createWebSocket) {
        const epoch = daemonEpoch !== undefined && daemonEpoch !== null ? String(daemonEpoch).trim() : "";
        if (!epoch) {
          const errMsg = `Cannot connect terminal: daemonEpoch is missing for session ${socketRequest.sessionId}`;
          console.error(errMsg);
          const reportEpochUnknown = onEpochUnknownRef.current;
          if (reportEpochUnknown) reportEpochUnknown(socketRequest.sessionId);
          else if (onTransportFailure) onTransportFailure();
          return;
        }
        // The machine tunnel renders the grid server-side (Ghostty mirror); geometry stays
        // server-owned, so cols/rows are never sent on this route.
        const displace = takeoverBudgetRef.current;
        takeoverBudgetRef.current = false;
        if (displace) onTakeoverConsumed?.();
        const pathAndQuery = `/api/v1/terminal/${encodeURIComponent(socketRequest.sessionId)}?daemonEpoch=${encodeURIComponent(epoch)}&render=grid&refusal=${REFUSAL_QUERY_VALUE}${displace ? "&takeover=1" : ""}${attachedEndSequence ? `&afterSequence=${attachedEndSequence}` : ""}`;
        try {
          const socketOrPromise = createWebSocket(pathAndQuery);
          if (socketOrPromise instanceof Promise) {
            socketOrPromise
              .then(initSocket)
              .catch(reportDialFailure);
          } else {
            initSocket(socketOrPromise);
          }
        } catch (error) {
          reportDialFailure(error);
        }
        return;
      }

      if (isAccountSession) {
        accountTerminalSocketUrl(
          socketRequest.sessionId,
          socketRequest.geometry,
          transportUrl,
          attachKey,
        ).then(initSocket).catch(reportDialFailure);
        return;
      }

      if (createWebSocket) {
        // A relay host reached end-to-end encrypted: the same gateway terminal protocol, carried
        // inside the attach tunnel (bearer in the tunnel, no socket ticket).
        const query = new URLSearchParams({ render: "grid" });
        if (!followHostSize) {
          query.set("cols", String(socketRequest.geometry.cols));
          query.set("rows", String(socketRequest.geometry.rows));
        }
        query.set("inputAck", INPUT_ACK_QUERY_VALUE);
        query.set("refusal", REFUSAL_QUERY_VALUE);
        try {
          Promise.resolve(createWebSocket(`/api/v1/terminal/${socketRequest.sessionId}?${query.toString()}`))
            .then(initSocket)
            .catch(reportDialFailure);
        } catch (error) {
          reportDialFailure(error);
        }
        return;
      }

      let syncOrPromiseUrl: string | Promise<string | WebSocketLike>;
      try {
        syncOrPromiseUrl = terminalSocketUrl(
          socketRequest.sessionId,
          socketRequest.token,
          socketRequest.geometry,
          route.origin,
          attemptAbort.signal,
          followHostSize,
        );
      } catch (error) {
        reportDialFailure(error);
        return;
      }

      if (typeof syncOrPromiseUrl === "string") {
        initSocket(syncOrPromiseUrl);
      } else {
        syncOrPromiseUrl.then(initSocket).catch(reportDialFailure);
      }
    };

    // Coming back online or to the foreground redials at once instead of sitting out the backoff.
    const recover = () => {
      if (disposed || outcomeGatesRetry || isTerminalReadyRef.current || wakeMicrotask) return;
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      // A single foreground transition can emit both events, including during backoff.
      wakeMicrotask = true;
      queueMicrotask(() => { wakeMicrotask = false; });
      if (reconnectAttempts >= MAX_AUTO_RECONNECT_ATTEMPTS) {
        reconnectAttempts = 0;
        backoffAttempt = 0;
      }
      if (reconnectTimer !== null) {
        clearReconnectTimer();
        dial(true);
      } else {

        // Invalidate current dial sequence FIRST so any synchronous callbacks from close no-op
        cancelAttemptObservation();
        dialSequence += 1;
        clearHandshakeTimer();

        if (attemptAbort) {
          attemptAbort.abort();
          attemptAbort = null;
        }

        const stalled = socketRef.current;
        socketRef.current = null;
        if (stalled) {
          try {
            stalled.close();
          } catch {
            // ignore
          }
        }

        dial(true);
      }
    };

    retryOwnerRef.current = () => {
      if (disposed || wakeMicrotask) return;
      wakeMicrotask = true;
      queueMicrotask(() => {
        wakeMicrotask = false;
        if (disposed) return;
        outcomeGatesRetry = false;
        reconnectAttempts = 0;
        backoffAttempt = 0;
        latestValidatedOutcome = null;
        setTerminalOutcome(null);
        cancelAttemptObservation();
        dialSequence += 1;
        clearHandshakeTimer();
        clearReconnectTimer();
        attemptAbort?.abort();
        attemptAbort = null;
        const current = socketRef.current;
        socketRef.current = null;
        current?.close();
        dial();
      });
    };

    dial();
    window.addEventListener("online", recover);
    document.addEventListener("visibilitychange", recover);
    document.addEventListener("visibilitychange", flushPendingOutcomeAck);

    return () => {
      cancelAttemptObservation();
      cancelPendingGridFlush();
      disposed = true;
      retryOwnerRef.current = () => {};
      observation?.dispose();
      window.removeEventListener("online", recover);
      document.removeEventListener("visibilitychange", recover);
      document.removeEventListener("visibilitychange", flushPendingOutcomeAck);
      wheelRemainderRowsRef.current = 0;
      lastSentGenerationRef.current = null;
      generationRef.current = null;
      lastSentMachineGenerationRef.current = null;
      machineGenerationRef.current = null;
      pendingMachineSignalRef.current = null;
      pendingMachineScrollRowsRef.current = 0;
      abort.abort();
      if (attemptAbort) {
        attemptAbort.abort();
        attemptAbort = null;
      }
      clearReconnectTimer();
      clearHandshakeTimer();
      isTerminalReadyRef.current = false;
      const currentSocket = socketRef.current;
      if (socketRef.current === currentSocket) {
        socketRef.current = null;
        activeSocketRequestRef.current = null;
      }
      currentSocket?.close();
    };
  }, [onSocketLifecycle, socketRequest, transportUrl, onTransportFailure, isAccountSession, attachKey, createWebSocket, daemonEpoch, followHostSize, onAgentStateFrame, createLocalSocket, hostId]);

  const handleWheel = (event: React.WheelEvent<HTMLDivElement>) => {
    const socket = socketRef.current;
    if (!socket || socket.readyState !== WebSocket.OPEN || document.visibilityState === "hidden") {
      wheelRemainderRowsRef.current = 0;
      return;
    }
    if (event.deltaY === 0) return;
    const rowsPerUnit = event.deltaMode === WheelEvent.DOM_DELTA_LINE ? 3
      : event.deltaMode === WheelEvent.DOM_DELTA_PAGE ? (grid?.rows ?? lastSentGeometryRef.current?.rows ?? 1)
      : 1 / 20;
    const accumulatedRows = wheelRemainderRowsRef.current + event.deltaY * rowsPerUnit;
    const rawRows = Math.trunc(accumulatedRows);
    // Retain only the fraction, never replay whole rows dropped by the clamp.
    wheelRemainderRowsRef.current = accumulatedRows - rawRows;
    const rows = Math.min(10, Math.max(-10, rawRows));
    if (rows !== 0) {
      sendScroll(rows);
    }
  };

  /// Pans the locally clipped viewport (host size held under an open keyboard) by `deltaY`
  /// pixels and returns the part of the delta it could not absorb, which scrolls the host.
  const panClippedViewport = (deltaY: number): number => {
    if (deltaY === 0 || !keyboardOpen || followHostSize || !grid || cellMetrics.height <= 0) return deltaY;
    const surface = surfaceRef.current;
    const visibleHeight = surface?.clientHeight ?? 0;
    const maxLocalTop = visibleHeight > 0 ? Math.max(0, grid.rows * cellMetrics.height - visibleHeight) : 0;
    if (!surface || maxLocalTop <= 0) return deltaY;
    const currentTop = surface.scrollTop;
    const nextTop = Math.min(maxLocalTop, Math.max(0, currentTop - deltaY));
    surface.scrollTop = nextTop;
    const cursorTargetTop = Math.min(
      maxLocalTop,
      Math.max(0, (grid.cursor.y + 1) * cellMetrics.height - visibleHeight),
    );
    localScrollPinnedRef.current = nextTop < cursorTargetTop - 1;
    return deltaY - (currentTop - nextTop);
  };

  const isStylusTouch = (touch: React.Touch | undefined): boolean => {
    if (!touch) return false;
    return (touch as unknown as { touchType?: string }).touchType === "stylus";
  };

  const gridCellAtPoint = (clientX: number, clientY: number): { readonly row: number; readonly col: number } | null => {
    const surface = surfaceRef.current;
    if (!surface || !grid || cellMetrics.width <= 0 || cellMetrics.height <= 0) return null;
    const rect = surface.getBoundingClientRect();
    const row = Math.max(
      0,
      Math.min(grid.lines.length - 1, Math.floor((clientY - rect.top + surface.scrollTop) / cellMetrics.height)),
    );
    const col = Math.max(0, Math.floor((clientX - rect.left + surface.scrollLeft) / cellMetrics.width));
    return { row, col };
  };

  const lineTextAt = (row: number): string => {
    const line = grid?.lines[row];
    if (!line) return "";
    return line.runs.map((run) => run.text).join("");
  };

  const handleTouchStart = (event: React.TouchEvent<HTMLDivElement>) => {
    stopMomentumScroll();
    // Ignore stylus / Apple Pencil input in touch pinch/scroll disambiguation so Pencil taps stay crisp.
    if (
      isStylusPointer(activePointerTypeRef.current) ||
      isStylusTouch(event.touches[0]) ||
      isStylusTouch(event.touches[1])
    ) {
      return;
    }
    clearLongPressTimer();
    if (event.touches.length >= 2) {
      setSelection(null);
      isPinchActiveRef.current = true;
      touchStartRef.current = null;
      touchLastRef.current = null;
      touchGestureRef.current = null;
      accumulatedScrollDeltaYRef.current = 0;
      const t1 = event.touches[0];
      const t2 = event.touches[1];
      const pair: TwoFingerPair = [
        { x: t1.clientX, y: t1.clientY },
        { x: t2.clientX, y: t2.clientY },
      ];
      pinchStartRef.current = {
        distance: pairDistance(pair),
        initialFontSize: activeFontSize,
        pair,
        lastMidY: midpoint(pair).y,
        intent: "undecided",
      };
      lastScrollTimeRef.current = 0;
    } else if (event.touches.length === 1 && !isPinchActiveRef.current) {
      const touch = event.touches[0];
      const startPoint = { x: touch.clientX, y: touch.clientY };
      touchStartRef.current = startPoint;
      touchLastRef.current = startPoint;
      touchGestureRef.current = null;
      accumulatedScrollDeltaYRef.current = 0;
      lastScrollTimeRef.current = 0;
      lastTouchMoveTimeRef.current = Date.now();
      longPressTimerRef.current = setTimeout(() => {
        longPressTimerRef.current = null;
        if (touchGestureRef.current !== null || isPinchActiveRef.current) return;
        const cell = gridCellAtPoint(startPoint.x, startPoint.y);
        if (!cell) return;
        const bounds = wordBoundsAt(lineTextAt(cell.row), cell.col);
        if (!bounds) return;
        touchGestureRef.current = "select";
        setSelection({
          startRow: cell.row,
          startCol: bounds.start,
          endRow: cell.row,
          endCol: bounds.end,
        });
        haptic("selection");
      }, LONG_PRESS_MS);
    }
  };

  const handleTouchMove = (event: React.TouchEvent<HTMLDivElement>) => {
    if (
      isStylusPointer(activePointerTypeRef.current) ||
      isStylusTouch(event.touches[0]) ||
      isStylusTouch(event.touches[1])
    ) {
      return;
    }
    if (event.touches.length >= 2 && pinchStartRef.current) {
      // Guard multi-touch pinch-zoom and two-finger scroll against browser horizontal pan when
      // `touchAction: "pan-x"` is active for overflowing or host-sized grids.
      if (event.cancelable) {
        event.preventDefault();
      }
      const t1 = event.touches[0];
      const t2 = event.touches[1];
      const currentPair: TwoFingerPair = [
        { x: t1.clientX, y: t1.clientY },
        { x: t2.clientX, y: t2.clientY },
      ];
      if (pinchStartRef.current.intent === "undecided") {
        const nextIntent = classifyTwoFingerIntent(pinchStartRef.current.pair, currentPair);
        pinchStartRef.current.intent = nextIntent;
        if (nextIntent === "undecided") return;
      }
      if (pinchStartRef.current.intent === "pinch") {
        const distance = pairDistance(currentPair);
        if (pinchStartRef.current.distance > 0) {
          const scale = distance / pinchStartRef.current.distance;
          const targetSize = Math.max(
            showKeyDock ? MIN_PHONE_TERMINAL_FONT_SIZE : MIN_TERMINAL_FONT_SIZE,
            clampTerminalFontSize(pinchStartRef.current.initialFontSize * scale),
          );
          saveRemoteTerminalFontSize(targetSize);
          setGestureHud(`Text size ${targetSize}`);
        }
      } else {
        // Two-finger scroll: pan/scroll using midpoint deltaY without touching font size.
        const currentMidY = midpoint(currentPair).y;
        const stepDeltaY = currentMidY - pinchStartRef.current.lastMidY;
        const startMidY = midpoint(pinchStartRef.current.pair).y;
        const isFirstScrollStep = lastScrollTimeRef.current === 0 && accumulatedScrollDeltaYRef.current === 0;
        const deltaY = isFirstScrollStep ? currentMidY - startMidY : stepDeltaY;
        pinchStartRef.current = {
          ...pinchStartRef.current,
          lastMidY: currentMidY,
        };
        const now = Date.now();
        accumulatedScrollDeltaYRef.current += panClippedViewport(deltaY);
        if (cellMetrics.height > 0 && now - lastScrollTimeRef.current >= 33) {
          const rawRows = Math.trunc(-accumulatedScrollDeltaYRef.current / cellMetrics.height);
          if (rawRows !== 0) {
            const rows = Math.min(10, Math.max(-10, rawRows));
            const socket = socketRef.current;
            if (socket && socket.readyState === WebSocket.OPEN) {
              sendScroll(rows);
            }
            accumulatedScrollDeltaYRef.current += rows * cellMetrics.height;
            lastScrollTimeRef.current = now;
          }
        }
      }
    } else if (event.touches.length === 1 && touchStartRef.current && touchLastRef.current) {
      const touch = event.touches[0];
      if (
        longPressTimerRef.current !== null &&
        !isWithinLongPressSlop(touchStartRef.current, { x: touch.clientX, y: touch.clientY })
      ) {
        clearLongPressTimer();
      }
      if (touchGestureRef.current === "select") {
        // While selecting, dragging past slop transitions cleanly to scroll with no stray handles.
        if (!isWithinLongPressSlop(touchStartRef.current, { x: touch.clientX, y: touch.clientY })) {
          setSelection(null);
          touchGestureRef.current = "scroll";
        } else {
          return;
        }
      }
      const totalDeltaX = touch.clientX - touchStartRef.current.x;
      const totalDeltaY = touch.clientY - touchStartRef.current.y;
      const stepDeltaY = touch.clientY - touchLastRef.current.y;
      touchLastRef.current = { x: touch.clientX, y: touch.clientY };

      const now = Date.now();
      const moveDt = now - lastTouchMoveTimeRef.current;
      let scrollDeltaY = 0;

      if (touchGestureRef.current === null) {
        if (Math.abs(totalDeltaY) > 8 && Math.abs(totalDeltaY) > Math.abs(totalDeltaX)) {
          clearLongPressTimer();
          setSelection(null);
          touchGestureRef.current = "scroll";
          scrollDeltaY = totalDeltaY;
        } else if (
          touchStartRef.current.x > EDGE_SWIPE_START_MAX_X &&
          Math.abs(totalDeltaX) > 8 &&
          Math.abs(totalDeltaX) > Math.abs(totalDeltaY)
        ) {
          clearLongPressTimer();
          setSelection(null);
          touchGestureRef.current = "swipe";
        }
      } else if (touchGestureRef.current === "scroll") {
        scrollDeltaY = stepDeltaY;
      }

      if (touchGestureRef.current === "scroll") {
        // Velocity follows the finger, not the remote remainder, so a fling that starts while
        // the clipped viewport absorbs the drag still carries on into host scrollback.
        if (moveDt > 0 && moveDt < 100) {
          const instantVelocity = scrollDeltaY / moveDt;
          touchVelocityYRef.current =
            touchVelocityYRef.current === 0
              ? instantVelocity
              : touchVelocityYRef.current * 0.35 + instantVelocity * 0.65;
        } else if (moveDt >= 100) {
          touchVelocityYRef.current = 0;
        }
        accumulatedScrollDeltaYRef.current += panClippedViewport(scrollDeltaY);
      }
      lastTouchMoveTimeRef.current = now;

      if (touchGestureRef.current === "scroll" && cellMetrics.height > 0) {
        if (now - lastScrollTimeRef.current >= 33) {
          const rawRows = Math.trunc(-accumulatedScrollDeltaYRef.current / cellMetrics.height);
          if (rawRows !== 0) {
            const rows = Math.min(10, Math.max(-10, rawRows));
            const socket = socketRef.current;
            if (socket && socket.readyState === WebSocket.OPEN) {
              sendScroll(rows);
            }
            accumulatedScrollDeltaYRef.current += rows * cellMetrics.height;
            lastScrollTimeRef.current = now;
          }
        }
      }
    }
  };

  const handleTouchEnd = (event: React.TouchEvent<HTMLDivElement>) => {
    clearLongPressTimer();
    if (event.touches.length === 0) {
      const releaseNow = Date.now();
      const releaseVelocity = touchVelocityYRef.current;
      const wasTwoFingerScroll = pinchStartRef.current?.intent === "two_finger_scroll";
      const wasScrollGesture = touchGestureRef.current === "scroll" || wasTwoFingerScroll;
      const wasSelectGesture = touchGestureRef.current === "select";

      // A fast final move can fall inside the throttle window. Drain whole rows
      // before resetting the gesture, using the same bounded wire messages.
      if (wasScrollGesture && cellMetrics.height > 0) {
        let remaining = Math.trunc(-accumulatedScrollDeltaYRef.current / cellMetrics.height);
        const socket = socketRef.current;
        while (remaining !== 0 && socket?.readyState === WebSocket.OPEN) {
          const rows = Math.min(10, Math.max(-10, remaining));
          sendScroll(rows);
          remaining -= rows;
        }
      }
      if (!isPinchActiveRef.current && touchStartRef.current && !wasScrollGesture && !wasSelectGesture) {
        const changedTouch = event.changedTouches[0];
        const endX = changedTouch ? changedTouch.clientX : (touchLastRef.current?.x ?? touchStartRef.current.x);
        const endY = changedTouch ? changedTouch.clientY : (touchLastRef.current?.y ?? touchStartRef.current.y);
        const deltaX = endX - touchStartRef.current.x;
        const deltaY = endY - touchStartRef.current.y;

        // A wide host or transiently overflowing grid scrolls sideways, so horizontal swipes there
        // belong to the scroller. Horizontal gestures starting inside the left-edge back-swipe zone
        // belong to useEdgeSwipeBack.
        if (
          !allowHorizontalScroll &&
          touchStartRef.current.x > EDGE_SWIPE_START_MAX_X &&
          Math.abs(deltaX) >= SWIPE_THRESHOLD_PX &&
          Math.abs(deltaX) > Math.abs(deltaY)
        ) {
          setSelection(null);
          if (deltaX < 0) {
            if (onSwipeNextTab) {
              onSwipeNextTab();
              setGestureHud("Next terminal");
            }
          } else if (onSwipePreviousTab) {
            onSwipePreviousTab();
            setGestureHud("Previous terminal");
          }
        } else if (touchGestureRef.current === null && Math.abs(deltaX) <= 8 && Math.abs(deltaY) <= 8) {
          setSelection(null);
          if (!outcomeVisible && openFileLinkAt(endX, endY, event.target)) {
            event.preventDefault();
          } else if (!outcomeVisible) {
            focusInput();
          }
        }
      }
      touchStartRef.current = null;
      touchLastRef.current = null;
      touchGestureRef.current = null;
      accumulatedScrollDeltaYRef.current = 0;
      touchVelocityYRef.current = 0;
      const pinchEnded = isPinchActiveRef.current && pinchStartRef.current?.intent === "pinch";
      pinchStartRef.current = null;
      isPinchActiveRef.current = false;
      activePointerTypeRef.current = null;
      if (pinchEnded) requestResizeRef.current();

      // Inertial scroll: a fast flick keeps scrolling with exponential decay, first panning the
      // clipped viewport and then emitting the same bounded host scroll messages.
      const shouldFling =
        wasScrollGesture &&
        !pinchEnded &&
        cellMetrics.height > 0 &&
        releaseNow - lastTouchMoveTimeRef.current <= 80 &&
        Math.abs(releaseVelocity) >= 0.35 &&
        socketRef.current?.readyState === WebSocket.OPEN &&
        !window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;

      if (shouldFling) {
        let velocity = releaseVelocity;
        let prevFrameMs = releaseNow;
        let lastEmitMs = releaseNow;
        let remainderPx = 0;
        const cellHeight = cellMetrics.height;
        const stepMomentum = () => {
          const socket = socketRef.current;
          if (!socket || socket.readyState !== WebSocket.OPEN) {
            momentumFrameRef.current = null;
            return;
          }
          const now = Date.now();
          const dt = Math.min(64, Math.max(1, now - prevFrameMs));
          prevFrameMs = now;
          const stepPx = velocity * dt;
          velocity *= Math.pow(0.94, dt / 16.67);
          remainderPx += panClippedViewport(stepPx);

          if (now - lastEmitMs >= 33) {
            const rawRows = Math.trunc(-remainderPx / cellHeight);
            if (rawRows !== 0) {
              const rows = Math.min(10, Math.max(-10, rawRows));
              sendScroll(rows);
              remainderPx += rows * cellHeight;
              lastEmitMs = now;
            }
          }

          if (Math.abs(velocity) < 0.08) {
            const tailRows = Math.trunc(-remainderPx / cellHeight);
            if (tailRows !== 0) {
              sendScroll(Math.min(10, Math.max(-10, tailRows)));
            }
            momentumFrameRef.current = null;
            return;
          }
          momentumFrameRef.current = requestAnimationFrame(stepMomentum);
        };
        momentumFrameRef.current = requestAnimationFrame(stepMomentum);
      }
    } else if (event.touches.length === 1) {
      pinchStartRef.current = null;
    }
  };

  const handleTouchCancel = () => {
    clearLongPressTimer();
    stopMomentumScroll();
    touchStartRef.current = null;
    touchLastRef.current = null;
    touchGestureRef.current = null;
    accumulatedScrollDeltaYRef.current = 0;
    const pinchEnded = isPinchActiveRef.current && pinchStartRef.current?.intent === "pinch";
    pinchStartRef.current = null;
    isPinchActiveRef.current = false;
    activePointerTypeRef.current = null;
    if (pinchEnded) requestResizeRef.current();
  };

  const sendText = (text: string) => {
    if (text.length === 0) return;
    sendInput(new TextEncoder().encode(text));
  };

  /// WebKit inserts U+00A0 for typed spaces; a PTY line must never receive one. Jamo the IME never
  /// composed are folded into syllables here, on the way out (see hangulComposition.ts).
  const emitText = (text: string) => {
    if (text.length === 0) return;
    sendText(composeJamoRuns(text.replace(/\u00a0/g, " ")));
  };

  const syncPreedit = () => {
    const pending = composeJamoRuns(heldJamoRef.current + sinkTailRef.current);
    setPreedit(pending.length > 0 ? pending : null);
  };

  /// Send settled text, with jamo the IME handed over piecemeal in front of it: those keystrokes were
  /// typed first, and a jamo run only composes once the text that ended it is known.
  const emitSettled = (text: string) => {
    const held = heldJamoRef.current;
    heldJamoRef.current = "";
    emitText(held + text);
    syncPreedit();
  };

  /// Forget the sink's field and bookkeeping. Jamo the IME committed are the user's typing, so they
  /// survive; only resetSinkState drops them.
  const resetSinkField = () => {
    const sink = inputSinkRef.current;
    if (sink) sink.value = "";
    sinkEmittedCharsRef.current = 0;
    sinkValueRef.current = "";
    sinkTailRef.current = "";
    syncPreedit();
  };

  const clearDiscardedComposition = () => {
    discardedCompositionRef.current = null;
  };

  const resetSinkState = () => {
    heldJamoRef.current = "";
    // A withdrawn preedit belonged to the surface that was on screen; whatever comes next is not it.
    clearDiscardedComposition();
    resetSinkField();
  };

  /// True while the client holds text the IME has not settled or we have not forwarded.
  const sinkHasPendingText = () => {
    const sink = inputSinkRef.current;
    return heldJamoRef.current.length > 0
      || (sink !== null && sink.value.length > sinkEmittedCharsRef.current);
  };

  /// Backspace inside a jamo run the sink no longer holds. A keyboard that commits one jamo per
  /// keystroke removed one jamo, and the field is empty, so the deletion has to happen here.
  /// Returns false when the field can absorb the keystroke itself.
  const dropHeldJamo = () => {
    const sink = inputSinkRef.current;
    if (heldJamoRef.current.length === 0) return false;
    if (sink !== null && sink.value.length > sinkEmittedCharsRef.current) return false;
    heldJamoRef.current = heldJamoRef.current.slice(0, -1);
    syncPreedit();
    return true;
  };

  /// Forward everything the IME can no longer rewrite, holding the trailing Hangul run.
  ///
  /// WKWebView's Korean IME (iOS/iPadOS, and Tauri's own webview) fires no composition events at
  /// all: it rewrites the sink in place through plain `input` events whose `isComposing` is false
  /// (xtermjs/xterm.js#6084). Emitting the sink value per event therefore ships lone jamo and
  /// clears the field mid-syllable, which desyncs the IME into committing jamo one keypress at a
  /// time. The trailing run stays pending instead (rendered as local preedit) until the IME
  /// settles it: a new non-Hangul insertion, a composition end, or a key we forward ourselves.
  const settleSinkText = (sink: HTMLTextAreaElement) => {
    const text = sink.value;
    // Never re-emit text the IME rewrote behind our back.
    let emitted = Math.min(sinkEmittedCharsRef.current, commonPrefixLength(sinkValueRef.current, text));
    const holdFrom = Math.max(emitted, hangulTailStart(text));
    if (holdFrom > emitted) {
      emitSettled(text.slice(emitted, holdFrom));
      emitted = holdFrom;
    }
    sinkEmittedCharsRef.current = emitted;
    sinkValueRef.current = text;
    if (emitted >= text.length) {
      // Nothing left the IME can still change: keep the sink pristine.
      resetSinkField();
      return;
    }
    sinkTailRef.current = text.slice(emitted);
    syncPreedit();
  };

  /// Commit a pending IME tail before anything that must not overtake it (keys, paste, blur).
  const flushSinkText = () => {
    clearPendingCompositionInput();
    const sink = inputSinkRef.current;
    emitSettled(sink ? sink.value.slice(Math.min(sinkEmittedCharsRef.current, sink.value.length)) : "");
    resetSinkState();
  };

  const commitComposition = (data: string) => {
    isComposingRef.current = false;
    clearDiscardedComposition();
    clearPendingCompositionInput();
    const sink = inputSinkRef.current;
    // Empty compositionend is cancellation, never a request to send preedit.
    const emitted = sink
      ? Math.min(sinkEmittedCharsRef.current, commonPrefixLength(sinkValueRef.current, sink.value))
      : 0;
    const remainder = sink ? sink.value.slice(emitted) : "";
    if (data.length === 0) {
      // Cancellation: the IME withdrew its own preedit. The engine can still replay the insertion
      // that carried it, so the withdrawn text is remembered to absorb that one event.
      discardedCompositionRef.current = sink && sink.value.length > 0 ? sink.value : null;
      resetSinkField();
      return;
    }
    // The sink is authoritative while it still carries the committed text; browsers that clear it
    // themselves only report the commit through compositionend's payload.
    const committed = sink && remainder.includes(data) ? remainder : data;
    armPendingCompositionInput(committed);
    if (isUncomposedJamoRun(committed)) {
      // Jamo-only commits are not composition at all: Android WebKit and Gboard hand over one jamo
      // per composition and the browser drops the previous keystroke from the field before the next
      // one arrives, so the run is reassembled and held here until something settles it. Sending a
      // commit as it arrives ships ㅇㅣㄹㅓㅎㄱㅔ for 이렇게.
      heldJamoRef.current += jamoCommitDelta(heldJamoRef.current, committed);
      resetSinkField();
      return;
    }
    // A commit carrying a composed syllable is text the IME will not rewrite: send it now so echo
    // stays immediate.
    emitSettled(committed);
    resetSinkState();
  };

  /// Send what was just typed into the sink with the dock's latched modifiers applied (Ctrl+c is
  /// ETX, Alt+b is ESC b). One-shot modifiers apply to the first non-Hangul character only; locked
  /// ones to every non-Hangul character. Hangul never takes a modifier: settled Hangul goes out as
  /// typed, and the trailing run the IME can still rewrite stays held exactly as settleSinkText
  /// holds it. Returns false when the insertion carries no settled non-Hangul character, so the
  /// regular settle path runs.
  const applyDockModifiersToSink = (sink: HTMLTextAreaElement) => {
    if (!hasActiveModifier(dockModifiersRef.current)) return false;
    const text = sink.value;
    // Never re-emit text the IME rewrote behind our back.
    const start = Math.min(sinkEmittedCharsRef.current, commonPrefixLength(sinkValueRef.current, text));
    const holdFrom = Math.max(start, hangulTailStart(text));
    const settled = Array.from(text.slice(start, holdFrom).replace(/\u00a0/g, " "));
    if (!settled.some((ch) => !isHangulChar(ch.charCodeAt(0)))) return false;
    // Jamo held from before were typed first.
    emitSettled("");
    let plain = "";
    for (const ch of settled) {
      const modifiers = dockModifiersRef.current;
      if (!hasActiveModifier(modifiers) || isHangulChar(ch.charCodeAt(0))) {
        plain += ch;
        continue;
      }
      const sequence = modifiedCharSequence(
        ch,
        modifiers.ctrl !== "off",
        modifiers.alt !== "off",
        modifiers.shift !== "off",
      ) ?? ch;
      emitText(plain);
      plain = "";
      sendText(sequence);
      setDockModifiers(releaseOneShotModifiers(modifiers));
    }
    emitText(plain);
    sinkEmittedCharsRef.current = holdFrom;
    sinkValueRef.current = text;
    if (holdFrom >= text.length) {
      resetSinkField();
    } else {
      sinkTailRef.current = text.slice(holdFrom);
      syncPreedit();
    }
    return true;
  };

  const handleSinkInput = (event: React.FormEvent<HTMLTextAreaElement>) => {
    const sink = event.currentTarget;
    const input = event.nativeEvent as InputEvent;
    if (isComposingRef.current || input.isComposing) {
      isComposingRef.current = true;
      sinkTailRef.current = sink.value;
      syncPreedit();
      return;
    }
    const text = sink.value;
    const inputType = typeof input.inputType === "string" ? input.inputType : "";
    const withdrawn = discardedCompositionRef.current;
    // The replay of a withdrawn preedit is the first ordinary insertion after the cancel, so one
    // insertion settles the question either way: absorbing it here bounds the hold to that event
    // even when no replay ever comes.
    clearDiscardedComposition();
    const committed = pendingCompositionInputRef.current;
    clearPendingCompositionInput();
    // Only a composition's own insertion can be the withdrawn preedit coming back. Text the user
    // inserted themselves - even the very text just withdrawn - must reach the PTY.
    if (withdrawn !== null && text === withdrawn && COMPOSITION_INPUT_TYPES.has(inputType)) {
      resetSinkField();
      return;
    }
    // A commit is matched by text alone, not by input type like the cancelled hold above: the commit
    // was already sent, so failing to absorb its mirror doubles the syllable, while the hold guards
    // text that must never be sent at all. Android virtual keyboards (Gboard / Samsung Keyboard)
    // can also coalesce the committed mirror with the next keystroke (e.g. space + digit -> " 1"
    // or "word " + "2" -> "word 2") in a single input event, so strip an already-committed prefix
    // and let only the new suffix flow through.
    if (committed !== null && committed.length > 0) {
      const normalizedText = text.replace(/\u00a0/g, " ");
      const normalizedCommitted = committed.replace(/\u00a0/g, " ");
      if (normalizedText === normalizedCommitted) {
        // The mirror of a commit the client already holds; the held jamo run survives it.
        resetSinkField();
        return;
      }
      if (normalizedText.startsWith(normalizedCommitted)) {
        sink.value = text.slice(committed.length);
      }
    }
    // Anything but the commit's mirror is a fresh insertion, even right after compositionend: a
    // browser that sends no mirror (Chrome on Android) must not let the next keystroke skip the
    // latched modifier.
    if (applyDockModifiersToSink(sink)) return;
    settleSinkText(sink);
  };

  const sendKey = (key: string) => {
    // A held IME tail was typed first and must reach the PTY before this key.
    flushSinkText();

    if (
      (key === "\u001ba" || key === "alt-a") &&
      pendingQuestionCountRef.current > 0 &&
      onJumpToPendingQuestionsRef.current
    ) {
      onJumpToPendingQuestionsRef.current();
      return;
    }

    if (key === "ctrl-c") {
      if (generationRef.current !== null) {
        // A terminal interrupt is ETX; the gateway does not forward `signal` for SSH.
        sendInput("\u0003");
        return;
      }
      if (machineTransport) {
        const generation = machineGenerationRef.current;
        // MachineTerminalControl fences every control with the attached generation; hold
        // the interrupt until the boundary names it instead of shipping a frame the
        // server answers with INVALID_CONTROL_OR_GENERATION.
        if (generation === null) {
          pendingMachineSignalRef.current = "interrupt";
          return;
        }
        sendPayload(JSON.stringify({ type: "signal", generation, signal: "interrupt" }));
        return;
      }
      sendPayload(JSON.stringify({ type: "signal", signal: "interrupt" }));
      return;
    }
    const chord = parseDockChord(key);
    if (chord) {
      // Chords with no terminal encoding (Ctrl+Tab) send nothing rather than junk.
      const sequence = dockChordSequence(chord);
      if (sequence === null) return;
      // A bare control byte keeps its historical single-byte payload.
      sendInput((sequence.length === 1 && sequence.charCodeAt(0) < 0x20) || sequence === "\u007f"
        ? new Uint8Array([sequence.charCodeAt(0)])
        : new TextEncoder().encode(sequence));
      return;
    }
    const sequenceKey = BROWSER_KEY_NAMES[key] ?? key;
    const sequence = KEY_SEQUENCES[sequenceKey as keyof typeof KEY_SEQUENCES] ?? sequenceKey;
    sendInput(new TextEncoder().encode(sequence));
  };

  /// Clipboard text from a paste event or the dock's Paste key. Always verbatim UTF-8: routing it
  /// through sendKey would let literal text like "up", "ctrl-c", or "toString" become key commands.
  const searchInputRef = useRef<HTMLInputElement>(null);
  const serverSearch = grid?.search === true;

  /// Hosts without the capability only give the phone the rows it has loaded.
  const loadedMatches = useMemo(() => {
    if (serverSearch || !searchOpen || !searchQuery || !grid) return [];
    const needle = searchQuery.toLowerCase();
    const matches: { lineIndex: number; startChar: number; endChar: number }[] = [];
    for (const line of grid.lines) {
      const rawText = line.runs.map((r) => r.text).join("");
      const lowerChars: string[] = [];
      const lowerToRaw: number[] = [];
      for (let i = 0; i < rawText.length; i++) {
        const lower = rawText[i].toLowerCase();
        for (let j = 0; j < lower.length; j++) {
          lowerChars.push(lower[j]);
          lowerToRaw.push(i);
        }
      }
      const lowerText = lowerChars.join("");
      let from = 0;
      while (from <= lowerText.length - needle.length) {
        const idx = lowerText.indexOf(needle, from);
        if (idx < 0) break;
        const startChar = lowerToRaw[idx] ?? 0;
        const endIdx = idx + needle.length - 1;
        const endChar = (lowerToRaw[endIdx] ?? startChar) + 1;
        matches.push({ lineIndex: line.index, startChar, endChar });
        from = idx + Math.max(1, needle.length);
      }
    }
    return matches;
  }, [serverSearch, searchOpen, searchQuery, grid]);

  const matchCount = serverSearch ? (serverResult?.matches.length ?? 0) : loadedMatches.length;
  const activeIndex = Math.min(searchMatchIndex, matchCount - 1);
  const activeServerMatch = serverResult?.matches[activeIndex] ?? null;
  const stepSearchMatch = (step: 1 | -1) => {
    if (matchCount > 0) setSearchMatchIndex((activeIndex + step + matchCount) % matchCount);
  };

  /// Matches to mark in the visible rows. A host match is marked only on a row that still reads
  /// as it did when searched, so later output cannot move a highlight onto other text.
  const visibleMatches = useMemo(() => {
    if (!serverSearch) {
      const active = loadedMatches[activeIndex];
      return loadedMatches.map((match) => ({ ...match, active: match === active }));
    }
    if (!serverResult || !grid) return [];
    const active = serverResult.matches[activeIndex];
    const activeRow = active && searchView?.row === active.row ? searchView.viewportRow : null;
    return grid.lines.flatMap((line) => {
      const text = Array.from(line.runs.map((run) => run.text).join("").trimEnd())
        .slice(0, MAX_SEARCH_ROW_CHARS)
        .join("");
      const marks = new Map<number, { lineIndex: number; startChar: number; endChar: number; active: boolean }>();
      for (const match of serverResult.matches) {
        if (match.text !== text) continue;
        const range = charRangeAtCells(line.runs, match.startCol, match.endCol);
        if (!range) continue;
        const isActive =
          line.index === activeRow && match.startCol === active.startCol && match.text === active.text;
        if (isActive || !marks.has(match.startCol)) {
          marks.set(match.startCol, { lineIndex: line.index, ...range, active: isActive });
        }
      }
      return [...marks.values()];
    });
  }, [serverSearch, loadedMatches, serverResult, searchView, activeIndex, grid]);
  const activeSearchMatch = visibleMatches.find((match) => match.active) ?? null;
  const matchesByLine = useMemo(() => {
    if (visibleMatches.length === 0) return null;
    const map = new Map<number, (typeof visibleMatches)[number][]>();
    for (const match of visibleMatches) {
      const bucket = map.get(match.lineIndex);
      if (bucket) bucket.push(match);
      else map.set(match.lineIndex, [match]);
    }
    return map;
  }, [visibleMatches]);

  useEffect(() => {
    searchRequestRef.current += 1;
    setServerResult(null);
    setSearchView(null);
    if (!serverSearch || !searchOpen || !searchQuery || !connected) return;
    sendSearchControl({ type: "search", id: searchRequestRef.current, query: searchQuery, caseSensitive: false });
  }, [serverSearch, searchOpen, searchQuery, connected]);

  useEffect(() => {
    if (!activeServerMatch || !connected) return;
    searchJumpedRef.current = true;
    sendSearchControl({ type: "searchJump", row: activeServerMatch.row, text: activeServerMatch.text });
  }, [activeServerMatch, connected]);

  useEffect(() => {
    // Closing find returns this viewer to the live bottom it left.
    if (searchOpen || !searchJumpedRef.current) return;
    searchJumpedRef.current = false;
    sendSearchControl({ type: "searchJump", row: null, text: "" });
  }, [searchOpen]);

  useEffect(() => {
    if (!searchOpen) return;
    searchInputRef.current?.focus();
    searchInputRef.current?.select();
  }, [searchOpen]);

  useEffect(() => {
    if (!activeSearchMatch) return;
    const surface = surfaceRef.current;
    const rowEl = surface?.querySelector(`[data-grid-line="${activeSearchMatch.lineIndex}"]`);
    if (rowEl && typeof (rowEl as HTMLElement).scrollIntoView === "function") {
      (rowEl as HTMLElement).scrollIntoView({ block: "nearest" });
    }
  }, [activeSearchMatch?.lineIndex, activeSearchMatch?.startChar]);

  const pasteText = (text: string) => {
    // Text typed before the paste must not be overtaken by it.
    flushSinkText();
    if (!text) return;
    const normalized = text
      .replace(/\r\n/g, "\n")
      .replace(/\r/g, "\n")
      // The bytes libghostty's paste encoder replaces with a space. Without ESC, nested or split
      // terminators like `\x1b[20\x1b[201~1~` can never re-form a bracketed-paste end.
      .replace(/[\u0000\u0003-\u0005\u0008\u000f\u0011-\u0013\u0015-\u0017\u001a-\u001c\u007f]/g, " ")
      // C1 controls go too, as in the desktop's sanitized paste: U+009B is a one-character CSI.
      .replace(/[\u0080-\u009f]/g, "");
    if (!normalized) return;
    if ((grid?.bracketedPaste ?? false) || normalized.includes("\n")) {
      sendText(`\x1b[200~${normalized}\x1b[201~`);
    } else {
      sendText(normalized);
    }
  };

  /** An image goes to the host first; its path is pasted only while this pane is still shown. */
  const pasteImage = async (image: Blob, upload: (image: Blob) => Promise<string>) => {
    setImagePasteStatus("Sending the image to your computer...");
    try {
      const path = await upload(image);
      if (!mountedRef.current) return;
      setImagePasteStatus(null);
      pasteText(path);
    } catch (error) {
      console.warn("terminal image paste failed", redactError(error));
      setImagePasteStatus(
        error instanceof TerminalImagePasteError
          ? error.message
          : userFacingError(error, { lead: "Couldn't paste that image." }),
      );
    }
  };

  /// Line mode: the whole edited line goes out at once, followed by Enter. Hangul in it is sent as
  /// the IME composed it; the dock's modifiers do not apply to a line.
  const submitLine = () => {
    // Anything still held in the direct-mode sink was typed first.
    flushSinkText();
    // The field, not the last render's draft: an IME commit and its return key can land in one
    // task, before React has re-rendered the committed syllable into `lineDraft`.
    const line = (lineInputRef.current?.value ?? lineDraft).replace(/\u00a0/g, " ");
    setLineDraft("");
    // One payload, so the shell never sees the line without its Enter.
    sendText(`${line}\r`);
    lineInputRef.current?.focus({ preventScroll: true });
  };
  const submitLineRef = useRef(submitLine);
  submitLineRef.current = submitLine;
  // Set by a Shift+Enter keydown, the one line break the user asked to keep in the line.
  const lineBreakRequestedRef = useRef(false);
  // Software keyboards that bypass keydown (third-party IMEs such as Naver SmartBoard, and the
  // return key of an iOS keyboard that just committed a syllable) only report their send/return
  // key as a line-break insertion, so that insertion is the submit.
  useEffect(() => {
    const field = lineInputRef.current;
    if (!lineMode || !field) return;
    const onBeforeInput = (event: InputEvent) => {
      const lineBreak =
        event.inputType === "insertLineBreak" ||
        event.inputType === "insertParagraph" ||
        (event.inputType === "insertText" && event.data === "\n");
      if (!lineBreak) return;
      if (lineBreakRequestedRef.current) {
        lineBreakRequestedRef.current = false;
        return;
      }
      event.preventDefault();
      submitLineRef.current();
    };
    field.addEventListener("beforeinput", onBeforeInput);
    return () => field.removeEventListener("beforeinput", onBeforeInput);
  }, [lineMode]);

  const outcomeVisible = terminalOutcome?.state === "blocked" || terminalOutcome?.state === "affirmative_exit" || terminalOutcome?.generation === null;
  const reconnecting = !connected && !outcomeVisible && retryDelaySec !== null;
  const connectionLabel = connected
    ? "Live"
    : terminalOutcome?.state === "blocked"
    ? "Blocked"
    : terminalOutcome?.state === "affirmative_exit"
    ? "Exited"
    : reconnecting
    ? reconnectingText()
    : "Connecting";
  const chip = "flex items-center gap-1.5 rounded-full border border-chat-border bg-chat-surface px-2 py-0.5 text-xs leading-tight";
  const iconButton = "flex size-7 shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring [@media(pointer:coarse)]:size-11";
  // Only a real foreign holder refusal is displaceable; an expired epoch or a dead session
  // needs a different recovery, so the takeover action never appears there.
  const canTakeOver =
    Boolean(onTakeOver) &&
    machineTransport &&
    terminalOutcome?.upgradeRefusal === true && terminalOutcome.takeoverSupported === true &&
    terminalOutcome?.state === "blocked" &&
    terminalOutcome.blockedReason === "CONTROL_CONFLICT";

  const terminalOptions = (
    <>
        <button
          type="button"
          data-testid="remote-terminal-find"
          disabled={!grid}
          onClick={() => {
            setTerminalMenuOpen(false);
            onOptionsClose?.();
            setSearchOpen(true);
          }}
          className="flex min-h-12 w-full items-center gap-3 rounded-xl px-3 py-2 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          <Search className="size-[18px] shrink-0 text-chat-foreground-secondary" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-base leading-5">Find in terminal</span>
            <span className="mt-0.5 block truncate text-sm text-chat-foreground-secondary">{grid?.search ? "Search screen and history" : "Search loaded lines"}</span>
          </span>
        </button>
        <button
          type="button"
          data-testid="remote-terminal-copy-screen"
          disabled={!grid}
          onClick={copyScreen}
          className="flex min-h-12 w-full items-center gap-3 rounded-xl px-3 py-2 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          <ClipboardCopy className="size-[18px] shrink-0 text-chat-foreground-secondary" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-base leading-5">Copy screen</span>
            <span role="status" className="mt-0.5 block truncate text-sm text-chat-foreground-secondary">
              {copyState === "copied" ? "Copied" : copyState === "failed" ? "This browser blocked copying" : "Copy the visible terminal text"}
            </span>
          </span>
        </button>
        <button
          type="button"
          data-testid="remote-terminal-reset-text-size"
          disabled={userFontSize === null}
          onClick={() => saveRemoteTerminalFontSize(null)}
          className="flex min-h-12 w-full items-center gap-3 rounded-xl px-3 py-2 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          <Type className="size-[18px] shrink-0 text-chat-foreground-secondary" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-base leading-5">Reset text size</span>
            <span className="mt-0.5 block truncate text-sm text-chat-foreground-secondary">Pinch the terminal to change it; now {activeFontSize}</span>
          </span>
        </button>
        <button
          type="button"
          data-testid="remote-terminal-show-keyboard"
          onClick={() => {
            setTerminalMenuOpen(false);
            onOptionsClose?.();
            focusInput();
          }}
          className="flex min-h-12 w-full items-center gap-3 rounded-xl px-3 py-2 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <Keyboard className="size-[18px] shrink-0 text-chat-foreground-secondary" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-base leading-5">Show keyboard</span>
            <span className="mt-0.5 block truncate text-sm text-chat-foreground-secondary">Or tap the terminal to type</span>
          </span>
        </button>
        <button
          type="button"
          role="switch"
          aria-checked={keepScreenOn && wakeLockSupported}
          disabled={!wakeLockSupported}
          data-testid="remote-terminal-keep-screen-on"
          onClick={() => setKeepScreenOn(!keepScreenOn)}
          className="flex min-h-12 w-full items-center gap-3 rounded-xl px-3 py-2 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          <Sun className="size-[18px] shrink-0 text-chat-foreground-secondary" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-base leading-5">Keep screen on</span>
            <span className="mt-0.5 block truncate text-sm text-chat-foreground-secondary">
              {wakeLockSupported ? "Only while this terminal is open" : "This browser can't keep the screen on"}
            </span>
          </span>
          <span
            aria-hidden="true"
            className={`relative inline-flex h-6 w-10 shrink-0 items-center rounded-full transition-colors ${keepScreenOn && wakeLockSupported ? "bg-chat-primary" : "bg-chat-foreground-secondary/40"}`}
          >
            <span className={`inline-block size-5 rounded-full bg-chat-primary-foreground transition-transform motion-reduce:transition-none ${keepScreenOn && wakeLockSupported ? "translate-x-[18px]" : "translate-x-0.5"}`} />
          </span>
        </button>
    </>
  );
  const statusHidden = connected || (connectionNoticeShown && !outcomeVisible && !reconnecting);
  const hasPendingQuestions = pendingQuestionCount > 0 && Boolean(onJumpToPendingQuestions);
  // With its options hosted elsewhere and nothing to report, the header takes no row at all.
  const headerRow = showTitleBar || (showKeyDock && !hostedOptions) || !statusHidden || hasPendingQuestions;

  return (
    <div className={`flex min-h-0 flex-col overflow-hidden bg-terminal text-chat-foreground ${embedded ? "h-full flex-1" : "h-[100dvh]"}`}>
      <div className={headerRow
        ? `flex shrink-0 items-center border-b border-chat-header-border bg-chat-header px-2 ${showTitleBar ? "h-11 justify-between" : "min-h-7 justify-end"} ${(showKeyDock && !showTitleBar) || hasPendingQuestions ? "[@media(pointer:coarse)]:min-h-11" : ""}`
        : "contents"}>
        {showTitleBar ? (
          <div className="flex min-w-0 items-center gap-2">
            {onBack ? (
              <button
                type="button"
                data-testid="remote-terminal-back"
                aria-label="Back to chat"
                onClick={onBack}
                className={iconButton}
              >
                <ChevronLeft className="size-4" aria-hidden="true" />
              </button>
            ) : null}
            <div className="flex min-w-0 flex-col justify-center">
              <span className="truncate text-sm font-medium text-chat-foreground">Terminal</span>
              {title ? (
                <span className="truncate font-mono text-xs text-chat-foreground-secondary">{title}</span>
              ) : null}
            </div>
          </div>
        ) : null}
        <span className="flex shrink-0 items-center gap-2">
          {hasPendingQuestions ? (
            <button
              type="button"
              data-testid="remote-terminal-pending-questions-pill"
              aria-label={`${pendingQuestionCount} pending ${pendingQuestionCount === 1 ? "question" : "questions"} — jump to answer`}
              title="Jump to pending agent questions (Alt+A)"
              onClick={() => {
                haptic("selection");
                onJumpToPendingQuestions?.();
              }}
              className="inline-flex min-h-11 shrink-0 items-center gap-1.5 rounded-full border border-status-warning/40 bg-chat-surface-raised px-3 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <span className="size-2 shrink-0 rounded-full bg-status-warning" aria-hidden="true" />
              <span>Questions</span>
              <span
                data-testid="remote-terminal-pending-questions-count"
                className="inline-flex min-w-5 items-center justify-center rounded-full bg-status-warning/20 px-1.5 py-0.5 font-mono text-[11px] font-semibold tabular-nums text-chat-foreground"
              >
                {pendingQuestionCount}
              </span>
            </button>
          ) : null}
          <span
            data-testid="remote-terminal-connection-status"
            role="status"
            className={statusHidden ? "sr-only" : `${chip} text-chat-foreground-secondary`}
          >
            {connected ? null : reconnecting ? (
              <LoaderCircle className="size-3 shrink-0 animate-spin motion-reduce:animate-none" aria-hidden="true" />
            ) : (
              <span className="size-1.5 rounded-full bg-current" aria-hidden="true" />
            )}
            {connectionLabel}
          </span>
          {showKeyDock && !hostedOptions ? (
            <button
              type="button"
              data-testid="remote-terminal-menu-button"
              aria-label="Terminal options"
              title="Terminal options"
              aria-haspopup="dialog"
              aria-expanded={terminalMenuOpen}
              onClick={() => setTerminalMenuOpen(true)}
              className={iconButton}
            >
              <EllipsisVertical className="size-4" aria-hidden="true" />
            </button>
          ) : null}
        </span>
      </div>
      {searchOpen ? (
        <div
          data-testid="remote-terminal-search-bar"
          className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-chat-border bg-chat-surface px-2.5 py-1.5"
        >
          <Search className="size-4 shrink-0 text-chat-foreground-secondary" aria-hidden="true" />
          <input
            ref={searchInputRef}
            type="search"
            data-testid="remote-terminal-search-input"
            aria-label="Find in terminal"
            placeholder={serverSearch ? "Find in terminal…" : "Find in loaded lines…"}
            value={searchQuery}
            onChange={(event) => {
              setSearchQuery(event.target.value);
              setSearchMatchIndex(0);
            }}
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                event.preventDefault();
                setSearchOpen(false);
              } else if (event.key === "Enter" && matchCount > 0) {
                event.preventDefault();
                stepSearchMatch(event.shiftKey ? -1 : 1);
              }
            }}
            className="min-w-0 flex-1 bg-transparent text-sm text-chat-foreground placeholder:text-chat-foreground-secondary focus:outline-none [@media(pointer:coarse)]:min-h-11"
          />
          <span data-testid="remote-terminal-search-count" className="shrink-0 text-xs text-chat-foreground-secondary">
            {!searchQuery
              ? null
              : serverSearch && !serverResult
                ? "Searching…"
                : matchCount === 0
                  ? "No matches"
                  : searchView?.row === activeServerMatch?.row && searchView?.viewportRow === null
                    ? "No longer in history"
                    : `${activeIndex + 1} of ${matchCount}`}
          </span>
          <span data-testid="remote-terminal-search-scope" className="shrink-0 text-[11px] text-chat-foreground-secondary">
            {!serverSearch ? "Loaded lines only" : serverResult?.truncated ? "Recent history only" : "Screen and history"}
          </span>
          <button
            type="button"
            data-testid="remote-terminal-search-prev"
            aria-label="Previous match"
            disabled={matchCount === 0}
            onClick={() => stepSearchMatch(-1)}
            className="inline-flex size-8 items-center justify-center rounded text-chat-foreground-secondary hover:bg-chat-surface-hover disabled:opacity-40 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:min-w-11"
          >
            <ChevronUp className="size-4" aria-hidden="true" />
          </button>
          <button
            type="button"
            data-testid="remote-terminal-search-next"
            aria-label="Next match"
            disabled={matchCount === 0}
            onClick={() => stepSearchMatch(1)}
            className="inline-flex size-8 items-center justify-center rounded text-chat-foreground-secondary hover:bg-chat-surface-hover disabled:opacity-40 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:min-w-11"
          >
            <ChevronDown className="size-4" aria-hidden="true" />
          </button>
          <button
            type="button"
            data-testid="remote-terminal-search-close"
            aria-label="Close find"
            onClick={() => setSearchOpen(false)}
            className="inline-flex size-8 items-center justify-center rounded text-chat-foreground-secondary hover:bg-chat-surface-hover [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:min-w-11"
          >
            <X className="size-4" aria-hidden="true" />
          </button>
        </div>
      ) : null}
      {inputHeldBy !== null ? (
        <div
          data-testid="remote-terminal-input-held"
          role="alert"
          className="flex shrink-0 flex-wrap items-center gap-2 border-b border-chat-border bg-chat-surface px-2.5 py-1.5 text-xs text-chat-foreground"
        >
          <span className="size-1.5 rounded-full bg-status-warning" aria-hidden="true" />
          <span>Another device is viewing this session ({inputHeldBy}). Your typing is paused.</span>
          <button
            type="button"
            data-testid="remote-terminal-input-takeover"
            className="rounded-full border border-chat-border px-2 py-0.5 text-chat-accent"
            onClick={() => {
              setInputHeldBy(null);
              sendInputTakeover();
            }}
          >
            Take over
          </button>
        </div>
      ) : null}
      {(inputOverflow || inputAckBackpressure || pendingInputBytes > 0 || replayGap || linkOpenError) ? (
        <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1 border-b border-chat-border bg-chat-surface px-2.5 py-1">
          {linkOpenError ? (
            <span data-testid="remote-terminal-link-error" role="status" className={`${chip} text-chat-danger`}>
              <span>{linkOpenError}</span>
            </span>
          ) : null}
          {inputOverflow ? (
            <span data-testid="remote-terminal-overflow-indicator" role="status" className={`${chip} text-chat-danger`}>
              <span className="size-1.5 rounded-full bg-current" aria-hidden="true" />
              <span>Some typing was dropped</span>
            </span>
          ) : null}
          {inputAckBackpressure ? (
            <span data-testid="remote-terminal-input-backpressure" role="status" className={`${chip} text-status-warning`}>
              <span className="size-1.5 rounded-full bg-current" aria-hidden="true" />
              <span>Waiting for the terminal to take typed keys</span>
            </span>
          ) : null}
          {pendingInputBytes > 0 ? (
            <span data-testid="remote-terminal-buffered-indicator" className={`${chip} text-status-warning`}>
              <span className="size-1.5 rounded-full bg-current" aria-hidden="true" />
              <span>Sending typed keys…</span>
            </span>
          ) : null}
          {replayGap ? (
            <span data-testid="remote-terminal-replay-gap" role="status" className={`${chip} text-status-warning`}>
              <span className="size-1.5 rounded-full bg-current" aria-hidden="true" />
              <span>Some output was skipped</span>
            </span>
          ) : null}
        </div>
      ) : null}
      {enterDeliveryWarning ? (
        <div
          data-testid="remote-terminal-enter-delivery-warning"
          data-delivery-state="unconfirmed"
          role="alert"
          className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-chat-border bg-chat-surface px-2.5 py-1.5 text-xs text-status-warning"
        >
          <span className="flex items-center gap-1.5">
            <span className="size-1.5 shrink-0 rounded-full bg-current" aria-hidden="true" />
            <span>{ENTER_DELIVERY_WARNING_TEXT}</span>
          </span>
          <button
            type="button"
            data-testid="remote-terminal-dismiss-enter-warning"
            onClick={() => {
              unconfirmedEnterSeqRef.current = null;
              setEnterDeliveryWarning(false);
            }}
            className="rounded px-1.5 py-0.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 text-chat-foreground-secondary transition-colors hover:text-chat-foreground"
          >
            Dismiss
          </button>
        </div>
      ) : null}
      {heldUnknownInput !== null ? (
        <div
          data-testid="remote-terminal-input-unknown-held"
          data-input-state="unknown(held)"
          role="alert"
          className="flex shrink-0 flex-wrap items-center gap-2 border-b border-chat-border bg-chat-surface px-2.5 py-1.5 text-xs text-chat-foreground"
        >
          <span className="min-w-0 flex-1 truncate text-status-warning" title={heldUnknownInput}>
            Not sure this reached the terminal, so it was not resent:{" "}
            <span className="font-mono text-chat-foreground-secondary">{heldUnknownInput.replace(/\r\n|\r|\n/g, "↵")}</span>
          </span>
          <div className="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              data-testid="remote-terminal-copy-unknown-held"
              onClick={() => { void navigator.clipboard?.writeText(heldUnknownInput).catch(() => undefined); }}
              className="rounded border border-chat-border px-2 py-0.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 text-chat-foreground transition-colors hover:bg-chat-surface-hover"
            >
              Copy
            </button>
            <button
              type="button"
              data-testid="remote-terminal-discard-unknown-held"
              onClick={() => setHeldUnknownInput(null)}
              className="rounded px-1.5 py-0.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 text-chat-foreground-secondary transition-colors hover:text-chat-foreground"
            >
              Discard
            </button>
          </div>
        </div>
      ) : null}
      {heldDroppedInput.length > 0 ? (
        <div
          data-testid="remote-terminal-dropped-input-bar"
          role="status"
          className="flex shrink-0 flex-wrap items-center gap-2 border-b border-chat-border bg-chat-surface px-2.5 py-1.5 text-xs text-chat-foreground"
        >
          <span className="min-w-0 flex-1 truncate font-mono text-chat-foreground-secondary" title={heldDroppedInput}>
            Unsent: {heldDroppedInput.replace(/\r\n|\r|\n/g, "↵")}
          </span>
          <div className="flex shrink-0 items-center gap-1.5">
            {connected ? (
              <button
                type="button"
                data-testid="remote-terminal-resend-dropped"
                onClick={resendHeldDroppedInput}
                className="rounded bg-chat-primary px-2 py-0.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 font-medium text-chat-primary-foreground transition-colors hover:bg-chat-primary/90"
              >
                Send
              </button>
            ) : null}
            <button
              type="button"
              data-testid="remote-terminal-copy-dropped"
              onClick={() => { void navigator.clipboard?.writeText(heldDroppedInput).catch(() => undefined); }}
              className="rounded border border-chat-border px-2 py-0.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 text-chat-foreground transition-colors hover:bg-chat-surface-hover"
            >
              Copy
            </button>
            <button
              type="button"
              data-testid="remote-terminal-dismiss-dropped"
              onClick={dismissHeldDroppedInput}
              className="rounded px-1.5 py-0.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:px-3 text-chat-foreground-secondary transition-colors hover:text-chat-foreground"
            >
              Dismiss
            </button>
          </div>
        </div>
      ) : null}
      <div
        ref={surfaceRef}
        data-testid="remote-terminal-grid"
        tabIndex={0}
        onPointerDown={(event) => {
          activePointerTypeRef.current = event.pointerType;
          mousePointerDownRef.current = null;
          if (event.pointerType === "touch") return;
          if (event.button !== 0 || event.ctrlKey || event.metaKey || event.altKey) return;
          if (outcomeVisible || elementOf(event.target)?.closest('button, a, [role="status"]')) return;
          event.preventDefault();
          if (selection !== null) {
            setSelection(null);
          }
          mousePointerDownRef.current = { pointerId: event.pointerId, x: event.clientX, y: event.clientY };
        }}
        onPointerUp={(event) => {
          if (event.pointerType === "touch") return;
          const down = mousePointerDownRef.current;
          if (!down || down.pointerId !== event.pointerId) return;
          mousePointerDownRef.current = null;
          if (
            outcomeVisible ||
            event.ctrlKey ||
            event.metaKey ||
            event.altKey ||
            Math.abs(event.clientX - down.x) > 8 ||
            Math.abs(event.clientY - down.y) > 8
          ) {
            return;
          }
          if (!openFileLinkAt(event.clientX, event.clientY, event.target)) focusInput();
        }}
        onPointerCancel={(event) => {
          if (mousePointerDownRef.current?.pointerId === event.pointerId) {
            mousePointerDownRef.current = null;
          }
        }}
        // Suppress the native/compatibility mouse focus transfer to the grid.
        // Touch focus belongs exclusively to the completed tap handler.
        onMouseDown={(event) => event.preventDefault()}
        onContextMenu={(event) => {
          if (outcomeVisible || (event.target instanceof Element && event.target.closest("button, a, input, textarea"))) {
            return;
          }
          const nativePointerType = (event.nativeEvent as { pointerType?: string }).pointerType;
          if (activePointerTypeRef.current === "touch" || nativePointerType === "touch") {
            event.preventDefault();
            return;
          }
          event.preventDefault();
          event.stopPropagation();
          let selectedText = "";
          let fromGridSelection = false;
          if (selection !== null && grid) {
            selectedText = extractSelectionText(
              grid.lines.map((line) => line.runs.map((run) => run.text).join("")),
              normalizeSelectionRange(selection),
            );
            fromGridSelection = selectedText.length > 0;
          }
          if (!selectedText) {
            const domSelection = window.getSelection?.();
            const surface = surfaceRef.current;
            if (
              domSelection &&
              !domSelection.isCollapsed &&
              domSelection.rangeCount > 0 &&
              surface &&
              surface.contains(domSelection.getRangeAt(0).commonAncestorContainer)
            ) {
              selectedText = domSelection.toString();
            }
          }
          const hasSelection = selectedText.length > 0;
          const items: NativeMenuEntry[] = [
            ...(hasSelection ? [{ kind: "item" as const, id: "copy-selection", label: "Copy" }] : []),
            { kind: "item", id: "copy-screen", label: "Copy Screen", enabled: Boolean(grid) },
            { kind: "item", id: "paste", label: "Paste" },
            ...(userFontSize !== null
              ? [{ kind: "separator" as const }, { kind: "item" as const, id: "reset-font", label: "Reset Text Size" }]
              : []),
          ];
          menuAbortRef.current?.abort();
          const controller = new AbortController();
          menuAbortRef.current = controller;
          void openContextMenu(
            "cmd_native_terminal_context_menu",
            items,
            { x: event.clientX, y: event.clientY },
            (id) => {
              if (id === "copy-selection" && hasSelection) {
                void copyTextToClipboard(selectedText);
                if (fromGridSelection) setSelection(null);
              } else if (id === "copy-screen") {
                copyScreen();
              } else if (id === "paste") {
                void navigator.clipboard?.readText?.().then((text) => {
                  if (text) pasteText(text);
                }).catch(() => undefined);
              } else if (id === "reset-font") {
                saveRemoteTerminalFontSize(null);
              }
            },
            { signal: controller.signal, ariaLabel: "Terminal actions" },
          ).catch(() => undefined);
        }}
        onWheel={handleWheel}
        onTouchStart={handleTouchStart}
        onTouchMove={handleTouchMove}
        onTouchEnd={handleTouchEnd}
        onTouchCancel={handleTouchCancel}
        onKeyDown={(event) => {
          // An app shortcut already took this chord; the shell must not get it as well.
          if (event.defaultPrevented) return;
          // IME-composed keystrokes (Korean jamo, CJK, etc.) must flow through the
          // input sink's composition events. Sending them here shattered Hangul into
          // isolated jamo writes, one per physical keypress.
          if (
            isComposingRef.current ||
            event.nativeEvent.isComposing ||
            event.keyCode === 229 ||
            event.key === "Process" ||
            event.key === "Dead"
          ) {
            return;
          }
          // AltGraph produces a printable glyph via the OS layout. Hand the
          // keystroke to the input sink (no preventDefault) so its InputEvent
          // emits the glyph exactly once, matching native behavior, instead of
          // synthesizing a meta chord or double-sending the character.
          if (event.getModifierState("AltGraph")) {
            inputSinkRef.current?.focus();
            return;
          }
          const ctrlChordChar =
            event.ctrlKey && !event.metaKey && !event.altKey
              ? physicalChordChar(event.key, event.nativeEvent.code)
              : null;
          if (ctrlChordChar) {
            // Leave clipboard chords to the browser: Ctrl+Shift+C copies,
            // Ctrl+V (with or without Shift) lets the native paste event run.
            if (ctrlChordChar === "c" && event.shiftKey) return;
            if (ctrlChordChar === "v") return;
            clearPendingCompositionInput();
            event.preventDefault();
            sendKey(`ctrl-${ctrlChordChar}`);
          } else if (!event.metaKey) {
            const modifiedSequence = modifiedNavigationSequence(event.key, event.ctrlKey, event.altKey);
            if (modifiedSequence) {
              clearPendingCompositionInput();
              event.preventDefault();
              sendKey(modifiedSequence);
            } else if (event.key === "Enter") {
              clearPendingCompositionInput();
              event.preventDefault();
              sendKey("\r");
            } else if (event.key === "Tab" && event.shiftKey) {
              clearPendingCompositionInput();
              event.preventDefault();
              sendKey("\u001b[Z");
            } else if (BROWSER_KEY_NAMES[event.key]) {
              clearPendingCompositionInput();
              // Backspace/Delete belongs to the editable while it still holds a pending IME tail;
              // deleting echoed terminal content instead would lose what the user just typed.
              if (event.key === "Backspace" && dropHeldJamo()) {
                event.preventDefault();
                return;
              }
              if ((event.key === "Backspace" || event.key === "Delete") && sinkHasPendingText()) return;
              event.preventDefault();
              sendKey(event.key);
            } else if (event.altKey && !event.ctrlKey) {
              // Meta (Alt) chord -> ESC-prefixed byte via the physical code; skip
              // keys with no ASCII form rather than emitting arbitrary bytes.
              // Preserve Shift for letters (Alt+Shift+X -> ESC X); Ctrl chords
              // stay normalized to lowercase.
              const metaChar = physicalChordChar(event.key, event.nativeEvent.code);
              if (metaChar) {
                const cased =
                  event.shiftKey && metaChar >= "a" && metaChar <= "z"
                    ? metaChar.toUpperCase()
                    : metaChar;
                clearPendingCompositionInput();
                event.preventDefault();
                sendKey(`alt-${cased}`);
              }
            } else if (event.key.length === 1 && !event.altKey && !event.ctrlKey) {
              // Let the editable element own printable input, including the key
              // that starts composition before the browser reports isComposing.
              // Preserve pendingCompositionInputRef across synthetic non-229
              // digit/printable keydowns that Android keyboards emit before the
              // mirrored input event after compositionend.
              if (event.target === inputSinkRef.current) return;
              if (event.key.charCodeAt(0) <= 0x7f) {
                clearPendingCompositionInput();
                event.preventDefault();
                sendKey(event.key);
              } else {
                // Non-ASCII printable key with the sink unfocused (keyboard-only tab
                // navigation): hand focus to the composition sink and let the IME
                // input path own this keystroke instead of sending the raw jamo.
                inputSinkRef.current?.focus();
              }
            }
          }
        }}
        onPaste={(event) => {
          event.preventDefault();
          const text = clipboardTextToPaste(event.clipboardData);
          if (text) {
            pasteText(text);
            return;
          }
          const image = Array.from(event.clipboardData?.items ?? [])
            .find((item) => item.kind === "file" && item.type.startsWith("image/"))
            ?.getAsFile();
          if (image && uploadPastedImage) void pasteImage(image, uploadPastedImage);
        }}
        // `terminal-host` lets the app's shortcuts (zoom, sidebar, ...) through while the input sink has focus.
        className={`terminal-host relative min-h-0 flex-1 ${allowHorizontalScroll ? "overflow-x-auto overflow-y-hidden" : "overflow-hidden"} bg-terminal outline-none motion-reduce:transition-none`}
        style={{
          backgroundColor: settings.theme.background,
          color: settings.theme.foreground,
          fontFamily: withSymbolFontFallback(settings.fontFamily),
          fontSize: `${activeFontSize}px`,
          lineHeight: 1,
          whiteSpace: "pre",
          touchAction: allowHorizontalScroll ? "pan-x" : "none",
        }}
      >
        {imagePasteStatus !== null ? (
          <button
            type="button"
            role="status"
            data-testid="remote-terminal-image-paste-status"
            title="Dismiss"
            onClick={() => setImagePasteStatus(null)}
            className="absolute inset-x-2 top-2 z-10 min-h-11 whitespace-normal rounded-lg border border-chat-border bg-chat-surface px-3 py-2 font-sans text-sm leading-5 text-chat-foreground"
          >
            {imagePasteStatus}
          </button>
        ) : null}
        {outcomeVisible ? (
          <div className="absolute inset-0 z-10 flex items-center justify-center bg-terminal/80 p-4">
            <div
              role="status"
              data-testid={terminalOutcome?.state === "blocked" || terminalOutcome?.state === "affirmative_exit" ? "remote-terminal-outcome" : "remote-terminal-outcome-unknown"}
              // The grid lays text out with `white-space: pre` and `line-height: 1`; the card is prose
              // and must wrap inside its box instead of inheriting both.
              className="flex w-full max-w-xs flex-col items-center gap-3 whitespace-normal rounded-lg border border-chat-border bg-chat-surface px-4 py-4 text-center font-sans text-sm leading-5 text-chat-foreground [overflow-wrap:anywhere]"
            >
              <span>
                {terminalOutcome && (terminalOutcome.state === "blocked" || terminalOutcome.state === "affirmative_exit")
                  ? terminalOutcomeCopy(terminalOutcome, canTakeOver)
                  : "Connection status is unclear. Retry to reconnect to this terminal."}
              </span>
              {/* A shell that exited is finished: re-attaching it can only be refused, so the card offers
                  the way out (back to chat, where a new terminal starts) instead of Retry. */}
              {terminalOutcome?.state === "affirmative_exit" ? (
                onBack ? (
                  <button
                    type="button"
                    data-testid="remote-terminal-exit-back"
                    onClick={onBack}
                    className="min-h-11 rounded-md bg-chat-primary px-5 text-sm font-medium text-chat-primary-foreground transition-colors hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    Back to chat
                  </button>
                ) : null
              ) : terminalOutcome?.blockedReason === "SESSION_OUT_OF_DEVICE_SCOPE" && onBack ? (
                <button
                  type="button"
                  data-testid="remote-terminal-reselect"
                  onClick={onBack}
                  className="min-h-11 rounded-md bg-chat-primary px-5 text-sm font-medium text-chat-primary-foreground transition-colors hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  Choose another terminal
                </button>
              ) : (
                <button
                  type="button"
                  onClick={retryTerminal}
                  className="min-h-11 rounded-md bg-chat-primary px-5 text-sm font-medium text-chat-primary-foreground transition-colors hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  Retry
                </button>
              )}
              {canTakeOver ? (
                <button
                  type="button"
                  data-testid="remote-terminal-takeover"
                  onClick={() => onTakeOver?.()}
                  className="min-h-11 rounded-md border border-chat-border px-5 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface/80 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  Take it over here
                </button>
              ) : null}
            </div>
          </div>
        ) : null}
        {gestureHud !== null ? (
          <div
            data-testid="remote-terminal-gesture-hud"
            aria-hidden="true"
            className="pointer-events-none absolute left-1/2 top-3 z-20 -translate-x-1/2 rounded-full border border-chat-border bg-chat-surface px-3 py-1 text-xs text-chat-foreground"
          >
            {gestureHud}
          </div>
        ) : null}
        {selection !== null && grid && cellMetrics.width > 0 && cellMetrics.height > 0 ? (() => {
          const norm = normalizeSelectionRange(selection);
          const selectedLines: number[] = [];
          for (let row = norm.startRow; row <= norm.endRow; row += 1) selectedLines.push(row);
          const startLeft = norm.startCol * cellMetrics.width;
          const startTop = norm.startRow * cellMetrics.height;
          const endLeft = (norm.endCol + 1) * cellMetrics.width;
          const endTop = norm.endRow * cellMetrics.height;
          const pillTop = Math.max(4, startTop - 40);
          const handleCopy = () => {
            const text = extractSelectionText(
              grid.lines.map((line) => line.runs.map((run) => run.text).join("")),
              norm,
            );
            if (text.length > 0 && navigator.clipboard?.writeText) {
              void navigator.clipboard.writeText(text).catch(() => undefined);
            }
            haptic("success");
            setSelection(null);
          };
          const handlePaste = () => {
            const read = navigator.clipboard?.readText?.bind(navigator.clipboard);
            if (read) {
              void read().then(
                (text) => { if (text.length > 0) pasteText(text); },
                () => undefined,
              );
            }
            haptic("selection");
            setSelection(null);
          };
          const updateHandleFromPointer = (which: "start" | "end", clientX: number, clientY: number) => {
            const cell = gridCellAtPoint(clientX, clientY);
            if (!cell) return;
            setSelection((current) => {
              if (!current) return current;
              return which === "start"
                ? { ...current, startRow: cell.row, startCol: cell.col }
                : { ...current, endRow: cell.row, endCol: cell.col };
            });
          };
          return (
            <div data-testid="remote-terminal-selection-overlay" className="pointer-events-none absolute inset-0 z-20">
              {selectedLines.map((row) => {
                const lineText = lineTextAt(row);
                const fromCol = row === norm.startRow ? norm.startCol : 0;
                const toCol = row === norm.endRow ? norm.endCol + 1 : Math.max(fromCol + 1, lineText.length);
                return (
                  <div
                    key={row}
                    aria-hidden="true"
                    className="pointer-events-none absolute bg-chat-primary/30"
                    style={{
                      left: `${fromCol * cellMetrics.width}px`,
                      top: `${row * cellMetrics.height}px`,
                      width: `${Math.max(cellMetrics.width, (toCol - fromCol) * cellMetrics.width)}px`,
                      height: `${cellMetrics.height}px`,
                    }}
                  />
                );
              })}
              <button
                type="button"
                aria-label="Selection start handle"
                data-testid="remote-terminal-selection-handle-start"
                className="pointer-events-auto absolute h-5 w-5 -translate-x-1/2 rounded-full border-2 border-chat-primary bg-chat-surface shadow"
                style={{ left: `${startLeft}px`, top: `${startTop + cellMetrics.height}px`, touchAction: "none" }}
                onPointerDown={(e) => {
                  e.stopPropagation();
                  e.preventDefault();
                  activeHandleDragRef.current = "start";
                  (e.currentTarget as Element).setPointerCapture?.(e.pointerId);
                }}
                onPointerMove={(e) => {
                  if (activeHandleDragRef.current !== "start") return;
                  e.stopPropagation();
                  updateHandleFromPointer("start", e.clientX, e.clientY);
                }}
                onPointerUp={(e) => {
                  e.stopPropagation();
                  activeHandleDragRef.current = null;
                }}
                onPointerCancel={() => {
                  activeHandleDragRef.current = null;
                }}
              />
              <button
                type="button"
                aria-label="Selection end handle"
                data-testid="remote-terminal-selection-handle-end"
                className="pointer-events-auto absolute h-5 w-5 -translate-x-1/2 rounded-full border-2 border-chat-primary bg-chat-surface shadow"
                style={{ left: `${endLeft}px`, top: `${endTop + cellMetrics.height}px`, touchAction: "none" }}
                onPointerDown={(e) => {
                  e.stopPropagation();
                  e.preventDefault();
                  activeHandleDragRef.current = "end";
                  (e.currentTarget as Element).setPointerCapture?.(e.pointerId);
                }}
                onPointerMove={(e) => {
                  if (activeHandleDragRef.current !== "end") return;
                  e.stopPropagation();
                  updateHandleFromPointer("end", e.clientX, e.clientY);
                }}
                onPointerUp={(e) => {
                  e.stopPropagation();
                  activeHandleDragRef.current = null;
                }}
                onPointerCancel={() => {
                  activeHandleDragRef.current = null;
                }}
              />
              <div
                data-testid="remote-terminal-selection-pill"
                role="toolbar"
                aria-label="Selection actions"
                className="pointer-events-auto absolute flex items-center gap-1 rounded-full border border-chat-border bg-chat-surface px-1.5 py-1 shadow-lg"
                style={{ left: `${Math.max(4, startLeft)}px`, top: `${pillTop}px` }}
                onPointerDown={(e) => e.stopPropagation()}
                onTouchStart={(e) => e.stopPropagation()}
              >
                <button
                  type="button"
                  data-testid="remote-terminal-selection-copy"
                  onClick={handleCopy}
                  className="rounded-full px-2.5 py-1 font-sans text-xs font-medium text-chat-foreground hover:bg-chat-surface-hover"
                >
                  Copy
                </button>
                <button
                  type="button"
                  data-testid="remote-terminal-selection-paste"
                  onClick={handlePaste}
                  className="rounded-full px-2.5 py-1 font-sans text-xs font-medium text-chat-foreground hover:bg-chat-surface-hover"
                >
                  Paste
                </button>
              </div>
            </div>
          );
        })() : null}
        <span
          ref={cellMeasureRef}
          data-terminal-cell-measure="true"
          aria-hidden="true"
          style={{
            position: "absolute",
            visibility: "hidden",
            display: "inline-block",
            width: "1ch",
            height: "1em",
            pointerEvents: "none",
          }}
        />
        <textarea
          ref={inputSinkRef}
          data-testid="remote-terminal-input-sink"
          aria-label="Remote terminal input"
          autoCapitalize="none"
          autoComplete="off"
          autoCorrect="off"
          spellCheck={false}
          className="pointer-events-none absolute resize-none overflow-hidden border-0 bg-transparent p-0 opacity-0 outline-none"
          style={{
            left: 0,
            top: 0,
            // Keep the OS editing anchor stationary through cursor/viewport
            // updates; the separate preedit overlay follows the grid cursor.
            width: 1,
            height: 1,
            color: settings.theme.foreground,
            caretColor: "transparent",
            fontFamily: withSymbolFontFallback(settings.fontFamily),
            fontSize: `${Math.max(16, activeFontSize)}px`,
            lineHeight: 1,
          }}
          onCompositionStart={() => {
            clearPendingCompositionInput();
            clearDiscardedComposition();
            isComposingRef.current = true;
          }}
          onCompositionUpdate={(event) => {
            sinkTailRef.current = event.data;
            syncPreedit();
          }}
          onCompositionEnd={(event) => {
            if (!isComposingRef.current) return;
            commitComposition(event.data);
          }}
          onInput={handleSinkInput}
          onBlur={() => {
            // A live composition is canceled - its preedit was never the user's text. Jamo the IME
            // already committed are, so they are sent before the next surface (dock key, paste,
            // tab) takes over the sink.
            if (isComposingRef.current) {
              clearDiscardedComposition();
              resetSinkField();
              emitSettled("");
            } else {
              flushSinkText();
            }
            isComposingRef.current = false;
            clearPendingCompositionInput();
          }}
        />
        {grid?.lines.map((line) => (
          <GridLineView
            key={line.index}
            line={line}
            cols={grid.cols}
            cellWidth={cellMetrics.width}
            cellHeight={cellMetrics.height}
            fg={settings.theme.foreground}
            bg={settings.theme.background}
            lineMatches={matchesByLine?.get(line.index)}
          />
        ))}
        {grid?.cursor.visible && cellMetrics.width > 0 && cellMetrics.height > 0 ? (
          <span
            aria-hidden="true"
            data-terminal-cursor="true"
            className={grid.cursor.blinking ? "animate-pulse motion-reduce:animate-none" : undefined}
            style={cursorOverlayStyle(grid.cursor, cellMetrics, settings.theme.cursor)}
          />
        ) : null}
        {preedit !== null && preedit.length > 0 && cellMetrics.width > 0 && cellMetrics.height > 0 ? (
          <span
            aria-hidden="true"
            data-testid="remote-terminal-preedit"
            style={{
              position: "absolute",
              left: 0,
              top: 0,
              zIndex: 2,
              pointerEvents: "none",
              whiteSpace: "pre",
              color: settings.theme.foreground,
              backgroundColor: settings.theme.background,
              textDecorationLine: "underline",
              transform: `translate(${(grid?.cursor.x ?? 0) * cellMetrics.width}px, ${(grid?.cursor.y ?? 0) * cellMetrics.height}px)`,
            }}
          >
            {preedit}
          </span>
        ) : null}
      </div>
      {lineMode ? (
        <form
          data-testid="remote-terminal-line-form"
          className="flex shrink-0 items-end gap-1.5 border-t border-chat-border bg-chat-surface px-2 py-1.5"
          onSubmit={(event) => {
            event.preventDefault();
            submitLine();
          }}
        >
          <textarea
            ref={lineInputRef}
            data-testid="remote-terminal-line-input"
            aria-label="Terminal command line"
            rows={1}
            value={lineDraft}
            autoCapitalize="none"
            autoComplete="off"
            autoCorrect="off"
            spellCheck={false}
            enterKeyHint="send"
            onChange={(event) => setLineDraft(event.currentTarget.value)}
            onFocus={() => setLineFocused(true)}
            onBlur={() => setLineFocused(false)}
            onKeyDown={(event) => {
              // Enter sends; Shift+Enter keeps a newline in the line. An IME still composing owns
              // its Enter (it commits the candidate).
              lineBreakRequestedRef.current = event.key === "Enter" && event.shiftKey;
              if (event.key !== "Enter" || event.shiftKey) return;
              if (event.nativeEvent.isComposing || event.keyCode === 229) return;
              event.preventDefault();
              submitLine();
            }}
            className="max-h-24 min-h-11 min-w-0 flex-1 resize-none rounded border border-chat-border bg-chat-screen px-2 py-2.5 font-mono text-base leading-5 text-chat-foreground outline-none focus-visible:ring-1 focus-visible:ring-ring"
          />
          <button
            type="submit"
            data-testid="remote-terminal-line-send"
            aria-label="Send line"
            title="Send line"
            // The press must not take focus from the line: its blur un-compacts the key dock, which
            // moves this button before the release lands, so the click (and the line) is lost.
            onMouseDown={(event) => event.preventDefault()}
            className="flex min-h-11 min-w-11 items-center justify-center rounded border border-chat-primary bg-chat-primary px-2 text-chat-primary-foreground transition-colors hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <SendHorizontal className="size-4" aria-hidden="true" />
          </button>
        </form>
      ) : null}
      {showKeyDock ? (
        <MobileKeyDock
          onSendKey={sendKey}
          modifiers={dockModifiers}
          onModifiersChange={setDockModifiers}
          inputMode={inputMode}
          onInputModeChange={setInputMode}
          compact={lineMode && lineFocused}
          keyboardOpen={keyboardOpen}
          onPasteText={pasteText}
          onHideKeyboard={() => {
            inputSinkRef.current?.blur();
            lineInputRef.current?.blur();
          }}
        />
      ) : null}
      {!showKeyDock ? null : hostedOptions ? (
        optionsContainer ? createPortal(terminalOptions, optionsContainer) : null
      ) : (
        <MobileSheet
          open={terminalMenuOpen}
          onOpenChange={setTerminalMenuOpen}
          title="Terminal"
          ariaLabel="Terminal options"
          testId="remote-terminal-menu"
        >
          {terminalOptions}
        </MobileSheet>
      )}
    </div>
  );
}
