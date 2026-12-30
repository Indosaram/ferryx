// allow: SIZE_OK — Terminal event bus managing raw byte channels, OSC titles, and lifecycle events within constrained write scope
import { Channel, invoke, isTauri } from "@tauri-apps/api/core";

import { attachTerminal, onTerminalLifecycle, setTerminalOutputListening } from "./tauri";
import type { SpawnTerminalResult } from "./tauri";
import {
  decodeTerminalOutputFrame,
  type DecodedTerminalOutputFrame,
  TerminalOutputDecoderRegistry,
} from "./terminalOutput";
import { metricsNow, terminalThroughputMetricsEnabled } from "./terminalThroughputMetrics";
import { observeNativeOutput } from "./nativeQaReceipts";
import { getDurableNativeBinding, nativeTerminalBindingKey } from "./nativeTerminalLifecycle";
import type { TerminalLifecyclePayload, TerminalSession } from "./types";

const MAX_OSC_TITLE_CHARS = 8 * 1024;
const TERMINAL_OUTPUT_FRAME_FIXED_BYTES = 20;
const TERMINAL_OUTPUT_FRAME_VERSIONS = [1, 2];
const OSC_TITLE_START_RE = /\u001b\](?:0|1|2);/g;
const OSC_PARTIAL_PREFIXES_DESC = ["\u001b]0", "\u001b]1", "\u001b]2", "\u001b]", "\u001b"] as const;

export type TerminalOutputChunk = Uint8Array | string;
type OutputListener = (
  data: TerminalOutputChunk,
  sequence?: string | null,
  daemonEpoch?: string | null,
  receivedAtMs?: number,
) => void;
type LifecycleListener = (payload: TerminalLifecyclePayload) => void;
type TitleListener = (sessionId: string, title: string) => void;

export type TerminalRuntimeReplayGap = {
  requestedAfterSequence: string;
  availableFromSequence: string;
  startSequence?: string | null;
  endSequence?: string | null;
  history: string | Uint8Array;
  daemonEpoch?: string | null;
  /** "gap" = daemon-reported replay gap; "decodeError" = a frame was unreadable and output was lost. */
  reason?: "gap" | "decodeError";
};

type ReplayGapListener = (gap: TerminalRuntimeReplayGap) => void;

/** Recovers the session id from a frame header whose body failed to decode, or null if untrustworthy. */
function peekFrameSessionId(frame: ArrayBuffer | Uint8Array): string | null {
  const bytes = ArrayBuffer.isView(frame)
    ? new Uint8Array(frame.buffer, frame.byteOffset, frame.byteLength)
    : new Uint8Array(frame);
  if (bytes.byteLength < TERMINAL_OUTPUT_FRAME_FIXED_BYTES) return null;
  if (!TERMINAL_OUTPUT_FRAME_VERSIONS.includes(bytes[0]!)) return null;
  const sessionEnd = TERMINAL_OUTPUT_FRAME_FIXED_BYTES + (bytes[2]! | (bytes[3]! << 8));
  if (sessionEnd > bytes.byteLength) return null;
  const sessionId = new TextDecoder().decode(bytes.subarray(TERMINAL_OUTPUT_FRAME_FIXED_BYTES, sessionEnd));
  return sessionId.length > 0 ? sessionId : null;
}

export type OscTitleScanResult = {
  titles: string[];
  carry: string;
};

/**
 * Extracts OSC 0/1/2 terminal titles from decoded PTY output while preserving an incomplete
 * sequence for the next chunk. This runs independently of the active terminal view, so background/unmounted tabs
 * still produce activity title updates.
 */
export function scanTerminalOscTitles(text: string, carry = ""): OscTitleScanResult {
  if (carry.length === 0 && text.indexOf("\u001b") === -1) {
    return { titles: [], carry: "" };
  }
  const source = carry.length === 0 ? text : `${carry}${text}`;
  const titles: string[] = [];
  let searchFrom = 0;

  OSC_TITLE_START_RE.lastIndex = 0;
  while (true) {
    OSC_TITLE_START_RE.lastIndex = searchFrom;
    const match = OSC_TITLE_START_RE.exec(source);
    if (!match) break;

    const valueStart = match.index + match[0].length;
    const terminator = findOscTerminator(source, valueStart);
    if (!terminator) {
      return {
        titles,
        carry: source.slice(Math.max(match.index, source.length - MAX_OSC_TITLE_CHARS)),
      };
    }

    titles.push(source.slice(valueStart, terminator.index));
    searchFrom = terminator.index + terminator.length;
  }

  return { titles, carry: findPartialOscPrefix(source.slice(searchFrom)) };
}

