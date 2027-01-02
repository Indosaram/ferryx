import { afterEach, describe, expect, it, vi } from "vitest";

const { invoke, listen, channels, tauriState } = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  channels: [] as Array<{ onmessage: (payload: unknown) => void }>,
  tauriState: { active: true },
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  isTauri: () => tauriState.active,
  Channel: class {
    onmessage: (payload: unknown) => void;
    constructor(handler: (payload: unknown) => void) {
      this.onmessage = handler;
      channels.push(this);
    }
  },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen }));

import {
  __resetRdSupportedForTests,
  classifyWheelEvent,
  domEventModifiersMask,
  forwardCapturedRemoteDesktopShortcut,
  isCrossOsRemapApplicable,
  mapClientPointToFrame,
  parseRdFrameMessage,
  RD_FRAME_KIND_NOTICE,
  RD_MOD_ALT,
  RD_MOD_CAPS_LOCK,
  RD_MOD_CTRL,
  RD_MOD_META,
  RD_MOD_SHIFT,
  rdModeForViewport,
  rdMetaRendersSame,
  rdReadLocalClipboard,
  type RdSessionMeta,
  rdSetDisplayMode,
  rdSetInputCapture,
  rdWriteLocalClipboard,
  onRdDisplayRefreshChanged,
  rdClipboardSend,
  rdConnect,
  rdCopyClipboardImage,
  rdDisplayRefresh,
  rdDownloadFile,
  rdErrorMessage,
  rdHostSet,
  RdInputSender,
  rdButtonMask,
  rdMouseButton,
  rdRequestKeyframe,
  rdSendClipboard,
  rdSendClipboardImage,
  rdSetAudio,
  rdSetAudioMuted,
  rdSetOptions,
  rdSetStreamOptions,
  rdSpecialKey,
  rdStats,
  rdSupported,
  rdSurfaceAttach,
  rdSurfaceDetach,
  rdSurfaceUpdateBounds,
  rdUploadFile,
  registerRemoteDesktopShortcutCapture,
  wheelDeltaPixels,
  type RdFrameMessage,
  type RdInputEvent,
  type RdSessionStats,
} from "./remoteDesktop";

function videoFrame(width: number, height: number, frameId: bigint, jpeg: number[]): Uint8Array {
  const bytes = new Uint8Array(17 + jpeg.length);
  const view = new DataView(bytes.buffer);
  bytes[0] = 0x01;
  view.setUint32(1, width, true);
  view.setUint32(5, height, true);
  view.setBigUint64(9, frameId, true);
  bytes.set(jpeg, 17);
  return bytes;
}

function statusFrame(json: string): Uint8Array {
  const body = new TextEncoder().encode(json);
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = 0x02;
  bytes.set(body, 1);
  return bytes;
}

function cursorFrame(json: string): Uint8Array {
  const bytes = statusFrame(json);
  bytes[0] = 0x06;
  return bytes;
}

afterEach(() => {
  tauriState.active = true;
  invoke.mockReset();
  listen.mockReset();
  channels.length = 0;
  __resetRdSupportedForTests();
});

