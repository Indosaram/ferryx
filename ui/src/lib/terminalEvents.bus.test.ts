import { describe, expect, it, vi } from "vitest";

import type { TerminalLifecyclePayload } from "./types";

const callbacks = vi.hoisted(() => ({
  lifecycle: null as ((payload: TerminalLifecyclePayload) => void) | null,
}));

vi.mock("./tauri", () => ({
  setTerminalOutputListening: vi.fn(async () => undefined),
  onTerminalLifecycle: vi.fn(async (listener: (payload: TerminalLifecyclePayload) => void) => {
    callbacks.lifecycle = listener;
    return () => undefined;
  }),
}));

import {
  terminalEventBus,
  type TerminalOutputChunk,
} from "./terminalEvents";

function encodeOutput(text: string) {
  return new TextEncoder().encode(text);
}

/** Delivers one PTY output chunk the way the backend does: a v1 frame on the binary channel. */
function emitOutput(payload: { sessionId: string; data: Uint8Array; sequence?: string; daemonEpoch?: string }) {
  const name = new TextEncoder().encode(payload.sessionId);
  const frame = new Uint8Array(20 + name.byteLength + payload.data.byteLength);
  const view = new DataView(frame.buffer);
  frame[0] = 1;
  frame[1] = (payload.sequence ? 1 : 0) | (payload.daemonEpoch ? 2 : 0);
  view.setUint16(2, name.byteLength, true);
  view.setBigUint64(4, BigInt(payload.sequence ?? 0), true);
  view.setBigUint64(12, BigInt(payload.daemonEpoch ?? 0), true);
  frame.set(name, 20);
  frame.set(payload.data, 20 + name.byteLength);
  (terminalEventBus as unknown as { handleChannelFrame(f: Uint8Array): void }).handleChannelFrame(frame);
}

function outputChunkToText(chunk: TerminalOutputChunk): string {
  return typeof chunk === "string" ? chunk : new TextDecoder().decode(chunk);
}

describe("terminalEventBus title tracking", () => {
  it("publishes OSC title changes even when no terminal output subscriber is mounted", async () => {
    await terminalEventBus.ensureStarted();
    const titles: Array<[string, string]> = [];
    const unsubscribe = terminalEventBus.subscribeTitle((sessionId, title) => titles.push([sessionId, title]));

    emitOutput({
      sessionId: "backend-background",
      data: encodeOutput("progress\x1b]0;⠋ omo: working\x07more"),
    });
    emitOutput({
      sessionId: "backend-background",
      data: encodeOutput("\x1b]0;✳ omo: done\x07"),
    });

    expect(titles).toEqual([
      ["backend-background", "⠋ omo: working"],
      ["backend-background", "✳ omo: done"],
    ]);

    unsubscribe();
    terminalEventBus.clearSession("backend-background");
  });

  it("deduplicates repeated identical OSC titles", async () => {
    await terminalEventBus.ensureStarted();
    const titles: string[] = [];
    const unsubscribe = terminalEventBus.subscribeTitle((_sessionId, title) => titles.push(title));
    const repeated = encodeOutput("\x1b]2;✋ codex: needs input\x07");

    emitOutput({ sessionId: "backend-dedupe", data: repeated });
    emitOutput({ sessionId: "backend-dedupe", data: repeated });

    expect(titles).toEqual(["✋ codex: needs input"]);

    unsubscribe();
    terminalEventBus.clearSession("backend-dedupe");
  });
});

describe("terminalEventBus live output", () => {
  it("delivers output live and keeps nothing for a late subscriber", async () => {
    await terminalEventBus.ensureStarted();
    const sessionId = "backend-live-only";
    const early: string[] = [];
    const unsubscribeEarly = terminalEventBus.subscribeOutput(sessionId, (chunk) => {
      early.push(outputChunkToText(chunk));
    });
    emitOutput({ sessionId, data: encodeOutput("first") });
    emitOutput({ sessionId, data: encodeOutput("second") });

    // Output a late subscriber missed comes from the daemon through attach(afterSequence), so the
    // bus hands it nothing at subscribe time.
    const late: string[] = [];
    const unsubscribeLate = terminalEventBus.subscribeOutput(sessionId, (chunk) => {
      late.push(outputChunkToText(chunk));
    });
    expect(late).toEqual([]);

    emitOutput({ sessionId, data: encodeOutput("third") });
    expect(early).toEqual(["first", "second", "third"]);
    expect(late).toEqual(["third"]);

    unsubscribeLate();
    emitOutput({ sessionId, data: encodeOutput("fourth") });
    expect(late).toEqual(["third"]);
    expect(early).toEqual(["first", "second", "third", "fourth"]);

    unsubscribeEarly();
    terminalEventBus.clearSession(sessionId);
  });

  it("passes sequence and daemonEpoch metadata to output subscribers", async () => {
    await terminalEventBus.ensureStarted();
    const sessionId = "backend-metadata";
    const delivered: Array<{ text: string; sequence?: string | null; daemonEpoch?: string | null }> = [];

    const unsubscribe = terminalEventBus.subscribeOutput(
      sessionId,
      (chunk, sequence, daemonEpoch) => {
        delivered.push({ text: outputChunkToText(chunk), sequence, daemonEpoch });
      },
    );

    emitOutput({
      sessionId,
      data: encodeOutput("chunk-1"),
      sequence: "101",
      daemonEpoch: "42",
    });

    emitOutput({
      sessionId,
      data: encodeOutput("chunk-2"),
      sequence: "102",
      daemonEpoch: "42",
    });

    expect(delivered).toEqual([
      { text: "chunk-1", sequence: "101", daemonEpoch: "42" },
      { text: "chunk-2", sequence: "102", daemonEpoch: "42" },
    ]);

    unsubscribe();
    terminalEventBus.clearSession(sessionId);
  });

  it("treats an undecodable frame as a replay gap for the session named in its header", async () => {
    const sessionId = "backend-bad-frame";
    const gaps: Array<{ reason?: string }> = [];
    const unsubscribeGap = terminalEventBus.subscribeReplayGap(sessionId, (gap) => gaps.push(gap));
    const delivered: string[] = [];
    const unsubscribeOutput = terminalEventBus.subscribeOutput(sessionId, (chunk) => {
      delivered.push(outputChunkToText(chunk));
    });
    emitOutput({ sessionId, data: encodeOutput("before") });
    expect(delivered).toEqual(["before"]);

    // Valid v2 header naming the session, but an unsupported flag layout is irrelevant: force the
    // body check to fail by declaring a gap block the payload does not contain.
    const name = new TextEncoder().encode(sessionId);
    const frame = new Uint8Array(20 + name.byteLength);
    frame[0] = 2;
    frame[1] = 1 << 2;
    frame[2] = name.byteLength;
    frame.set(name, 20);
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);
    (terminalEventBus as unknown as { handleChannelFrame(f: Uint8Array): void }).handleChannelFrame(frame);
    consoleError.mockRestore();

    expect(gaps).toHaveLength(1);
    expect(gaps[0]?.reason).toBe("decodeError");
    expect(delivered).toEqual(["before"]);

    unsubscribeGap();
    unsubscribeOutput();
    terminalEventBus.clearSession(sessionId);
  });

});