function findOscTerminator(source: string, from: number): { index: number; length: number } | null {
  const belIndex = source.indexOf("\u0007", from);
  const stEscIndex = source.indexOf("\u001b\\", from);
  const stC1Index = source.indexOf("\u009c", from);

  let bestIndex = -1;
  let bestLength = 0;
  if (belIndex >= 0) {
    bestIndex = belIndex;
    bestLength = 1;
  }
  if (stEscIndex >= 0 && (bestIndex < 0 || stEscIndex < bestIndex)) {
    bestIndex = stEscIndex;
    bestLength = 2;
  }
  if (stC1Index >= 0 && (bestIndex < 0 || stC1Index < bestIndex)) {
    bestIndex = stC1Index;
    bestLength = 1;
  }
  return bestIndex >= 0 ? { index: bestIndex, length: bestLength } : null;
}

function findPartialOscPrefix(source: string): string {
  if (source.length === 0) return "";
  for (let index = 0; index < OSC_PARTIAL_PREFIXES_DESC.length; index += 1) {
    const prefix = OSC_PARTIAL_PREFIXES_DESC[index];
    if (source.endsWith(prefix)) return prefix;
  }
  return "";
}

export class TerminalEventBus {
  private readonly decoderRegistry = new TerminalOutputDecoderRegistry();
  private readonly outputListeners = new Map<string, Set<OutputListener>>();
  private readonly replayGapListeners = new Map<string, Set<ReplayGapListener>>();
  private readonly lifecycleListeners = new Set<LifecycleListener>();
  private readonly titleListeners = new Set<TitleListener>();
  private readonly titleCarry = new Map<string, string>();
  private readonly lastTitle = new Map<string, string>();
  private binaryOutputChannel: Channel<ArrayBuffer> | null = null;
  private startPromise: Promise<void> | null = null;
  /** Sessions the backend was last told have an output listener. */
  private readonly outputInterest = new Set<string>();
  private outputInterestQueue: Promise<void> = Promise.resolve();

  ensureStarted(): Promise<void> {
    if (this.startPromise) return this.startPromise;
    const startupTasks: Array<Promise<unknown>> = [
      onTerminalLifecycle((payload) => this.handleLifecycle(payload)),
    ];
    // Only register the raw-byte PTY channel eagerly if something already consumes output.
    // Otherwise it is registered lazily from subscribeOutput/subscribeTitle so unconsumed
    // native sessions never stream or decode bytes.
    if (this.outputListeners.size > 0 || this.titleListeners.size > 0) {
      startupTasks.push(this.ensureBinaryOutputChannel());
    }
    this.startPromise = Promise.all(startupTasks).then(() => undefined);
    return this.startPromise;
  }

  /**
   * Live output only. Nothing is buffered for a late subscriber: output it missed comes from the
   * daemon, which the attach path asks for with `afterSequence` (`snapshot_after`).
   */
  subscribeOutput(sessionId: string, listener: OutputListener) {
    void this.ensureBinaryOutputChannel();
    const listeners = this.outputListeners.get(sessionId) ?? new Set<OutputListener>();
    listeners.add(listener);
    this.outputListeners.set(sessionId, listeners);
    if (listeners.size === 1) this.syncOutputInterest(sessionId);

    return () => {
      const current = this.outputListeners.get(sessionId);
      current?.delete(listener);
      if (current?.size === 0) {
        this.outputListeners.delete(sessionId);
        this.syncOutputInterest(sessionId);
      }
    };
  }