describe("parseRdFrameMessage", () => {
  it("decodes a little-endian video frame header and keeps the JPEG body", () => {
    const parsed = parseRdFrameMessage(videoFrame(1920, 1080, 4294967301n, [0xff, 0xd8, 0xff]));
    expect(parsed).toEqual({ kind: "video", width: 1920, height: 1080, frameId: 4294967301, jpeg: new Uint8Array([0xff, 0xd8, 0xff]) });
  });

  it("accepts an ArrayBuffer and a number array", () => {
    const frame = videoFrame(2, 3, 7n, [1]);
    expect(parseRdFrameMessage(frame.slice().buffer)).toMatchObject({ width: 2, height: 3, frameId: 7 });
    expect(parseRdFrameMessage(Array.from(frame))).toMatchObject({ width: 2, height: 3, frameId: 7 });
  });

  it("decodes a frame view that does not start at buffer offset 0", () => {
    const frame = videoFrame(640, 480, 9n, [5, 6]);
    const padded = new Uint8Array(frame.length + 3);
    padded.set(frame, 3);
    expect(parseRdFrameMessage(padded.subarray(3))).toMatchObject({ width: 640, height: 480, frameId: 9, jpeg: new Uint8Array([5, 6]) });
  });

  it("decodes status frames", () => {
    expect(parseRdFrameMessage(statusFrame('{"state":"reconnecting","reason":"network"}'))).toEqual({
      kind: "status", state: "reconnecting", reason: "network",
    });
    expect(parseRdFrameMessage(statusFrame('{"state":"connected","reason":null}'))).toEqual({
      kind: "status", state: "connected", reason: null,
    });
  });

  it("decodes cursor frames and defaults absent shape fields to null", () => {
    expect(parseRdFrameMessage(cursorFrame('{"x":0.25,"y":0.75,"cursorType":2,"visible":true}'))).toEqual({
      kind: "cursor", x: 0.25, y: 0.75, cursorType: 2, visible: true,
      shapeId: null, rgbaBase64: null, width: null, height: null, hotspotX: null, hotspotY: null,
    });
    const cursor = { x: 10, y: 20, cursorType: 3, visible: false, shapeId: 7, rgbaBase64: "AQIDBA==", width: 1, height: 1, hotspotX: 0, hotspotY: 0 };
    expect(parseRdFrameMessage(cursorFrame(JSON.stringify(cursor)))).toEqual({ kind: "cursor", ...cursor });
  });

  it.each([
    "{", "null", "[]", "{}",
    '{"x":"0","y":0,"cursorType":0,"visible":true}',
    '{"x":0,"y":null,"cursorType":0,"visible":true}',
    '{"x":1e400,"y":0,"cursorType":0,"visible":true}',
    '{"x":0,"y":-1e400,"cursorType":0,"visible":true}',
    '{"x":0,"y":0,"cursorType":"0","visible":true}',
    '{"x":0,"y":0,"cursorType":0,"visible":1}',
  ])("rejects malformed cursor payload %s", (json) => {
    expect(() => parseRdFrameMessage(cursorFrame(json))).toThrow();
  });

  it("decodes the 9-byte native-presented header in little endian, including offset views", () => {
    const bytes = new Uint8Array([0x07, 0x80, 0x07, 0, 0, 0x38, 0x04, 0, 0]);
    expect(parseRdFrameMessage(bytes)).toEqual({ kind: "nativePresented", width: 1920, height: 1080 });
    const padded = new Uint8Array(12);
    padded.set(bytes, 3);
    expect(parseRdFrameMessage(padded.subarray(3))).toEqual({ kind: "nativePresented", width: 1920, height: 1080 });
  });

  it.each([1, 2, 3, 4, 5, 6, 7, 8])("rejects a %i-byte native-presented frame", (length) => {
    const bytes = new Uint8Array(length);
    bytes[0] = 0x07;
    expect(() => parseRdFrameMessage(bytes)).toThrow(/too short/);
  });

  it("decodes meta, audio and clipboard frames", () => {
    const metaPayload = new TextEncoder().encode(JSON.stringify({
      route: "direct",
      hostName: "Studio",
      displays: [{ index: 0, name: "Main", width: 2560, height: 1440, primary: true }],
      activeDisplay: 0,
      supportsStreamOptions: true,
      width: 2560,
      height: 1440,
      codec: "h264",
      targetFps: 60,
      scalePermille: 1000,
      jpegQuality: 72,
      maxPresentFps: 30,
      fps: 30,
      rttMs: 8.2,
      packetLossRatio: 0,
      clipboardAllowed: true,
      audioAvailable: true,
      audioMuted: false,
    }));
    const metaBytes = new Uint8Array(1 + metaPayload.length);
    metaBytes[0] = 0x03;
    metaBytes.set(metaPayload, 1);
    expect(parseRdFrameMessage(metaBytes)).toEqual({
      kind: "meta",
      meta: expect.objectContaining({ route: "direct", hostName: "Studio", hostOs: null, fps: 30, rttMs: 8.2 }),
    });

    const hostOsMetaPayload = new TextEncoder().encode(JSON.stringify({ hostOs: "windows" }));
    const hostOsMetaBytes = new Uint8Array(1 + hostOsMetaPayload.length);
    hostOsMetaBytes[0] = 0x03;
    hostOsMetaBytes.set(hostOsMetaPayload, 1);
    expect(parseRdFrameMessage(hostOsMetaBytes)).toEqual({
      kind: "meta",
      meta: expect.objectContaining({ hostOs: "windows" }),
    });

    const audioBytes = new Uint8Array(7 + 8);
    const view = new DataView(audioBytes.buffer);
    audioBytes[0] = 0x04;
    view.setUint32(1, 48000, true);
    view.setUint16(5, 2, true);
    audioBytes.set([1, 2, 3, 4, 5, 6, 7, 8], 7);
    expect(parseRdFrameMessage(audioBytes)).toEqual({
      kind: "audio",
      sampleRate: 48000,
      channels: 2,
      pcm: new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]),
    });

    const clipPayload = new TextEncoder().encode(JSON.stringify({ text: "copied text" }));
    const clipBytes = new Uint8Array(1 + clipPayload.length);
    clipBytes[0] = 0x05;
    clipBytes.set(clipPayload, 1);
    expect(parseRdFrameMessage(clipBytes)).toEqual({ kind: "clipboard", text: "copied text" });
  });

  it("parses display modes, dropping malformed entries, and defaults them for older backends", () => {
    const encode = (body: unknown) => {
      const payload = new TextEncoder().encode(JSON.stringify(body));
      const bytes = new Uint8Array(1 + payload.length);
      bytes[0] = 0x03;
      bytes.set(payload, 1);
      return bytes;
    };
    const mode = { width: 1920, height: 1080, logicalWidth: 1920, logicalHeight: 1080, refreshMillihertz: 60000 };
    const parsed = parseRdFrameMessage(encode({
      displayModes: [
        { displayIndex: 0, customAllowed: true, changed: true, current: mode, modes: [mode, { width: 0 }, null] },
        { displayIndex: "x", current: mode },
      ],
      displayModeError: "nope",
    }));
    expect(parsed).toEqual({
      kind: "meta",
      meta: expect.objectContaining({
        displayModes: [{ displayIndex: 0, customAllowed: true, changed: true, current: mode, modes: [mode] }],
        displayModeError: "nope",
      }),
    });
    expect(parseRdFrameMessage(encode({}))).toEqual({
      kind: "meta",
      meta: expect.objectContaining({ displayModes: [], displayModeError: null }),
    });
  });

  it("picks the host mode that fits the viewer window", () => {
    const mode = (width: number, height: number, refreshMillihertz = 60000, logicalWidth = width) => ({
      width,
      height,
      logicalWidth,
      logicalHeight: height,
      refreshMillihertz,
    });
    const listed = {
      displayIndex: 0,
      customAllowed: false,
      changed: false,
      current: mode(2560, 1440),
      modes: [mode(2560, 1440), mode(1920, 1080, 30000), mode(1920, 1080), mode(1920, 1080, 60000, 960), mode(1280, 720)],
    };
    expect(rdModeForViewport(listed, 2000, 1200)).toEqual(mode(1920, 1080));
    expect(rdModeForViewport(listed, 800, 600)).toEqual(mode(1280, 720));
    expect(rdModeForViewport({ ...listed, modes: [] }, 800, 600)).toBeNull();
    expect(rdModeForViewport({ ...listed, customAllowed: true }, 1501, 99999)).toEqual(mode(1500, 4320));
    expect(rdModeForViewport({ ...listed, customAllowed: true }, 100, 100)).toEqual(mode(640, 360));
  });

  it("sends a display mode change, or null to restore", async () => {
    invoke.mockResolvedValue(undefined);
    const mode = { width: 1280, height: 720, logicalWidth: 1280, logicalHeight: 720, refreshMillihertz: 60000 };
    await rdSetDisplayMode("rd-1", 1, mode);
    await rdSetDisplayMode("rd-1", 1, null);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_display_mode", { rdSessionId: "rd-1", displayIndex: 1, mode });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_display_mode", { rdSessionId: "rd-1", displayIndex: 1, mode: null });
  });

  it("decodes notice frames and rejects malformed notice payloads", () => {
    const encodeNotice = (json: string) => {
      const body = new TextEncoder().encode(json);
      const bytes = new Uint8Array(1 + body.length);
      bytes[0] = RD_FRAME_KIND_NOTICE;
      bytes.set(body, 1);
      return bytes;
    };
    expect(parseRdFrameMessage(encodeNotice('{"level":"error","message":"Clipboard limit reached"}'))).toEqual({
      kind: "notice",
      level: "error",
      message: "Clipboard limit reached",
    });
    expect(parseRdFrameMessage(encodeNotice('{"level":"info","message":"Synced"}'))).toEqual({
      kind: "notice",
      level: "info",
      message: "Synced",
    });
    expect(() => parseRdFrameMessage(encodeNotice('{"level":"warn","message":"nope"}'))).toThrow();
    expect(() => parseRdFrameMessage(encodeNotice('{"level":"info"}'))).toThrow();
  });

  it("rejects malformed frames", () => {
    expect(() => parseRdFrameMessage(new Uint8Array())).toThrow();
    expect(() => parseRdFrameMessage(new Uint8Array([0x01, 1, 2]))).toThrow(/too short/);
    expect(() => parseRdFrameMessage(new Uint8Array([0x04, 1, 2]))).toThrow(/too short/);
    expect(() => parseRdFrameMessage(statusFrame('{"state":"bogus"}'))).toThrow(/unknown remote desktop state/);
    expect(() => parseRdFrameMessage(new Uint8Array([0x0a]))).toThrow(/unknown remote desktop frame kind/);
  });
});