  subscribeReplayGap(sessionId: string, listener: ReplayGapListener) {
    const listeners = this.replayGapListeners.get(sessionId) ?? new Set<ReplayGapListener>();
    listeners.add(listener);
    this.replayGapListeners.set(sessionId, listeners);
    return () => {
      const current = this.replayGapListeners.get(sessionId);
      current?.delete(listener);
      if (current?.size === 0) this.replayGapListeners.delete(sessionId);
    };
  }

  subscribeLifecycle(listener: LifecycleListener) {
    this.lifecycleListeners.add(listener);
    return () => {
      this.lifecycleListeners.delete(listener);
    };
  }

  subscribeTitle(listener: TitleListener) {
    void this.ensureBinaryOutputChannel();
    this.titleListeners.add(listener);
    return () => {
      this.titleListeners.delete(listener);
    };
  }

  resetDecoder(sessionId: string) {
    this.decoderRegistry.reset(sessionId);
  }

  clearSession(sessionId: string) {
    this.decoderRegistry.reset(sessionId);
    this.outputListeners.delete(sessionId);
    this.replayGapListeners.delete(sessionId);
    this.titleCarry.delete(sessionId);
    this.lastTitle.delete(sessionId);
    this.syncOutputInterest(sessionId);
  }

  private async ensureBinaryOutputChannel(): Promise<void> {
    if (!isTauri() || this.binaryOutputChannel) return;

    const channel = new Channel<ArrayBuffer>((frame) => this.handleChannelFrame(frame));

    try {
      await invoke<void>("cmd_terminal_output_channel", { channel });
      this.binaryOutputChannel = channel;
    } catch (error) {
      console.warn("Failed to register terminal output channel", error);
    }
  }

  /**
   * Tells the backend whether this session has an output listener, so only listened sessions get
   * a byte-carrying managed pump. Updates run one at a time and send the state current when they
   * run, so a quick subscribe/unsubscribe pair cannot leave the backend with a stale answer. The
   * binary channel is registered before the backend is asked to stream bytes into it.
   */
  private syncOutputInterest(sessionId: string) {
    if (!isTauri()) return;
    this.outputInterestQueue = this.outputInterestQueue.then(async () => {
      const listening = this.outputListeners.has(sessionId);
      if (this.outputInterest.has(sessionId) === listening) return;
      try {
        if (listening) await this.ensureBinaryOutputChannel();
        await setTerminalOutputListening(sessionId, listening);
        if (listening) this.outputInterest.add(sessionId);
        else this.outputInterest.delete(sessionId);
      } catch (error) {
        console.warn("Failed to update terminal output listener", error);
      }
    });
  }

  private handleChannelFrame(frame: ArrayBuffer | Uint8Array) {
    const receivedAtMs = terminalThroughputMetricsEnabled() ? metricsNow() : undefined;
    try {
      this.handleBinaryOutput(decodeTerminalOutputFrame(frame), receivedAtMs);
    } catch (error) {
      console.error("Failed to decode terminal output channel frame", error);
      this.handleUndecodableFrame(frame);
    }
  }

  private handleReplayGap(
    sessionId: string,
    requestedAfterSequence: string,
    availableFromSequence: string,
    startSequence: string | null,
    endSequence: string | null,
    history: string | Uint8Array,
    daemonEpoch: string | null,
    reason: "gap" | "decodeError" = "gap",
  ) {
    this.decoderRegistry.reset(sessionId);
    this.titleCarry.delete(sessionId);
    this.lastTitle.delete(sessionId);
    const gap: TerminalRuntimeReplayGap = {
      requestedAfterSequence,
      availableFromSequence,
      startSequence,
      endSequence,
      history,
      daemonEpoch,
      reason,
    };
    for (const listener of this.replayGapListeners.get(sessionId) ?? []) {
      listener(gap);
    }
  }

  /**
   * An unreadable frame means output for its session was lost with no sequence information, so it
   * is treated like a replay gap: decoder state is reset and gap listeners are told to
   * resync. When the header is too damaged to name the session, every known session resyncs.
   */
  private handleUndecodableFrame(frame: ArrayBuffer | Uint8Array) {
    const sessionId = peekFrameSessionId(frame);
    const sessionIds = sessionId
      ? [sessionId]
      : [...new Set([...this.outputListeners.keys(), ...this.replayGapListeners.keys()])];
    for (const id of sessionIds) {
      this.handleReplayGap(id, "0", "0", null, null, new Uint8Array(0), null, "decodeError");
    }
  }