describe("mapClientPointToFrame", () => {
  const rect = { left: 100, top: 50, width: 400, height: 400 };

  it("maps through the horizontal letterbox of a wide frame", () => {
    // 1600x900 drawn at 400x225, centered vertically: top bar is 87.5px.
    expect(mapClientPointToFrame(300, 250, rect, 1600, 900)).toEqual({ x: 0.5, y: 0.5 });
    expect(mapClientPointToFrame(100, 137.5, rect, 1600, 900)).toEqual({ x: 0, y: 0 });
    expect(mapClientPointToFrame(500, 362.5, rect, 1600, 900)).toEqual({ x: 1, y: 1 });
  });

  it("returns null in the letterbox bars and for degenerate sizes", () => {
    expect(mapClientPointToFrame(300, 60, rect, 1600, 900)).toBeNull();
    expect(mapClientPointToFrame(300, 250, { ...rect, width: 0 }, 1600, 900)).toBeNull();
    expect(mapClientPointToFrame(300, 250, rect, 0, 900)).toBeNull();
  });

  it("maps through the vertical pillarbox of a tall frame", () => {
    // 500x1000 drawn at 200x400, centered horizontally: left bar is 100px.
    expect(mapClientPointToFrame(250, 150, rect, 500, 1000)).toEqual({ x: 0.25, y: 0.25 });
    expect(mapClientPointToFrame(150, 150, rect, 500, 1000)).toBeNull();
  });

  it("maps 1:1 actual size coordinates without letterboxing", () => {
    const actualRect = { left: 20, top: 40, width: 1600, height: 900 };
    expect(mapClientPointToFrame(420, 490, actualRect, 1600, 900, "actual")).toEqual({ x: 0.25, y: 0.5 });
    expect(mapClientPointToFrame(10, 490, actualRect, 1600, 900, "actual")).toBeNull();
  });
});