  private handleBinaryOutput(payload: DecodedTerminalOutputFrame, receivedAtMs?: number) {
    if (payload.gap) {
      this.handleReplayGap(
        payload.sessionId,
        payload.gap.requestedAfterSequence,
        payload.gap.availableFromSequence,
        payload.gap.startSequence,
        payload.gap.endSequence,
        payload.data,
        payload.daemonEpoch ?? null,
      );
      return;
    }

    // Skip UTF-8 decode + OSC title scanning entirely when nothing listens for titles.
    if (this.titleListeners.size > 0) {
      const decodedText = this.decoderRegistry.decode(payload.sessionId, payload.data);
      if (decodedText) this.trackTitles(payload.sessionId, decodedText);
    }
    if (payload.data.byteLength > 0) {
      this.publishOutput(
        payload.sessionId,
        payload.data,
        payload.sequence,
        payload.daemonEpoch,
        receivedAtMs,
      );
    }
  }

  private handleLifecycle(payload: TerminalLifecyclePayload) {
    if (payload.state === "exited" || payload.state === "failed") {
      const tail = this.decoderRegistry.finish(payload.sessionId);
      if (tail) this.trackTitles(payload.sessionId, tail);
    }
    for (const listener of [...this.lifecycleListeners]) {
      if (this.lifecycleListeners.has(listener)) listener(payload);
    }
  }

  private trackTitles(sessionId: string, text: string) {
    const scan = scanTerminalOscTitles(text, this.titleCarry.get(sessionId) ?? "");
    if (scan.carry) this.titleCarry.set(sessionId, scan.carry);
    else this.titleCarry.delete(sessionId);

    for (const title of scan.titles) {
      if (this.lastTitle.get(sessionId) === title) continue;
      this.lastTitle.set(sessionId, title);
      for (const listener of this.titleListeners) listener(sessionId, title);
    }
  }

  private publishOutput(
    sessionId: string,
    data: Uint8Array,
    sequence?: string | null,
    daemonEpoch?: string | null,
    receivedAtMs?: number,
  ) {
    observeNativeOutput(getDurableNativeBinding(sessionId), data, sequence, daemonEpoch);
    for (const listener of this.outputListeners.get(sessionId) ?? []) {
      listener(data, sequence, daemonEpoch, receivedAtMs);
    }
  }
}

export const terminalEventBus = new TerminalEventBus();

export function ensureTerminalEvents() {
  return terminalEventBus.ensureStarted();
}

/**
 * Prepares a newly resumed backend before its local pane commits the binding.
 *
 * Cold reconnect starts a new PTY incarnation, so the old pane's sequence and daemon epoch must
 * never be used as an incremental replay cursor. This callback matches `reconnectAgentSession`'s
 * attach dependency and deliberately attaches from the beginning after clearing any decoder
 * state left under a daemon-reused backend id.
 *
 * `cmd_terminal_attach` refuses an attach without the seven-field pane binding, and a freshly
 * spawned backend has no native binding yet, so the binding is built here from the spawn result
 * and the pane that will own it, with the incarnation the daemon reported for the new backend.
 */
export async function attachNativeTerminalRebind(
  result: SpawnTerminalResult,
  localSession: TerminalSession,
): Promise<void> {
  terminalEventBus.clearSession(result.sessionId);
  await terminalEventBus.ensureStarted();
  await attachTerminal({
    sessionId: result.sessionId,
    afterSequence: null,
    attachTuple: {
      backendSessionId: result.sessionId,
      incarnation: result.session.incarnation ?? null,
      daemonEpoch: result.daemonEpoch,
      frontendSessionId: localSession.id,
      paneIdentity: localSession.id,
      bindingKey: nativeTerminalBindingKey(result.sessionId, {
        workspaceId: localSession.workspaceId,
        daemonEpoch: result.daemonEpoch,
        remoteGeneration: localSession.remoteGeneration,
        incarnation: result.session.incarnation,
      }),
      attemptGeneration: (localSession.attachTuple?.attemptGeneration ?? 0) + 1,
    },
  });
}