describe("input helpers", () => {
  it("maps DOM buttons and wheel delta modes", () => {
    expect([0, 1, 2, 3].map(rdMouseButton)).toEqual([0, 1, 2, null]);
    expect(([0, 1, 2] as const).map(rdButtonMask)).toEqual([1, 4, 2]);
    expect(wheelDeltaPixels(3, 0, 800)).toBe(3);
    expect(wheelDeltaPixels(3, 1, 800)).toBe(48);
    expect(wheelDeltaPixels(1, 2, 800)).toBe(800);
  });

  it("encodes DOM modifier flags matching ferryx_rd_proto::Modifiers bit layout", () => {
    expect(domEventModifiersMask({ shiftKey: false, ctrlKey: false, altKey: false, metaKey: false })).toBe(0);
    expect(
      domEventModifiersMask({
        shiftKey: true,
        ctrlKey: true,
        altKey: true,
        metaKey: true,
        getModifierState: (key) => key === "CapsLock",
      }),
    ).toBe(RD_MOD_SHIFT | RD_MOD_CTRL | RD_MOD_ALT | RD_MOD_META | RD_MOD_CAPS_LOCK);
    expect([RD_MOD_SHIFT, RD_MOD_CTRL, RD_MOD_ALT, RD_MOD_META, RD_MOD_CAPS_LOCK]).toEqual([1, 2, 4, 8, 16]);
  });

  it("computes cross-OS Cmd/Ctrl remap applicability", () => {
    expect(isCrossOsRemapApplicable(true, "windows")).toBe(true);
    expect(isCrossOsRemapApplicable(true, "linux")).toBe(true);
    expect(isCrossOsRemapApplicable(true, "macos")).toBe(false);
    expect(isCrossOsRemapApplicable(true, null)).toBe(false);
    expect(isCrossOsRemapApplicable(false, "macos")).toBe(true);
    expect(isCrossOsRemapApplicable(false, "windows")).toBe(false);
    expect(isCrossOsRemapApplicable(false, "linux")).toBe(false);
    expect(isCrossOsRemapApplicable(false, undefined)).toBe(false);
  });

  it("classifies discrete mouse wheels, continuous trackpads, and Shift+Wheel without double-swapping", () => {
    // Line mode: 1-line and 3-line notches normalize to a full 100px detent; 6 lines -> 200px.
    expect(classifyWheelEvent({ deltaX: 0, deltaY: 1, deltaMode: 1, shiftKey: false }, 800, 1, false)).toEqual({
      dx: 0, dy: 100, discrete: true,
    });
    expect(classifyWheelEvent({ deltaX: 0, deltaY: -3, deltaMode: 1, shiftKey: false }, 800, 1, false)).toEqual({
      dx: 0, dy: -100, discrete: true,
    });
    expect(classifyWheelEvent({ deltaX: 0, deltaY: 6, deltaMode: 1, shiftKey: false }, 800, 1, false)).toEqual({
      dx: 0, dy: 200, discrete: true,
    });
    // Page mode: discrete page-sized step.
    expect(classifyWheelEvent({ deltaX: 0, deltaY: 1, deltaMode: 2, shiftKey: false }, 600, 1, false)).toEqual({
      dx: 0, dy: 600, discrete: true,
    });
    // Pixel mode: exact single-axis multiples of 100/120 are discrete mouse wheel detents.
    expect(classifyWheelEvent({ deltaX: 0, deltaY: 120, deltaMode: 0, shiftKey: false }, 800, 1, false)).toEqual({
      dx: 0, dy: 120, discrete: true,
    });
    expect(classifyWheelEvent({ deltaX: 0, deltaY: -100, deltaMode: 0, shiftKey: false }, 800, 2, false)).toEqual({
      dx: 0, dy: -200, discrete: true,
    });
    // Small/diagonal trackpad deltas stay continuous (`discrete: false`) and are never dropped.
    expect(classifyWheelEvent({ deltaX: 0, deltaY: 1, deltaMode: 0, shiftKey: true }, 800, 1, true)).toEqual({
      dx: 0, dy: 1, discrete: false,
    });
    expect(classifyWheelEvent({ deltaX: 3, deltaY: 100, deltaMode: 0, shiftKey: false }, 800, 1, true)).toEqual({
      dx: 3, dy: 100, discrete: false,
    });
    // Shift+Wheel double-swap guard: when macOS/Chromium already swapped vertical wheel into
    // deltaX (deltaY === 0 && deltaX !== 0), keep horizontal dx intact with dy === 0.
    expect(classifyWheelEvent({ deltaX: 120, deltaY: 0, deltaMode: 0, shiftKey: true }, 800, 1, true)).toEqual({
      dx: 120, dy: 0, discrete: true,
    });
    expect(classifyWheelEvent({ deltaX: -14, deltaY: 0, deltaMode: 0, shiftKey: true }, 800, 1, true)).toEqual({
      dx: -14, dy: 0, discrete: false,
    });
  });

  it("keeps one batch in flight and collapses queued mouse moves", async () => {
    const batches: RdInputEvent[][] = [];
    let release: () => void = () => undefined;
    const send = vi.fn((_: string, events: RdInputEvent[]) => {
      batches.push(events);
      return batches.length === 1 ? new Promise<void>((resolve) => { release = resolve; }) : Promise.resolve();
    });
    const sender = new RdInputSender("rd-1", send);
    sender.push({ kind: "mouseButton", button: 0, down: true });
    sender.push({ kind: "mouseMove", x: 0.1, y: 0.1 });
    sender.push({ kind: "mouseMove", x: 0.2, y: 0.2 });
    sender.push({ kind: "key", code: "KeyA", down: true });
    expect(batches).toEqual([[{ kind: "mouseButton", button: 0, down: true }]]);
    const drained = new Promise<void>((resolve) => {
      send.mockImplementationOnce((_: string, events: RdInputEvent[]) => {
        batches.push(events);
        resolve();
        return Promise.resolve();
      });
    });
    release();
    await drained;
    expect(batches[1]).toEqual([{ kind: "mouseMove", x: 0.2, y: 0.2 }, { kind: "key", code: "KeyA", down: true }]);
    expect(send).toHaveBeenCalledWith("rd-1", batches[1]);
  });
});

describe("relative input coalescing", () => {
  it("sums queued deltas while preserving non-move event boundaries", async () => {
    const batches: RdInputEvent[][] = [];
    let release!: () => void;
    let nextBatch!: () => void;
    const drained = new Promise<void>((resolve) => { nextBatch = resolve; });
    const send = vi.fn((_: string, events: RdInputEvent[]) => {
      batches.push(events);
      if (batches.length === 1) return new Promise<void>((resolve) => { release = resolve; });
      nextBatch();
      return Promise.resolve();
    });
    const sender = new RdInputSender("rd-relative", send);
    sender.push({ kind: "mouseButton", button: 0, down: true });
    sender.push({ kind: "relativeMove", dx: 2, dy: -1 });
    sender.push({ kind: "relativeMove", dx: 3, dy: 4 });
    sender.push({ kind: "relativeMove", dx: -1, dy: 2 });
    sender.push({ kind: "key", code: "KeyA", down: true });
    sender.push({ kind: "relativeMove", dx: 1, dy: 1 });
    sender.push({ kind: "mouseMove", x: 0.1, y: 0.2 });
    sender.push({ kind: "mouseMove", x: 0.3, y: 0.4 });
    expect(send).toHaveBeenCalledTimes(1);
    release();
    await drained;
    expect(batches[1]).toEqual([
      { kind: "relativeMove", dx: 4, dy: 5 },
      { kind: "key", code: "KeyA", down: true },
      { kind: "relativeMove", dx: 1, dy: 1 },
      { kind: "mouseMove", x: 0.3, y: 0.4 },
    ]);
    expect(send).toHaveBeenLastCalledWith("rd-relative", batches[1]);
    sender.close();
  });

  it("sums queued wheel deltas so no scroll distance is lost", async () => {
    const batches: RdInputEvent[][] = [];
    let release!: () => void;
    let nextBatch!: () => void;
    const drained = new Promise<void>((resolve) => { nextBatch = resolve; });
    const send = vi.fn((_: string, events: RdInputEvent[]) => {
      batches.push(events);
      if (batches.length === 1) return new Promise<void>((resolve) => { release = resolve; });
      nextBatch();
      return Promise.resolve();
    });
    const sender = new RdInputSender("rd-wheel", send);
    sender.push({ kind: "key", code: "ControlLeft", down: true });
    sender.push({ kind: "wheel", dx: 0, dy: 3 });
    sender.push({ kind: "wheel", dx: 1, dy: 4 });
    sender.push({ kind: "key", code: "ControlLeft", down: false });
    sender.push({ kind: "wheel", dx: 0, dy: -2 });
    release();
    await drained;
    expect(batches[1]).toEqual([
      { kind: "wheel", dx: 1, dy: 7 },
      { kind: "key", code: "ControlLeft", down: false },
      { kind: "wheel", dx: 0, dy: -2 },
    ]);
    sender.close();
  });

  it("keeps discrete and pixel wheel events separate when coalescing", async () => {
    const batches: RdInputEvent[][] = [];
    let release!: () => void;
    let nextBatch!: () => void;
    const drained = new Promise<void>((resolve) => { nextBatch = resolve; });
    const send = vi.fn((_: string, events: RdInputEvent[]) => {
      batches.push(events);
      if (batches.length === 1) return new Promise<void>((resolve) => { release = resolve; });
      nextBatch();
      return Promise.resolve();
    });
    const sender = new RdInputSender("rd-wheel-mixed", send);
    sender.push({ kind: "mouseButton", button: 0, down: true });
    sender.push({ kind: "wheel", dx: 0, dy: 100, discrete: true });
    sender.push({ kind: "wheel", dx: 0, dy: 100, discrete: true });
    sender.push({ kind: "wheel", dx: 0, dy: 4, discrete: false });
    sender.push({ kind: "wheel", dx: 0, dy: 6, discrete: false });
    release();
    await drained;
    expect(batches[1]).toEqual([
      { kind: "wheel", dx: 0, dy: 200, discrete: true },
      { kind: "wheel", dx: 0, dy: 10, discrete: false },
    ]);
    sender.close();
  });
});

describe("commands", () => {
  it("reports unsupported when cmd_rd_supported is missing", async () => {
    invoke.mockRejectedValueOnce({ code: "UNKNOWN", message: "command cmd_rd_supported not found" });
    await expect(rdSupported()).resolves.toBe(false);
  });

  it("passes the frames channel to cmd_rd_connect and forwards decoded messages", async () => {
    invoke.mockResolvedValueOnce({ rdSessionId: "rd-9" });
    const seen: RdFrameMessage[] = [];
    const rejected: unknown[] = [];
    await expect(rdConnect("host-a", (message) => seen.push(message), (error) => rejected.push(error))).resolves.toEqual({ rdSessionId: "rd-9" });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", { hostId: "host-a", frames: channels[0] });
    channels[0].onmessage(statusFrame('{"state":"connected","reason":null}'));
    channels[0].onmessage(new Uint8Array([0x07]));
    expect(seen).toEqual([{ kind: "status", state: "connected", reason: null }]);
    expect(rejected).toHaveLength(1);
  });

  it("passes defined connection options without changing the channel contract", async () => {
    invoke.mockResolvedValueOnce({ rdSessionId: "rd-options" });
    const options = { playoutMode: "latest_wins", scaleMode: "fit", viewportWidth: 1920, viewportHeight: 1080, audioMuted: true, audioVolume: 0.5 } as const;
    await rdConnect("host-b", () => undefined, undefined, options);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", { hostId: "host-b", frames: channels[0], options });
  });

  it("returns camelCase session statistics", async () => {
    const stats: RdSessionStats = {
      rdSessionId: "rd-9", targetFps: 75, presentFps: 74.9, droppedFrames: 1,
      codec: "hevc", hwAccel: "videotoolbox", presentBackend: "wgpu", transportMode: "quic_datagram", playoutMode: "adaptive",
      frameWidth: 1920, frameHeight: 1080, scalePermille: 1000, audioActive: true, audioUnderruns: 0, audioDrops: 0,
      decodeUs: { frames: 75, p50Us: 10, p95Us: 20, p99Us: 30, maxUs: 40 }, presentUs: null, totalClientUs: null,
      udpReceiveBps: 5000000, packetLossRatio: 0, abrTargetBitrate: 4000000, hostEncodeUs: null, networkUs: null,
      captureToPresentUs: null, inputToDrawSubmitUs: null, audioVideoSourceOffsetUs: -1000,
    };
    invoke.mockResolvedValueOnce(stats);
    await expect(rdStats("rd-9")).resolves.toEqual(stats);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_stats", { rdSessionId: "rd-9" });
  });

  it("updates stream options and audio using camelCase IPC arguments", async () => {
    invoke.mockResolvedValue(undefined);
    const options = { playoutMode: "adaptive", scaleMode: "scale75", viewportWidth: 1280, viewportHeight: 720, codec: "h264" } as const;
    await rdSetOptions("rd-9", options);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_options", { rdSessionId: "rd-9", options });
    await rdSetAudio("rd-9", true, 0.25);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_audio", { rdSessionId: "rd-9", muted: true, volume: 0.25 });
  });

  it("attaches, updates and detaches the native surface", async () => {
    const bounds = { x: 10, y: 20, width: 800, height: 600, scaleFactor: 2 };
    const response = { backend: "wgpu", reason: null };
    invoke.mockResolvedValueOnce(response);
    await expect(rdSurfaceAttach("rd-9", bounds)).resolves.toEqual(response);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_attach", { rdSessionId: "rd-9", bounds });
    invoke.mockResolvedValue(undefined);
    await rdSurfaceUpdateBounds("rd-9", bounds, false);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", { rdSessionId: "rd-9", bounds, visible: false });
    await rdSurfaceDetach("rd-9");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_detach", { rdSessionId: "rd-9" });
  });

  it("never leaves a surface behind when a pane closes during its attach", async () => {
    const bounds = { x: 0, y: 0, width: 800, height: 600, scaleFactor: 1 };
    // The backend stores the surface only when its creation ends; detach empties the slot.
    let slot: number | null = null;
    const finishAttach: Array<() => void> = [];
    invoke.mockImplementation((command: string) => {
      if (command === "cmd_rd_surface_detach") slot = null;
      if (command !== "cmd_rd_surface_attach") return Promise.resolve(undefined);
      const id = finishAttach.length + 1;
      return new Promise((resolve) => {
        finishAttach.push(() => {
          slot = id;
          resolve({ backend: "wgpu", reason: null });
        });
      });
    });

    const attached = rdSurfaceAttach("rd-order", bounds);
    const detached = rdSurfaceDetach("rd-order");
    finishAttach[0]();
    await Promise.all([attached, detached]);
    expect(slot).toBeNull();

    // A new pane may attach before the old one is gone; only its surface may stay.
    const first = rdSurfaceAttach("rd-order", bounds);
    const closed = rdSurfaceDetach("rd-order");
    const second = rdSurfaceAttach("rd-order", bounds);
    finishAttach[1]();
    await Promise.all([first, closed]);
    await vi.waitFor(() => expect(finishAttach).toHaveLength(3));
    finishAttach[2]();
    await second;
    expect(slot).toBe(3);
  });

  it("reads display refresh and forwards changes with an unlisten callback", async () => {
    const refresh = { refreshHz: 75, millihertz: 75000, monitorName: null, source: "monitor" };
    invoke.mockResolvedValueOnce(refresh);
    await expect(rdDisplayRefresh()).resolves.toEqual(refresh);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_display_refresh", undefined);
    const unlisten = vi.fn();
    listen.mockResolvedValueOnce(unlisten);
    const handler = vi.fn();
    await expect(onRdDisplayRefreshChanged(handler)).resolves.toBe(unlisten);
    expect(listen).toHaveBeenCalledWith("rd-display-refresh-changed", expect.any(Function));
    const change = { windowLabel: "main", refreshHz: 120, millihertz: 120000 };
    listen.mock.calls[0][1]({ payload: change });
    expect(handler).toHaveBeenCalledWith(change);
  });

  it("sends clipboard text", async () => {
    invoke.mockResolvedValueOnce(undefined);
    await rdClipboardSend("rd-9", "clipboard text");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_clipboard_send", { rdSessionId: "rd-9", text: "clipboard text" });
  });

  it("surfaces structured errors and maps them by code", async () => {
    invoke.mockRejectedValueOnce({ code: "RD_HOST_DISABLED", message: "disabled", details: {} });
    const error = await rdHostSet({ enabled: true, allowInput: false, allowClipboard: false, allowMicrophone: false }).catch((err: unknown) => err);
    expect(error).toMatchObject({ code: "RD_HOST_DISABLED" });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_host_set", { enabled: true, allowInput: false, allowClipboard: false, allowMicrophone: false });
    expect(rdErrorMessage({ code: "RD_HOST_DISABLED", message: "x" })).toMatch(/turned off/);
    const other = rdErrorMessage({ code: "OTHER", message: "raw message" });
    expect(other).not.toContain("raw message");
    expect(other).not.toContain("OTHER");
    expect(other).toMatch(/remote desktop/i);
  });

  it("invokes special key, stream options, clipboard, audio mute and keyframe commands", async () => {
    invoke.mockResolvedValue(undefined);
    await rdSpecialKey("rd-1", "ctrlAltDel");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_special_key", { rdSessionId: "rd-1", action: "ctrlAltDel" });

    await rdSetStreamOptions("rd-1", { displayIndex: 1, scalePermille: 750, fps: 30, jpegQuality: 55 });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", {
      rdSessionId: "rd-1",
      options: { displayIndex: 1, scalePermille: 750, fps: 30, jpegQuality: 55 },
    });

    await rdSendClipboard("rd-1", "hello");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_send_clipboard", { rdSessionId: "rd-1", text: "hello" });

    await rdSetAudioMuted("rd-1", true);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_audio_muted", { rdSessionId: "rd-1", muted: true });

    await rdRequestKeyframe("rd-1");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_request_keyframe", { rdSessionId: "rd-1" });

    const seen: string[] = [];
    const dispose = registerRemoteDesktopShortcutCapture((action) => {
      seen.push(action);
      return true;
    });
    expect(forwardCapturedRemoteDesktopShortcut("cmdW")).toBe(true);
    expect(seen).toEqual(["cmdW"]);
    dispose();
    expect(forwardCapturedRemoteDesktopShortcut("cmdW")).toBe(false);
  });

  it("decodes clipboard image frames and invokes image clipboard and file transfer commands", async () => {
    const png = new Uint8Array([0x08, 0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    expect(parseRdFrameMessage(png)).toEqual({
      kind: "clipboardImage",
      png: new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    });
    expect(() => parseRdFrameMessage(new Uint8Array([0x08]))).toThrow(/empty/);

    invoke.mockResolvedValueOnce(128);
    await expect(rdSendClipboardImage("rd-1", "iVBORw==")).resolves.toBe(128);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_send_clipboard_image", {
      rdSessionId: "rd-1",
      pngBase64: "iVBORw==",
    });

    invoke.mockResolvedValueOnce(undefined);
    await rdCopyClipboardImage("iVBORw==");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_copy_clipboard_image", { pngBase64: "iVBORw==" });

    invoke.mockResolvedValueOnce({ remotePath: "/tmp/ferryx-paste/a.txt", byteLength: 4 });
    await expect(rdUploadFile("rd-1", "a.txt", "dGVzdA==")).resolves.toEqual({
      remotePath: "/tmp/ferryx-paste/a.txt",
      byteLength: 4,
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_upload_file", {
      rdSessionId: "rd-1",
      fileName: "a.txt",
      dataBase64: "dGVzdA==",
    });

    invoke.mockResolvedValueOnce({ localPath: "/Users/me/Downloads/a.txt", remotePath: "/tmp/a.txt", byteLength: 4 });
    await expect(rdDownloadFile("rd-1", "/tmp/a.txt")).resolves.toEqual({
      localPath: "/Users/me/Downloads/a.txt",
      remotePath: "/tmp/a.txt",
      byteLength: 4,
    });
    expect(invoke).toHaveBeenCalledWith("cmd_rd_download_file", {
      rdSessionId: "rd-1",
      remotePath: "/tmp/a.txt",
    });
  });

  it("invokes input capture and local clipboard IPC commands in Tauri and falls back in web mode", async () => {
    invoke.mockResolvedValueOnce(undefined);
    await rdSetInputCapture("rd-1", true, true);
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: true,
    });

    invoke.mockResolvedValueOnce("from-native-clipboard");
    await expect(rdReadLocalClipboard()).resolves.toBe("from-native-clipboard");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_read_local_clipboard", undefined);

    invoke.mockResolvedValueOnce(undefined);
    await rdWriteLocalClipboard("to-native-clipboard");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_write_local_clipboard", { text: "to-native-clipboard" });

    // Non-Tauri fallback: rdSetInputCapture is a no-op; clipboard helpers fall back to navigator.clipboard.
    tauriState.active = false;
    invoke.mockClear();
    await rdSetInputCapture("rd-1", true, true);
    expect(invoke).not.toHaveBeenCalled();

    const readText = vi.fn(async () => "from-web-clipboard");
    const writeText = vi.fn(async (_text: string) => undefined);
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { readText, writeText },
    });
    try {
      await expect(rdReadLocalClipboard()).resolves.toBe("from-web-clipboard");
      await rdWriteLocalClipboard("to-web-clipboard");
      expect(readText).toHaveBeenCalledOnce();
      expect(writeText).toHaveBeenCalledWith("to-web-clipboard");
    } finally {
      if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard);
      else Reflect.deleteProperty(navigator, "clipboard");
    }
  });

  it("compares RdSessionMeta fields in rdMetaRendersSame while ignoring packetLossRatio and sub-ms RTT jitter", () => {
    const base: RdSessionMeta = {
      route: "direct",
      hostName: "studio",
      hostOs: "macos",
      displays: [
        { index: 0, name: "Built-in", width: 2560, height: 1440, primary: true },
        { index: 1, name: "External", width: 3840, height: 2160, primary: false },
      ],
      activeDisplay: 0,
      supportsStreamOptions: true,
      width: 2560,
      height: 1440,
      codec: "h264",
      targetFps: 60,
      scalePermille: 1000,
      jpegQuality: 72,
      maxPresentFps: 60,
      fps: 60,
      rttMs: 12.4,
      packetLossRatio: 0.01,
      clipboardAllowed: true,
      inputAllowed: true,
      inputUnavailable: false,
      audioAvailable: true,
      audioMuted: false,
      displayModes: [
        {
          displayIndex: 0,
          customAllowed: true,
          changed: false,
          current: { width: 2560, height: 1440, logicalWidth: 1280, logicalHeight: 720, refreshMillihertz: 60000 },
          modes: [
            { width: 2560, height: 1440, logicalWidth: 1280, logicalHeight: 720, refreshMillihertz: 60000 },
            { width: 1920, height: 1080, logicalWidth: 1920, logicalHeight: 1080, refreshMillihertz: 60000 },
          ],
        },
      ],
      displayModeError: null,
    };
    const clone = (): RdSessionMeta => structuredClone(base);

    expect(rdMetaRendersSame(null, base)).toBe(false);
    expect(rdMetaRendersSame(base, base)).toBe(true);
    expect(rdMetaRendersSame(base, { ...clone(), rttMs: 11.6, packetLossRatio: 0.42 })).toBe(true);
    expect(rdMetaRendersSame(base, { ...clone(), rttMs: 12.6 })).toBe(false);
    expect(rdMetaRendersSame(base, { ...clone(), rttMs: null })).toBe(false);
    expect(rdMetaRendersSame(base, { ...clone(), fps: 59 })).toBe(false);
    expect(rdMetaRendersSame(base, { ...clone(), inputAllowed: false })).toBe(false);
    expect(rdMetaRendersSame(base, { ...clone(), controlOwner: { ownerId: null, isYou: false } })).toBe(false);
    expect(rdMetaRendersSame(base, { ...clone(), displayModeError: "unsupported" })).toBe(false);

    const diffDisplay = clone();
    diffDisplay.displays[1].height = 1440;
    expect(rdMetaRendersSame(base, diffDisplay)).toBe(false);

    const diffMode = clone();
    diffMode.displayModes[0].modes[1].refreshMillihertz = 120000;
    expect(rdMetaRendersSame(base, diffMode)).toBe(false);

    const diffModeFlag = clone();
    diffModeFlag.displayModes[0].changed = true;
    expect(rdMetaRendersSame(base, diffModeFlag)).toBe(false);
  });
});
