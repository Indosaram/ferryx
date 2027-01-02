import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type * as ShortcutsModule from "../lib/shortcuts";

const { invoke, channels, platform, windowFullscreen } = vi.hoisted(() => ({
  invoke: vi.fn(),
  channels: [] as Array<{ onmessage: (payload: unknown) => void }>,
  platform: { mac: false },
  windowFullscreen: {
    active: false,
    isFullscreen: vi.fn(async () => false),
    setFullscreen: vi.fn(async (_next: boolean) => undefined),
  },
}));
vi.mock("../lib/shortcuts", async (importOriginal) => {
  const actual = (await importOriginal()) as typeof ShortcutsModule;
  return { ...actual, isMacShortcutPlatform: () => platform.mac };
});
vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  isTauri: () => true,
  Channel: class {
    onmessage: (payload: unknown) => void;
    constructor(handler: (payload: unknown) => void) {
      this.onmessage = handler;
      channels.push(this);
    }
  },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isFullscreen: windowFullscreen.isFullscreen,
    setFullscreen: windowFullscreen.setFullscreen,
  }),
}));

import { RemoteDesktopPane } from "./RemoteDesktopPane";
import { remoteDesktopStore } from "../state/remoteDesktopStore";
import {
  __resetRdInputCaptureForTests,
  forwardCapturedRemoteDesktopShortcut,
  RD_FRAME_KIND_CLIPBOARD,
  RD_FRAME_KIND_CURSOR,
  RD_FRAME_KIND_META,
  RD_FRAME_KIND_NATIVE_PRESENTED,
  RD_FRAME_KIND_NOTICE,
  RD_FRAME_KIND_STATUS,
  RD_FRAME_KIND_VIDEO,
  RD_IME_MODE_STORAGE_KEY,
  RD_MAX_UNICODE_TEXT_UNITS,
  RD_MOD_ALT,
  RD_MOD_CTRL,
  RD_MOD_SHIFT,
  RD_REMAP_CMD_TO_CTRL_STORAGE_KEY,
  type RdInputEvent,
  type RdSessionMeta,
} from "../lib/remoteDesktop";
import {
  RD_AUDIO_MUTED_STORAGE_KEY,
  RD_PLAYOUT_MODE_STORAGE_KEY,
  RD_STATS_OVERLAY_STORAGE_KEY,
  RD_TOOLBAR_POSITION_STORAGE_KEY,
} from "../lib/storageKeys";

function statusFrame(state: string, reason: string | null = null): Uint8Array {
  const body = new TextEncoder().encode(JSON.stringify({ state, reason }));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = RD_FRAME_KIND_STATUS;
  bytes.set(body, 1);
  return bytes;
}

function metaFrame(overrides: Partial<RdSessionMeta> = {}): Uint8Array {
  const meta: RdSessionMeta = {
    route: "direct",
    hostName: "DESKTOP-1LAPJMP",
    displays: [
      { index: 0, name: "Primary", width: 2560, height: 1440, primary: true },
      { index: 1, name: "Side", width: 1920, height: 1080, primary: false },
    ],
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
    rttMs: 12.4,
    packetLossRatio: 0,
    clipboardAllowed: true,
    audioAvailable: true,
    audioMuted: false,
    displayModes: [],
    displayModeError: null,
    ...overrides,
  };
  const body = new TextEncoder().encode(JSON.stringify(meta));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = RD_FRAME_KIND_META;
  bytes.set(body, 1);
  return bytes;
}

function clipboardFrame(text: string): Uint8Array {
  const body = new TextEncoder().encode(JSON.stringify({ text }));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = RD_FRAME_KIND_CLIPBOARD;
  bytes.set(body, 1);
  return bytes;
}

function noticeFrame(level: "error" | "info", message: string): Uint8Array {
  const body = new TextEncoder().encode(JSON.stringify({ level, message }));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = RD_FRAME_KIND_NOTICE;
  bytes.set(body, 1);
  return bytes;
}

function videoFrame(width: number, height: number, frameId = 1, marker = 0xff): Uint8Array {
  const bytes = new Uint8Array(17 + 3);
  const view = new DataView(bytes.buffer);
  bytes[0] = RD_FRAME_KIND_VIDEO;
  view.setUint32(1, width, true);
  view.setUint32(5, height, true);
  view.setBigUint64(9, BigInt(frameId), true);
  // 0xFFD8 + a per-frame marker byte, so a decode can be attributed to the exact frame payload.
  bytes.set([0xff, 0xd8, marker], 17);
  return bytes;
}

/** The 9-byte native-presented notification: kind(1) + u32 width + u32 height, little endian. */
function nativePresentedFrame(width: number, height: number): Uint8Array {
  const bytes = new Uint8Array(9);
  const view = new DataView(bytes.buffer);
  bytes[0] = RD_FRAME_KIND_NATIVE_PRESENTED;
  view.setUint32(1, width, true);
  view.setUint32(5, height, true);
  return bytes;
}

/** Cursor frame; `rgba` is omitted when the host already sent that shape. */
function cursorFrame(fields: {
  shapeId: number;
  visible?: boolean;
  rgba?: Uint8Array;
  width?: number;
  height?: number;
}): Uint8Array {
  const body = new TextEncoder().encode(JSON.stringify({
    x: 0.5,
    y: 0.5,
    cursorType: 1,
    visible: fields.visible ?? true,
    shapeId: fields.shapeId,
    ...(fields.rgba
      ? {
        rgbaBase64: btoa(String.fromCharCode(...fields.rgba)),
        width: fields.width,
        height: fields.height,
        hotspotX: 1,
        hotspotY: 0,
      }
      : {}),
  }));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = RD_FRAME_KIND_CURSOR;
  bytes.set(body, 1);
  return bytes;
}

/** Every input event the pane pushed through `cmd_rd_input`, in order. */
function sentInputEvents(): RdInputEvent[] {
  return invoke.mock.calls
    .filter(([command]) => command === "cmd_rd_input")
    .flatMap(([, args]) => (args as { events: RdInputEvent[] }).events);
}

function connectCalls(): unknown[][] {
  return invoke.mock.calls.filter(([command]) => command === "cmd_rd_connect");
}

/** Mutable stand-in for the browser's Pointer Lock owner; jsdom implements none of it. */
const pointerLock = { element: null as Element | null };

function installPointerLock(canvas: HTMLCanvasElement) {
  const exitPointerLock = vi.fn(() => {
    pointerLock.element = null;
    document.dispatchEvent(new Event("pointerlockchange"));
  });
  const requestPointerLock = vi.fn(async () => {
    pointerLock.element = canvas;
    document.dispatchEvent(new Event("pointerlockchange"));
  });
  Object.defineProperty(document, "pointerLockElement", { configurable: true, get: () => pointerLock.element });
  Object.defineProperty(document, "exitPointerLock", { configurable: true, writable: true, value: exitPointerLock });
  Object.defineProperty(canvas, "requestPointerLock", { configurable: true, writable: true, value: requestPointerLock });
  return { exitPointerLock, requestPointerLock };
}

/** jsdom's MouseEvent drops `movementX/Y` from its init dict, so they are pinned on the instance. */
function relativePointerMove(canvas: HTMLCanvasElement, movementX: number, movementY: number) {
  const event = new PointerEvent("pointermove", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "movementX", { value: movementX });
  Object.defineProperty(event, "movementY", { value: movementY });
  fireEvent(canvas, event);
}

function paneRect(width: number, height: number) {
  return { left: 0, top: 0, width, height, right: width, bottom: height, x: 0, y: 0, toJSON: () => ({}) };
}

/** Installs a native-surface backend answer for `cmd_rd_surface_attach` on the shared mock. */
function surfaceBackend(backend: "wgpu" | "canvas2d", reason: string | null = null, sessionId = "rd-1") {
  invoke.mockImplementation(async (command: string) => {
    if (command === "cmd_rd_connect") return { rdSessionId: sessionId };
    if (command === "cmd_rd_surface_attach") return { backend, reason };
    if (command === "cmd_rd_stats") return rdStatsFixture();
    return undefined;
  });
}

/** Minimal `cmd_rd_stats` answer: the HUD renders it whenever it is mounted. */
function rdStatsFixture() {
  const latency = { frames: 75, p50Us: 1_000, p95Us: 2_000, p99Us: 3_000, maxUs: 6_000 };
  return {
    rdSessionId: "rd-1",
    targetFps: 75,
    presentFps: 75,
    droppedFrames: 0,
    codec: "hevc",
    hwAccel: "videotoolbox",
    presentBackend: "wgpu",
    transportMode: "quic_datagram",
    playoutMode: "immediate",
    frameWidth: 1920,
    frameHeight: 1080,
    scalePermille: 1000,
    audioActive: true,
    audioUnderruns: 0,
    audioDrops: 0,
    decodeUs: latency,
    presentUs: latency,
    totalClientUs: null,
    udpReceiveBps: null,
    packetLossRatio: 0,
    abrTargetBitrate: 24_500_000,
    hostEncodeUs: null,
    networkUs: latency,
    captureToPresentUs: latency,
    inputToDrawSubmitUs: null,
    audioVideoSourceOffsetUs: null,
  };
}

beforeEach(() => {
  platform.mac = false;
  windowFullscreen.active = false;
  windowFullscreen.isFullscreen.mockReset().mockImplementation(async () => windowFullscreen.active);
  windowFullscreen.setFullscreen.mockReset().mockImplementation(async (next: boolean) => {
    windowFullscreen.active = next;
  });
  window.localStorage.clear();
  // Default: the host declines the native surface, so the Canvas 2D path (and every pre-existing
  // frame-drawing test) stays the baseline.
  invoke.mockImplementation(async (command: string) => {
    if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
    if (command === "cmd_rd_surface_attach") return { backend: "canvas2d", reason: "mock" };
    if (command === "cmd_rd_stats") return rdStatsFixture();
    return undefined;
  });
});

afterEach(() => {
  cleanup();
  // Each test owns the global store: dropping its sessions here is test scaffolding, not the
  // pane's behavior (the pane itself never disconnects on unmount).
  remoteDesktopStore.reset();
  invoke.mockReset();
  channels.length = 0;
  pointerLock.element = null;
  Reflect.deleteProperty(document, "pointerLockElement");
  Reflect.deleteProperty(document, "exitPointerLock");
  Reflect.deleteProperty(URL, "createObjectURL");
  Reflect.deleteProperty(URL, "revokeObjectURL");
  for (const dialog of document.querySelectorAll('[data-test-modal="true"]')) dialog.remove();
  window.localStorage.clear();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("RemoteDesktopPane", () => {
  it("keeps the quality preset per machine and re-applies it to a new session", async () => {
    const first = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => {
      channels[0].onmessage(statusFrame("connected"));
      channels[0].onmessage(metaFrame());
    });
    fireEvent.click(screen.getByTestId("rd-quality-trigger"));
    fireEvent.click(screen.getByTestId("rd-quality-fast"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", {
        rdSessionId: "rd-1",
        options: expect.objectContaining({ scalePermille: 750, bitrate: 4_000_000 }),
      }),
    );
    first.unmount();
    remoteDesktopStore.reset();
    invoke.mockClear();

    // A second machine starts from the default, untouched by host-1's choice.
    const other = render(<RemoteDesktopPane hostId="host-2" label="Lab" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-2")?.rdSessionId).toBe("rd-1"));
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_set_stream_options", expect.anything());
    other.unmount();
    remoteDesktopStore.reset();
    invoke.mockClear();

    // Reconnecting host-1 sends its saved preset to the new session without a click.
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", {
        rdSessionId: "rd-1",
        options: expect.objectContaining({ scalePermille: 750, bitrate: 4_000_000 }),
      }),
    );
  });

  it("connects with the host id, shows status and keeps the session on unmount", async () => {
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("Connecting");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.objectContaining({ hostId: "host-1" })));
    act(() => channels[0].onmessage(statusFrame("reconnecting", "network lost")));
    expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("Reconnecting…");
    expect(screen.getByTestId("remote-desktop-status")).not.toHaveTextContent("network lost");

    // GAP-7: leaving a worktree detaches the canvas but must not drop the connection.
    view.unmount();
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")).toMatchObject({ rdSessionId: "rd-1" }));
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_disconnect", expect.anything());
  });

  it("tells the user the host could not start instead of a generic connect failure", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") throw { code: "RD_HOST_START_FAILED", message: "x", details: {} };
      return undefined;
    });
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() =>
      expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("remote desktop host could not start"),
    );
  });

  it("says why the pane is view-only, and clears when input returns", async () => {
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => {
      channels[0].onmessage(statusFrame("connected"));
      channels[0].onmessage(metaFrame({ inputAllowed: false, inputUnavailable: true }));
    });
    expect(screen.getByTestId("rd-view-only")).toHaveAttribute("data-reason", "unavailable");
    // The native video window covers the canvas's box, so the notice must be laid out outside it.
    const videoBox = screen.getByTestId("remote-desktop-canvas").parentElement!;
    expect(videoBox).not.toContainElement(screen.getByTestId("rd-view-only"));
    expect(screen.getByTestId("rd-view-only").parentElement).toBe(screen.getByTestId("remote-desktop-pane"));

    act(() => channels[0].onmessage(metaFrame({ inputAllowed: false, inputUnavailable: false })));
    expect(screen.getByTestId("rd-view-only")).toHaveAttribute("data-reason", "not-allowed");

    act(() => channels[0].onmessage(metaFrame({ inputAllowed: true, inputUnavailable: false })));
    expect(screen.queryByTestId("rd-view-only")).not.toBeInTheDocument();
  });

  it("disconnects only through the explicit Disconnect button", async () => {
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => channels[0].onmessage(statusFrame("connected")));

    fireEvent.click(screen.getByTestId("rd-disconnect-btn"));
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_disconnect", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "End session" }));

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_disconnect", { rdSessionId: "rd-1" }));
    await waitFor(() => expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "idle"));
  });

  it("reuses the same rdSessionId when the pane remounts", async () => {
    const first = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => channels[0].onmessage(statusFrame("connected")));

    first.unmount();
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);

    // Same session attached again: no second dial, no teardown in between.
    await waitFor(() => expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "connected"));
    expect(connectCalls()).toHaveLength(1);
    expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1");
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_disconnect", expect.anything());
  });

  it("releases held keys and stops drawing while hidden, without disconnecting", async () => {
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({ left: 0, top: 0, width: 200, height: 100, right: 200, bottom: 100, x: 0, y: 0, toJSON: () => ({}) });
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    await waitFor(() => expect(drawImage).toHaveBeenCalledTimes(1));

    fireEvent.keyDown(canvas, { code: "ShiftLeft", key: "Shift" });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "ShiftLeft", down: true, modifiers: 0 }));

    view.rerender(<RemoteDesktopPane hostId="host-1" label="Studio" visible={false} />);

    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "ShiftLeft", down: false }));
    expect(remoteDesktopStore.getSession("host-1")).toMatchObject({ status: "connected", rdSessionId: "rd-1" });
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_disconnect", expect.anything());

    // Frames that arrive while hidden are dropped, not painted.
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    await act(async () => {
      await Promise.resolve();
    });
    expect(drawImage).toHaveBeenCalledTimes(1);
  });

  it("forwards a second button pressed during a drag and releases it from the buttons mask", async () => {
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({ left: 0, top: 0, width: 200, height: 100, right: 200, bottom: 100, x: 0, y: 0, toJSON: () => ({}) });
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    await waitFor(() => expect(drawImage).toHaveBeenCalledTimes(1));

    const buttonEvents = () => sentInputEvents().filter((event) => event.kind === "mouseButton");
    fireEvent.pointerDown(canvas, { button: 0, buttons: 1, clientX: 50, clientY: 25, pointerId: 7 });
    // Chorded right press: browsers report it as a pointermove, never a pointerdown.
    fireEvent.pointerMove(canvas, { button: 2, buttons: 3, clientX: 50, clientY: 25, pointerId: 7 });
    fireEvent.pointerMove(canvas, { button: 2, buttons: 1, clientX: 52, clientY: 25, pointerId: 7 });
    // The left release is lost (outside the window); the next move reports nothing held.
    fireEvent.pointerMove(canvas, { button: -1, buttons: 0, clientX: 60, clientY: 30, pointerId: 7 });
    await waitFor(() => expect(buttonEvents()).toEqual([
      { kind: "mouseButton", button: 0, down: true },
      { kind: "mouseButton", button: 2, down: true },
      { kind: "mouseButton", button: 2, down: false },
      { kind: "mouseButton", button: 0, down: false },
    ]));
    fireEvent.pointerUp(canvas, { button: 0, buttons: 0, clientX: 60, clientY: 30, pointerId: 7 });
    expect(buttonEvents()).toHaveLength(4);
  });

  it("drags the session controls from the bar, clamps and saves the spot, but not from its buttons", async () => {
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    const root = screen.getByTestId("remote-desktop-pane");
    const controls = screen.getByTestId("remote-desktop-session-controls");
    Object.defineProperty(root, "clientWidth", { configurable: true, value: 800 });
    Object.defineProperty(root, "clientHeight", { configurable: true, value: 600 });
    Object.defineProperty(controls, "offsetWidth", { configurable: true, value: 400 });
    Object.defineProperty(controls, "offsetHeight", { configurable: true, value: 40 });
    vi.spyOn(root, "getBoundingClientRect").mockReturnValue(paneRect(800, 600));
    vi.spyOn(controls, "getBoundingClientRect").mockReturnValue({ left: 200, top: 12, width: 400, height: 40, right: 600, bottom: 52, x: 200, y: 12, toJSON: () => ({}) });
    const bar = screen.getByTestId("remote-desktop-stream-toolbar");

    // A press on a button inside the bar never moves it.
    const disconnect = screen.getByRole("button", { name: /disconnect/i });
    fireEvent.pointerDown(disconnect, { button: 0, clientX: 300, clientY: 20, pointerId: 3 });
    fireEvent.pointerMove(disconnect, { button: 0, clientX: 360, clientY: 120, pointerId: 3 });
    fireEvent.pointerUp(disconnect, { button: 0, clientX: 360, clientY: 120, pointerId: 3 });
    expect(controls.style.left).toBe("");
    expect(window.localStorage.getItem(RD_TOOLBAR_POSITION_STORAGE_KEY)).toBeNull();

    fireEvent.pointerDown(bar, { button: 0, clientX: 300, clientY: 20, pointerId: 4 });
    fireEvent.pointerMove(bar, { button: 0, clientX: 200, clientY: 120, pointerId: 4 });
    expect(controls.style.left).toBe("100px");
    expect(controls.style.top).toBe("112px");
    // Past the right edge the bar stops at the pane border.
    fireEvent.pointerMove(bar, { button: 0, clientX: 2000, clientY: 120, pointerId: 4 });
    fireEvent.pointerUp(bar, { button: 0, clientX: 2000, clientY: 120, pointerId: 4 });
    expect(controls.style.left).toBe("400px");
    expect(JSON.parse(window.localStorage.getItem(RD_TOOLBAR_POSITION_STORAGE_KEY) ?? "null")).toEqual({ x: 1, y: 112 / 560 });

    fireEvent.doubleClick(bar);
    expect(controls.style.left).toBe("");
    expect(window.localStorage.getItem(RD_TOOLBAR_POSITION_STORAGE_KEY)).toBeNull();
  });

  it("releases the captured pointer by id when the pane is hidden", async () => {
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({ left: 0, top: 0, width: 200, height: 100, right: 200, bottom: 100, x: 0, y: 0, toJSON: () => ({}) });
    const setPointerCapture = vi.spyOn(canvas, "setPointerCapture");
    const releasePointerCapture = vi.spyOn(canvas, "releasePointerCapture");
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    await waitFor(() => expect(drawImage).toHaveBeenCalledTimes(1));

    fireEvent.pointerDown(canvas, { button: 0, clientX: 50, clientY: 25, pointerId: 7 });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "mouseButton", button: 0, down: true }));
    expect(setPointerCapture).toHaveBeenCalledTimes(1);
    // jsdom may substitute MouseEvent for PointerEvent, so the id is read from the capture itself.
    const capturedId = setPointerCapture.mock.calls[0]?.[0];

    // Hiding hands the pointer back by the id the pane captured (and never disconnects).
    view.rerender(<RemoteDesktopPane hostId="host-1" label="Studio" visible={false} />);

    await waitFor(() => expect(releasePointerCapture).toHaveBeenCalledWith(capturedId));
    expect(releasePointerCapture.mock.calls.map(([id]) => id)).toEqual([capturedId]);
    expect(remoteDesktopStore.getSession("host-1")).toMatchObject({ status: "connected", rdSessionId: "rd-1" });
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_disconnect", expect.anything());
  });

  it("shows a code-mapped error with a reconnect action", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") throw { code: "RD_HOST_OFFLINE", message: "offline", details: {} };
      return undefined;
    });
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("offline or unreachable");
    expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "error");
    invoke.mockImplementation(async (command: string) => (command === "cmd_rd_connect" ? { rdSessionId: "rd-2" } : undefined));
    fireEvent.click(screen.getByRole("button", { name: "Reconnect" }));
    await waitFor(() => expect(connectCalls()).toHaveLength(2));
    await waitFor(() => expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "connecting"));
  });

  it("surfaces the offline error by structured code even when the message text disagrees", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") {
        // A generic transport message: only the code may decide the user-facing text.
        throw { code: "RD_HOST_OFFLINE", message: "request timeout after 30000ms", details: {} };
      }
      return undefined;
    });
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);

    expect(await screen.findByRole("alert")).toHaveTextContent("The machine is offline or unreachable.");
    expect(remoteDesktopStore.getSession("host-1")?.error).toEqual({
      code: "RD_HOST_OFFLINE",
      message: "request timeout after 30000ms",
    });
  });

  it("shows the typed refusal when hosting is off on the far machine, then reconnects once it is on", async () => {
    // C3 regression: a disabled host answers RD_HOST_DISABLED instead of leaving the pane on
    // "Connecting…" forever. The refusal must be user-visible text, not a spinner.
    let calls = 0;
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") {
        calls += 1;
        if (calls === 1) throw { code: "RD_HOST_DISABLED", message: "off", details: {} };
        return { rdSessionId: "rd-after-enable" };
      }
      return undefined;
    });
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Remote desktop hosting is turned off on that machine.");
    // The refusal replaces the connecting overlay: no lingering progress state.
    expect(screen.queryByText(/Connecting/)).toBeNull();
    expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "error");

    fireEvent.click(screen.getByRole("button", { name: "Reconnect" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.objectContaining({ hostId: "host-1" })));
    await waitFor(() => expect(calls).toBe(2));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("draws frames and sends normalized pointer and key input once connected", async () => {
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({ left: 0, top: 0, width: 200, height: 100, right: 200, bottom: 100, x: 0, y: 0, toJSON: () => ({}) });
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    await waitFor(() => expect(drawImage).toHaveBeenCalled());
    expect(canvas.width).toBe(400);

    fireEvent.pointerDown(canvas, { button: 0, clientX: 50, clientY: 25, pointerId: 1 });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-1",
      events: [
        { kind: "mouseMove", x: 0.25, y: 0.25 },
        { kind: "mouseButton", button: 0, down: true },
      ],
    }));
    const keyDown = fireEvent.keyDown(canvas, { code: "KeyA", key: "a" });
    expect(keyDown).toBe(false);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-1",
      events: [{ kind: "key", code: "KeyA", down: true, modifiers: 0 }],
    }));
  });

  it("shows first-frame progress after connection and allows explicit cancellation", async () => {
    surfaceBackend("wgpu");
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    expect(screen.getByRole("list", { name: "Connection progress" })).toBeInTheDocument();
    act(() => channels[0].onmessage(statusFrame("connected")));
    expect(screen.getByRole("list", { name: "Connection progress" }).lastElementChild).toHaveAttribute("aria-current", "step");
    fireEvent.click(screen.getByTestId("rd-cancel-connect"));
    expect(remoteDesktopStore.getSession("host-1")?.status).toBe("idle");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_disconnect", { rdSessionId: "rd-1" }));
  });

  it("clears first-frame progress only when the native presenter reports a frame", async () => {
    surfaceBackend("wgpu");
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => channels[0].onmessage(statusFrame("connected")));
    expect(screen.getByTestId("remote-desktop-overlay")).toBeInTheDocument();
    act(() => channels[0].onmessage(nativePresentedFrame(1920, 1080)));
    expect(screen.queryByTestId("remote-desktop-overlay")).toBeNull();
  });

  it("renders the overlay without a scrim while no frame has arrived", async () => {
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    const overlay = screen.getByTestId("remote-desktop-overlay");
    expect(overlay).toHaveAttribute("data-scrim", "false");
    expect(overlay).not.toHaveClass("bg-black/75");
  });

  it("paints a high-contrast scrim with light text over a frozen frame while reconnecting", async () => {
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    // The canvas is already hit-testable while connected (`canvasVisible = hasFrame || isConnected`),
    // so visibility alone does not prove the bitmap was decoded. Wait for the Canvas 2D paint and for
    // the overlay to clear (that is what flips `hasFrame`), otherwise the scrim assertions race it.
    await waitFor(() => expect(drawImage).toHaveBeenCalled());
    await waitFor(() => expect(screen.queryByTestId("remote-desktop-overlay")).toBeNull());
    expect(screen.getByTestId("remote-desktop-canvas")).toHaveStyle({ visibility: "visible" });

    act(() => channels[0].onmessage(statusFrame("reconnecting")));
    const overlay = screen.getByTestId("remote-desktop-overlay");
    expect(overlay).toHaveAttribute("data-scrim", "true");
    expect(overlay).toHaveClass("bg-background/95");
    const status = screen.getByTestId("remote-desktop-status");
    expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "connecting");
    expect(status).toHaveAttribute("role", "status");
    expect(status).toHaveClass("text-foreground");
  });

  it("keeps the scrim and high-contrast error text when a reconnect fails over a frozen frame", async () => {
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    let connects = 0;
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") {
        connects += 1;
        if (connects > 1) throw { code: "RD_HOST_DISABLED", message: "hosting off", details: {} };
        return { rdSessionId: "rd-1" };
      }
      return undefined;
    });
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    // Same race as above: wait for the painted frame (overlay cleared) before ending the session,
    // otherwise `hasFrame` is still false and no scrim/error palette is applied.
    await waitFor(() => expect(drawImage).toHaveBeenCalled());
    await waitFor(() => expect(screen.queryByTestId("remote-desktop-overlay")).toBeNull());
    expect(screen.getByTestId("remote-desktop-canvas")).toHaveStyle({ visibility: "visible" });

    act(() => channels[0].onmessage(statusFrame("ended")));
    fireEvent.click(screen.getByTestId("rd-reconnect-btn"));
    // The toolbar notice also carries role="alert", so target the status line itself.
    await waitFor(() => expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "error"));
    const alert = screen.getByTestId("remote-desktop-status");
    expect(alert).toHaveClass("text-destructive");
    expect(screen.getByTestId("remote-desktop-overlay")).toHaveAttribute("data-scrim", "true");
    expect(screen.getByTestId("remote-desktop-canvas")).toHaveStyle({ visibility: "visible" });
  });

  it("ignores input before the session reports connected", async () => {
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    const canvas = screen.getByTestId("remote-desktop-canvas");
    expect(fireEvent.keyDown(canvas, { code: "KeyA" })).toBe(true);
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_input", expect.anything());
  });

  it("keeps the interactive canvas live in wgpu mode with zero JPEG frames", async () => {
    // macOS transparency + input regression: the native surface draws beneath a transparent
    // WKWebView, so the pane must not paint over it, and the canvas must stay hit-testable even
    // though no JPEG frame will ever arrive to turn `hasFrame` on.
    surfaceBackend("wgpu", null, "rd-wgpu");
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-native", "true"));
    expect(pane).toHaveAttribute("data-rd-presented", "false");
    expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_attach", expect.objectContaining({ rdSessionId: "rd-wgpu" }));

    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(paneRect(400, 400));
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(nativePresentedFrame(1600, 900)));

    expect(pane).toHaveAttribute("data-rd-presented", "true");
    expect(canvas.style.visibility).toBe("visible");
    // The native view owns the pixels now, so the opaque backing must be gone.
    expect(pane).not.toHaveClass("bg-black");
    // No placeholder may cover a live surface.
    expect(screen.queryByTestId("remote-desktop-status")).toBeNull();

    fireEvent.pointerDown(canvas, { button: 0, clientX: 200, clientY: 200, pointerId: 1 });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-wgpu",
      events: [
        { kind: "mouseMove", x: 0.5, y: 0.5 },
        { kind: "mouseButton", button: 0, down: true },
      ],
    }));
    const keyDown = fireEvent.keyDown(canvas, { code: "KeyA", key: "a" });
    expect(keyDown).toBe(false);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-wgpu",
      events: [{ kind: "key", code: "KeyA", down: true, modifiers: 0 }],
    }));

    view.unmount();
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_detach", { rdSessionId: "rd-wgpu" }));
  });

  it("remaps input after a live aspect-ratio change in wgpu mode", async () => {
    // B2: a live StreamOptionsRequest rescale presents a new frame geometry. Keeping the first
    // geometry would leave (200, 20) inside a stale top letterbox bar and swallow the click.
    surfaceBackend("wgpu", null, "rd-wgpu");
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-native", "true"));
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(paneRect(400, 400));

    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(nativePresentedFrame(1600, 900)));
    // 1600x900 letterboxes to 400x225 with an 87.5px top bar, so (200, 20) is not on the desktop.
    expect(fireEvent.pointerDown(canvas, { button: 0, clientX: 200, clientY: 20, pointerId: 1 })).toBe(true);
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_input", expect.anything());

    // A square frame fills the pane edge to edge: the same point is now the desktop's top-centre.
    act(() => channels[0].onmessage(nativePresentedFrame(1000, 1000)));
    fireEvent.pointerDown(canvas, { button: 0, clientX: 200, clientY: 20, pointerId: 2 });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-wgpu",
      events: [
        { kind: "mouseMove", x: 0.5, y: 0.05 },
        { kind: "mouseButton", button: 0, down: true },
      ],
    }));
  });

  it("coalesces a JPEG burst into one Canvas 2D decode per animation frame", async () => {
    const frames = new Map<number, FrameRequestCallback>();
    let nextFrame = 0;
    const requestFrame = vi.fn((callback: FrameRequestCallback) => {
      frames.set(++nextFrame, callback);
      return nextFrame;
    });
    const cancelFrame = vi.fn((id: number) => { frames.delete(id); });
    vi.stubGlobal("requestAnimationFrame", requestFrame);
    vi.stubGlobal("cancelAnimationFrame", cancelFrame);
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    const createImageBitmap = vi.fn(async (_source: Blob) => ({ close: vi.fn() }));
    vi.stubGlobal("createImageBitmap", createImageBitmap);

    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => {
      for (let index = 1; index <= 5; index += 1) {
        channels[0].onmessage(videoFrame(100 * index, 50 * index, index, index));
      }
    });

    // Five frames arriving inside one display frame arm exactly one callback and decode nothing.
    expect(requestFrame).toHaveBeenCalledTimes(1);
    expect(createImageBitmap).not.toHaveBeenCalled();

    await act(async () => {
      const callbacks = [...frames.values()];
      frames.clear();
      for (const callback of callbacks) callback(16);
    });

    // Latest-frame-wins: one decode, carrying frame #5's payload (3 header-tail bytes + marker).
    expect(createImageBitmap).toHaveBeenCalledTimes(1);
    const decoded = createImageBitmap.mock.calls[0][0];
    expect(decoded.size).toBe(3);
    expect(drawImage).toHaveBeenCalledTimes(1);
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    expect(canvas.width).toBe(500);
    expect(canvas.height).toBe(250);

    // A frame arriving after the flush arms a fresh callback; unmounting must cancel it.
    act(() => channels[0].onmessage(videoFrame(600, 300, 6, 6)));
    expect(frames.size).toBe(1);
    const armed = [...frames.keys()];
    view.unmount();
    expect(cancelFrame).toHaveBeenCalledWith(armed[0]);
    expect(frames.size).toBe(0);
  });

  it("falls back to Canvas 2D silently when the host declines the native surface", async () => {
    surfaceBackend("canvas2d", "no adapter", "rd-1");
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));

    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_attach", expect.objectContaining({ rdSessionId: "rd-1" })));
    // The decline is silent: Canvas 2D stays the presenter and no banner is raised.
    expect(pane).toHaveAttribute("data-rd-native", "false");
    expect(pane).toHaveAttribute("data-rd-presented", "false");
    expect(pane).toHaveClass("bg-black");

    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(400, 200)));
    await waitFor(() => expect(drawImage).toHaveBeenCalled());
    expect((screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement).width).toBe(400);
    expect(pane).toHaveAttribute("data-rd-native", "false");
    // A Canvas 2D presenter never owns a native surface, so bounds are never pushed.
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_surface_update_bounds", expect.anything());
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("falls back to Canvas 2D silently when the surface attach itself fails", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
      if (command === "cmd_rd_surface_attach") throw { code: "RD_CONNECT_FAILED", message: "attach", details: {} };
      return undefined;
    });
    const drawImage = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
    vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ close: vi.fn() })));
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});

    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_attach", expect.anything()));
    await waitFor(() => expect(warn).toHaveBeenCalled());
    expect(pane).toHaveAttribute("data-rd-native", "false");
    expect(screen.queryByRole("alert")).toBeNull();

    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(videoFrame(320, 180)));
    await waitFor(() => expect(drawImage).toHaveBeenCalled());
    expect((screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement).width).toBe(320);
  });

  it("switches, matches and restores the host resolution from the display menu", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
      return undefined;
    });
    const mode = (width: number, height: number, logicalWidth = width) => ({
      width,
      height,
      logicalWidth,
      logicalHeight: Math.round((height * logicalWidth) / width),
      refreshMillihertz: 60_000,
    });
    const displayModes = (changed: boolean) => [{
      displayIndex: 0,
      customAllowed: false,
      changed,
      current: mode(2560, 1440),
      modes: [mode(2560, 1440), mode(1920, 1080), mode(1280, 720)],
    }];

    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => {
      channels[0].onmessage(statusFrame("connected"));
      channels[0].onmessage(metaFrame({ displayModes: displayModes(false) }));
    });

    fireEvent.click(screen.getByTestId("rd-display-trigger"));
    expect(screen.getByTestId("rd-resolution-option-0")).toBeDisabled();
    expect(screen.queryByTestId("rd-resolution-restore")).toBeNull();
    fireEvent.click(screen.getByTestId("rd-resolution-option-1"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_display_mode", {
        rdSessionId: "rd-1",
        displayIndex: 0,
        mode: mode(1920, 1080),
      }),
    );

    // A 1300x800 physical window fits 1280x720 but not 1920x1080.
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(
      { left: 0, top: 0, width: 1300, height: 800, right: 1300, bottom: 800, x: 0, y: 0, toJSON: () => ({}) } as DOMRect,
    );
    vi.stubGlobal("devicePixelRatio", 1);
    fireEvent.click(screen.getByTestId("rd-display-trigger"));
    fireEvent.click(screen.getByTestId("rd-resolution-match"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_display_mode", {
        rdSessionId: "rd-1",
        displayIndex: 0,
        mode: mode(1280, 720),
      }),
    );

    act(() => channels[0].onmessage(metaFrame({ displayModes: displayModes(true), displayModeError: "busy" })));
    expect(await screen.findByText("Couldn't change the host resolution.")).toBeInTheDocument();
    expect(screen.queryByText(/busy/i)).toBeNull();
    fireEvent.click(screen.getByTestId("rd-display-trigger"));
    fireEvent.click(screen.getByTestId("rd-resolution-restore"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_display_mode", {
        rdSessionId: "rd-1",
        displayIndex: 0,
        mode: null,
      }),
    );
  });

  it("reserves the telemetry's width before the numbers arrive", async () => {
    invoke.mockImplementation(async (command: string) => (command === "cmd_rd_connect" ? { rdSessionId: "rd-1" } : undefined));

    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    const telemetry = screen.getByTestId("rd-telemetry");
    const reserved = telemetry.className;
    expect(telemetry).toBeEmptyDOMElement();
    expect(telemetry).toHaveClass("w-[28ch]", "truncate");

    act(() => {
      channels[0].onmessage(statusFrame("connected"));
      channels[0].onmessage(metaFrame());
    });

    expect(screen.getByTestId("rd-telemetry")).toBe(telemetry);
    expect(telemetry).toHaveTextContent("2560×1440 · 30 fps · 12 ms");
    expect(telemetry.className).toBe(reserved);
  });

  it("renders route badge, telemetry and drives display, special keys, quality, clipboard, audio, fullscreen and disconnect", async () => {
    const updatedMeta = {
      route: "direct",
      hostName: "DESKTOP-1LAPJMP",
      displays: [
        { index: 0, name: "Primary", width: 2560, height: 1440, primary: true },
        { index: 1, name: "Side", width: 1920, height: 1080, primary: false },
      ],
      activeDisplay: 1,
      supportsStreamOptions: true,
      width: 1920,
      height: 1080,
      codec: "h264",
      targetFps: 60,
      scalePermille: 1000,
      jpegQuality: 72,
      maxPresentFps: 30,
      fps: 30,
      rttMs: 12,
      packetLossRatio: 0,
      clipboardAllowed: true,
      audioAvailable: true,
      audioMuted: false,
      displayModes: [],
      displayModeError: null,
    };
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
      if (command === "cmd_rd_set_stream_options") return updatedMeta;
      if (command === "cmd_rd_set_audio_muted") return true;
      return undefined;
    });

    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    act(() => {
      channels[0].onmessage(statusFrame("connected"));
      channels[0].onmessage(metaFrame());
    });

    expect(screen.getByTestId("rd-route-badge")).toHaveTextContent("Direct");
    expect(screen.getByTestId("rd-telemetry")).toHaveTextContent("2560×1440 · 30 fps · 12 ms");

    // Multi-monitor switch
    fireEvent.click(screen.getByTestId("rd-display-trigger"));
    fireEvent.click(screen.getByTestId("rd-display-option-1"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", {
        rdSessionId: "rd-1",
        options: { displayIndex: 1 },
      }),
    );

    // Special key (Ctrl+Alt+Del SAS) & shortcut capture toggle + native menu forwarding
    const canvas = screen.getByTestId("remote-desktop-canvas");
    expect(canvas).toHaveAttribute("data-rd-capture-keys", "true");
    canvas.focus();
    expect(forwardCapturedRemoteDesktopShortcut("cmdW")).toBe(true);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_special_key", {
        rdSessionId: "rd-1",
        action: "cmdW",
      }),
    );

    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-key-ctrlAltDel"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_special_key", {
        rdSessionId: "rd-1",
        action: "ctrlAltDel",
      }),
    );

    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-capture-shortcuts-toggle"));
    expect(canvas).toHaveAttribute("data-rd-capture-keys", "false");

    // Scale 1:1 & quality preset & keyframe refresh
    fireEvent.click(screen.getByTestId("rd-quality-trigger"));
    fireEvent.click(screen.getByTestId("rd-scale-actual"));
    await waitFor(() => expect(canvas).toHaveAttribute("data-rd-fit-mode", "actual"));

    fireEvent.click(screen.getByTestId("rd-quality-trigger"));
    fireEvent.click(screen.getByTestId("rd-quality-fast"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", {
        rdSessionId: "rd-1",
        options: expect.objectContaining({ scalePermille: 750, jpegQuality: 55 }),
      }),
    );

    fireEvent.click(screen.getByTestId("rd-quality-trigger"));
    fireEvent.click(screen.getByTestId("rd-quality-game"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", {
        rdSessionId: "rd-1",
        options: expect.objectContaining({ scalePermille: 1000, bitrate: 50_000_000 }),
      }),
    );

    fireEvent.click(screen.getByTestId("rd-quality-trigger"));
    fireEvent.change(screen.getByRole("combobox", { name: "Stream frame rate" }), { target: { value: "120" } });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", { rdSessionId: "rd-1", options: { fps: 120 } }));
    fireEvent.click(screen.getByRole("button", { name: "50 Mbps" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_stream_options", { rdSessionId: "rd-1", options: { bitrate: 50_000_000 } }));
    fireEvent.click(screen.getByTestId("rd-request-keyframe"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_request_keyframe", { rdSessionId: "rd-1" }),
    );

    // Remote clipboard arrival + send clipboard text
    act(() => channels[0].onmessage(clipboardFrame("from-host-123")));
    expect(screen.getByTestId("rd-clipboard-unread")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("rd-clipboard-trigger"));
    expect(screen.getByTestId("rd-clipboard-remote-preview")).toHaveTextContent("from-host-123");
    fireEvent.change(screen.getByTestId("rd-clipboard-input"), { target: { value: "to-host-456" } });
    fireEvent.click(screen.getByTestId("rd-clipboard-send-text"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_send_clipboard", {
        rdSessionId: "rd-1",
        text: "to-host-456",
      }),
    );

    // Audio mute toggle
    fireEvent.click(screen.getByTestId("rd-audio-toggle"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_set_audio_muted", {
        rdSessionId: "rd-1",
        muted: true,
      }),
    );

    // Fullscreen fallback toggle (in jsdom where requestFullscreen is absent)
    fireEvent.click(screen.getByTestId("rd-fullscreen-toggle"));
    expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-fullscreen", "true");
    fireEvent.click(screen.getByTestId("rd-fullscreen-toggle"));
    expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-fullscreen", "false");

    // Manual disconnect requires confirmation before invoking cmd_rd_disconnect.
    fireEvent.click(screen.getByTestId("rd-disconnect-btn"));
    fireEvent.click(screen.getByRole("button", { name: "End session" }));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("cmd_rd_disconnect", { rdSessionId: "rd-1" }),
    );
    await waitFor(() =>
      expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "idle"),
    );
  });
});

/** Renders a connected pane and returns its canvas, ready for input. */
async function connectPane() {
  const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
  const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
  vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(paneRect(400, 400));
  act(() => channels[0].onmessage(statusFrame("connected")));
  await waitFor(() => expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-interactive", "true"));
  fireEvent.click(screen.getByTestId("rd-session-details-toggle"));
  await waitFor(() => expect(screen.getByRole("button", { name: "Toggle pointer lock" })).toBeEnabled());
  return { view, canvas };
}

describe("RemoteDesktopPane control ownership", () => {
  const ownerFrame = (ownerId: string | null, isYou: boolean) => metaFrame({ controlOwner: { ownerId, isYou } });

  /** The pane remembers a session's last meta, so each test needs a session id of its own. */
  function controlBackend(sessionId: string, answers: Record<string, () => unknown> = {}) {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") return { rdSessionId: sessionId };
      if (command === "cmd_rd_surface_attach") return { backend: "canvas2d", reason: "mock" };
      if (command === "cmd_rd_stats") return rdStatsFixture();
      return answers[command]?.();
    });
  }

  it("keeps a non-owner's keys and mouse local until the host makes it the owner", async () => {
    controlBackend("rd-control-input");
    const { canvas } = await connectPane();
    act(() => {
      channels[0].onmessage(nativePresentedFrame(400, 400));
      channels[0].onmessage(ownerFrame("viewer-2", false));
    });
    expect(screen.getByTestId("rd-view-only")).toHaveAttribute("data-reason", "not-owner");
    expect(screen.getByTestId("rd-view-only-badge")).toBeInTheDocument();
    expect(screen.getByTestId("rd-take-control")).toBeEnabled();
    expect(screen.queryByTestId("rd-release-control")).not.toBeInTheDocument();

    fireEvent.pointerDown(canvas, { button: 0, buttons: 1, clientX: 100, clientY: 100, pointerId: 1 });
    fireEvent.pointerMove(canvas, { buttons: 1, clientX: 120, clientY: 120, pointerId: 1 });
    fireEvent.pointerUp(canvas, { button: 0, clientX: 120, clientY: 120, pointerId: 1 });
    fireEvent.wheel(canvas, { deltaY: 40, clientX: 120, clientY: 120 });
    fireEvent.keyDown(canvas, { code: "KeyA", key: "a" });
    fireEvent.keyUp(canvas, { code: "KeyA", key: "a" });
    expect(forwardCapturedRemoteDesktopShortcut("cmdW")).toBe(false);
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    expect(screen.getByTestId("rd-key-altTab")).toBeDisabled();
    fireEvent.change(screen.getByTestId("rd-ime-input"), { target: { value: "hi" } });
    fireEvent.keyDown(screen.getByTestId("rd-ime-input"), { key: "Enter" });
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));

    act(() => channels[0].onmessage(ownerFrame("viewer-1", true)));
    expect(screen.queryByTestId("rd-view-only")).not.toBeInTheDocument();
    expect(screen.queryByTestId("rd-view-only-badge")).not.toBeInTheDocument();
    expect(screen.queryByTestId("rd-take-control")).not.toBeInTheDocument();
    expect(screen.getByTestId("rd-release-control")).toBeEnabled();
    fireEvent.pointerDown(canvas, { button: 0, buttons: 1, clientX: 200, clientY: 200, pointerId: 1 });

    // Input is sent in order, so anything that leaked above would come first.
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "mouseButton", button: 0, down: true }));
    expect(sentInputEvents()).toEqual([
      { kind: "mouseMove", x: 0.5, y: 0.5 },
      { kind: "mouseButton", button: 0, down: true },
    ]);
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_special_key", expect.anything());
  });

  it("asks the host for control and stays view-only until the host names it the owner", async () => {
    let answerTake: (response: { granted: boolean; ownerId: string }) => void = () => undefined;
    const takeAnswer = new Promise<{ granted: boolean; ownerId: string }>((resolve) => { answerTake = resolve; });
    controlBackend("rd-control-take", { cmd_rd_take_control: () => takeAnswer });
    await connectPane();
    act(() => channels[0].onmessage(ownerFrame("viewer-2", false)));

    fireEvent.click(screen.getByTestId("rd-take-control"));
    expect(invoke).toHaveBeenCalledWith("cmd_rd_take_control", { rdSessionId: "rd-control-take" });
    expect(screen.getByTestId("rd-take-control")).toBeDisabled();
    expect(screen.getByTestId("rd-view-only-take")).toBeDisabled();

    await act(async () => answerTake({ granted: false, ownerId: "viewer-2" }));
    expect(screen.getByTestId("rd-take-control")).toBeEnabled();
    expect(screen.getByTestId("rd-toolbar-notice")).toHaveTextContent("The host didn't give you control.");
    expect(screen.getByTestId("rd-view-only")).toBeInTheDocument();
  });

  it("lifts held keys before releasing control, then may still type", async () => {
    controlBackend("rd-control-release", { cmd_rd_release_control: () => ({ released: true }) });
    const { canvas } = await connectPane();
    act(() => channels[0].onmessage(ownerFrame("viewer-1", true)));
    fireEvent.keyDown(canvas, { code: "ShiftLeft", key: "Shift", shiftKey: true });
    await waitFor(() => expect(sentInputEvents()).toHaveLength(1));

    fireEvent.click(screen.getByTestId("rd-release-control"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_release_control", { rdSessionId: "rd-control-release" }));
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "ShiftLeft", down: false }));
    const order = invoke.mock.calls.map(([command]) => command);
    expect(order.lastIndexOf("cmd_rd_input")).toBeLessThan(order.indexOf("cmd_rd_release_control"));

    act(() => channels[0].onmessage(ownerFrame("", false)));
    expect(screen.queryByTestId("rd-view-only")).not.toBeInTheDocument();
    expect(screen.getByTestId("rd-take-control")).toBeInTheDocument();
  });

  it("sends input and offers control while nobody owns it", async () => {
    controlBackend("rd-control-free", { cmd_rd_take_control: () => ({ granted: true, ownerId: "viewer-1" }) });
    const { canvas } = await connectPane();
    act(() => channels[0].onmessage(ownerFrame(null, false)));
    expect(screen.queryByTestId("rd-view-only")).not.toBeInTheDocument();
    expect(screen.queryByTestId("rd-view-only-badge")).not.toBeInTheDocument();
    fireEvent.keyDown(canvas, { code: "ShiftLeft", key: "Shift", shiftKey: true });
    await waitFor(() => expect(sentInputEvents()).toMatchObject([{ kind: "key", code: "ShiftLeft", down: true }]));

    expect(screen.getByTestId("rd-take-control")).toBeEnabled();
    await act(async () => fireEvent.click(screen.getByTestId("rd-take-control")));
    expect(invoke).toHaveBeenCalledWith("cmd_rd_take_control", { rdSessionId: "rd-control-free" });
  });

  it("is view-only and offers control while someone else owns it", async () => {
    controlBackend("rd-control-other");
    const { canvas } = await connectPane();
    act(() => channels[0].onmessage(ownerFrame("someone-else", false)));
    expect(screen.getByTestId("rd-view-only")).toHaveAttribute("data-reason", "not-owner");
    expect(screen.getByTestId("rd-take-control")).toBeEnabled();
    expect(screen.getByTestId("rd-view-only-take")).toBeEnabled();
    fireEvent.keyDown(canvas, { code: "ShiftLeft", key: "Shift", shiftKey: true });

    // Input is sent in order, so a leaked key above would come before this one.
    act(() => channels[0].onmessage(ownerFrame("viewer-1", true)));
    fireEvent.keyDown(canvas, { code: "ControlLeft", key: "Control", ctrlKey: true });
    await waitFor(() => expect(sentInputEvents()).toHaveLength(1));
    expect(sentInputEvents()).toMatchObject([{ kind: "key", code: "ControlLeft", down: true }]);
  });

  it("offers no take button to a viewer the host never lets type", async () => {
    controlBackend("rd-control-watch");
    await connectPane();
    act(() => channels[0].onmessage(metaFrame({ inputAllowed: false, controlOwner: { ownerId: "viewer-2", isYou: false } })));
    expect(screen.getByTestId("rd-view-only")).toHaveAttribute("data-reason", "not-allowed");
    expect(screen.getByTestId("rd-view-only-badge")).toBeInTheDocument();
    expect(screen.queryByTestId("rd-take-control")).not.toBeInTheDocument();
    expect(screen.queryByTestId("rd-view-only-take")).not.toBeInTheDocument();
  });
});

describe("RemoteDesktopPane Pointer Lock", () => {
  it("forwards relative motion while locked and drops the lock plus held keys on blur", async () => {
    const { canvas } = await connectPane();
    const { exitPointerLock, requestPointerLock } = installPointerLock(canvas);
    const pane = screen.getByTestId("remote-desktop-pane");

    fireEvent.click(screen.getByRole("button", { name: "Toggle pointer lock" }));
    await waitFor(() => expect(requestPointerLock).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-pointer-locked", "true"));

    // Relative motion is the whole point of the lock: no absolute position is claimed.
    relativePointerMove(canvas, 12, -7);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-1",
      events: [{ kind: "relativeMove", dx: 12, dy: -7 }],
    }));

    // A zero-delta move carries no information and must not reach the host.
    const sentBefore = sentInputEvents().length;
    relativePointerMove(canvas, 0, 0);
    expect(sentInputEvents()).toHaveLength(sentBefore);

    // A held key must be lifted when the window loses focus, not left down on the host.
    fireEvent.keyDown(canvas, { code: "KeyW", key: "w" });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "KeyW", down: true, modifiers: 0 }));

    fireEvent(window, new Event("blur"));
    await waitFor(() => expect(exitPointerLock).toHaveBeenCalled());
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-pointer-locked", "false"));
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "KeyW", down: false }));
  });

  it("drops the lock and releases held keys when the pane becomes occluded", async () => {
    const { view, canvas } = await connectPane();
    const { exitPointerLock, requestPointerLock } = installPointerLock(canvas);
    const pane = screen.getByTestId("remote-desktop-pane");

    fireEvent.click(screen.getByRole("button", { name: "Toggle pointer lock" }));
    await waitFor(() => expect(requestPointerLock).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-pointer-locked", "true"));
    fireEvent.keyDown(canvas, { code: "KeyD", key: "d" });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "KeyD", down: true, modifiers: 0 }));

    // A drop covering the pane owns the pointer now: the stream must not keep the lock.
    view.rerender(<RemoteDesktopPane hostId="host-1" label="Studio" visible occluded />);
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-interactive", "false"));
    await waitFor(() => expect(exitPointerLock).toHaveBeenCalled());
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "key", code: "KeyD", down: false }));
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-pointer-locked", "false"));
  });
});

describe("RemoteDesktopPane remote cursor", () => {
  const rgba = new Uint8Array([255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]);

  function installObjectUrls() {
    let minted = 0;
    const createObjectURL = vi.fn(() => {
      minted += 1;
      return `blob:cursor-${minted}`;
    });
    const revokeObjectURL = vi.fn();
    Object.defineProperty(URL, "createObjectURL", { configurable: true, writable: true, value: createObjectURL });
    Object.defineProperty(URL, "revokeObjectURL", { configurable: true, writable: true, value: revokeObjectURL });
    return { createObjectURL, revokeObjectURL };
  }

  it("applies a shape, caches shapes in LRU across swaps, and revokes all URLs on eviction and unmount", async () => {
    const { createObjectURL, revokeObjectURL } = installObjectUrls();
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    const pane = screen.getByTestId("remote-desktop-pane");
    const applied = () => pane.getAttribute("data-rd-cursor") ?? "";

    act(() => channels[0].onmessage(cursorFrame({ shapeId: 7, rgba, width: 2, height: 2 })));
    await waitFor(() => expect(applied()).toContain("blob:cursor-1"));
    expect(createObjectURL).toHaveBeenCalledTimes(1);
    // Hotspot 1,0 rides along with the image so the remote pointer lands where the host says.
    expect(applied()).toContain("1 0");

    // The same shape arriving again on a later move reuses the cached URL: no new object URL.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 7 })));
    expect(createObjectURL).toHaveBeenCalledTimes(1);
    expect(revokeObjectURL).not.toHaveBeenCalled();

    // Switching to shape 8 retains shape 7 in the 64-entry LRU cache instead of thrashing.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 8, rgba, width: 2, height: 2 })));
    await waitFor(() => expect(applied()).toContain("blob:cursor-2"));
    expect(revokeObjectURL).not.toHaveBeenCalled();

    // Switching back to shape 7 without RGBA reuses blob:cursor-1 with zero re-encodes.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 7 })));
    await waitFor(() => expect(applied()).toContain("blob:cursor-1"));
    expect(createObjectURL).toHaveBeenCalledTimes(2);
    expect(revokeObjectURL).not.toHaveBeenCalled();

    // A hidden cursor is `none`, never a stale image.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 8, visible: false })));
    await waitFor(() => expect(applied()).toBe("none"));

    // Unmount revokes every cached object URL so nothing leaks.
    view.unmount();
    await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-1"));
    await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-2"));
  });

  it("evicts the least-recently-used cursor URL beyond 64 shapes and revokes it cleanly", async () => {
    const { createObjectURL, revokeObjectURL } = installObjectUrls();
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_connect", expect.anything()));
    const pane = screen.getByTestId("remote-desktop-pane");
    const applied = () => pane.getAttribute("data-rd-cursor") ?? "";

    // Fill all 64 LRU slots (shapeId 1..64 -> blob:cursor-1..64).
    for (let id = 1; id <= 64; id += 1) {
      act(() => channels[0].onmessage(cursorFrame({ shapeId: id, rgba, width: 2, height: 2 })));
    }
    expect(createObjectURL).toHaveBeenCalledTimes(64);
    expect(revokeObjectURL).not.toHaveBeenCalled();

    // Touch shapeId 1 so it becomes MRU and shapeId 2 becomes LRU.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 1 })));
    await waitFor(() => expect(applied()).toContain("blob:cursor-1"));
    expect(createObjectURL).toHaveBeenCalledTimes(64);

    // Inserting shapeId 65 must evict and revoke shapeId 2 (blob:cursor-2), keeping shapeId 1.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 65, rgba, width: 2, height: 2 })));
    await waitFor(() => expect(applied()).toContain("blob:cursor-65"));
    expect(revokeObjectURL).toHaveBeenCalledTimes(1);
    expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-2");

    // Shape 1 is still cached without re-minting.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 1 })));
    await waitFor(() => expect(applied()).toContain("blob:cursor-1"));
    expect(createObjectURL).toHaveBeenCalledTimes(64 + 1);

    // Same shapeId arriving with fresh RGBA (e.g. post-reconnect) revokes its previous URL.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 1, rgba, width: 2, height: 2 })));
    expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-1");
    await waitFor(() => expect(applied()).toContain("blob:cursor-66"));

    // Unmount revokes all 64 live entries (66 minted - 2 already revoked = 64 remaining).
    view.unmount();
    await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledTimes(66));
  });

  it("clears data-rd-cursor and revokes previous blob URLs across session end and reconnect", async () => {
    const { createObjectURL, revokeObjectURL } = installObjectUrls();
    let connects = 0;
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") {
        connects += 1;
        return { rdSessionId: `rd-${connects}` };
      }
      return undefined;
    });
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    const pane = screen.getByTestId("remote-desktop-pane");

    act(() => channels[0].onmessage(cursorFrame({ shapeId: 7, rgba, width: 2, height: 2 })));
    await waitFor(() => expect(pane.getAttribute("data-rd-cursor") ?? "").toContain("blob:cursor-1"));
    expect(createObjectURL).toHaveBeenCalledTimes(1);

    // Ending the session drops rdSessionId to null: cached blob URL is revoked and CSS cursor
    // must be cleared instead of continuing to reference the revoked URL.
    act(() => channels[0].onmessage(statusFrame("ended")));
    await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-1"));
    await waitFor(() => expect(pane.getAttribute("data-rd-cursor")).toBeNull());

    // Reconnecting starts a fresh session (rd-2) and applies a new blob URL cleanly.
    fireEvent.click(screen.getByTestId("rd-reconnect-btn"));
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-2"));
    expect(pane.getAttribute("data-rd-cursor")).toBeNull();

    act(() => channels[1].onmessage(cursorFrame({ shapeId: 7, rgba, width: 2, height: 2 })));
    await waitFor(() => expect(pane.getAttribute("data-rd-cursor") ?? "").toContain("blob:cursor-2"));
    expect(createObjectURL).toHaveBeenCalledTimes(2);

    view.unmount();
    await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-2"));
  });

  it("preserves an early cursor shape arriving before cmd_rd_connect resolves", async () => {
    const { createObjectURL, revokeObjectURL } = installObjectUrls();
    let resolveConnect!: (value: { rdSessionId: string }) => void;
    invoke.mockImplementation((command: string) => {
      if (command === "cmd_rd_connect") {
        return new Promise<{ rdSessionId: string }>((resolve) => {
          resolveConnect = resolve;
        });
      }
      return Promise.resolve(undefined);
    });
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    await waitFor(() => expect(channels.length).toBe(1));
    const pane = screen.getByTestId("remote-desktop-pane");

    // Cursor shape lands on the frame channel before cmd_rd_connect returns rdSessionId.
    act(() => channels[0].onmessage(cursorFrame({ shapeId: 7, rgba, width: 2, height: 2 })));
    await waitFor(() => expect(pane.getAttribute("data-rd-cursor") ?? "").toContain("blob:cursor-1"));

    // Resolving rdSessionId (null -> "rd-1") must not revoke or wipe that initial shape.
    await act(async () => {
      resolveConnect({ rdSessionId: "rd-1" });
    });
    await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
    expect(revokeObjectURL).not.toHaveBeenCalled();
    expect(pane.getAttribute("data-rd-cursor") ?? "").toContain("blob:cursor-1");
    expect(createObjectURL).toHaveBeenCalledTimes(1);

    view.unmount();
    await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:cursor-1"));
  });

  it("caches canvas getBoundingClientRect across high-frequency pointermove and invalidates on resize", async () => {
    const { canvas } = await connectPane();
    act(() => channels[0].onmessage(nativePresentedFrame(400, 400)));
    const rectSpy = vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(paneRect(400, 400));
    rectSpy.mockClear();

    for (let i = 0; i < 50; i += 1) {
      fireEvent.pointerMove(canvas, { clientX: 100 + i, clientY: 100 + i, pointerId: 1 });
    }
    // 50 pointermove events should read getBoundingClientRect only once (lazy cache fill).
    expect(rectSpy).toHaveBeenCalledTimes(1);

    // Window resize invalidates the cached rect so the next pointermove re-measures.
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    fireEvent.pointerMove(canvas, { clientX: 200, clientY: 200, pointerId: 1 });
    expect(rectSpy).toHaveBeenCalledTimes(2);
  });
});

describe("RemoteDesktopPane modal yielding", () => {
  function openModal() {
    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    dialog.setAttribute("aria-label", "Confirm");
    dialog.setAttribute("data-test-modal", "true");
    document.body.appendChild(dialog);
    return dialog;
  }

  /** A right-click menu as the app shell draws it, outside the pane. */
  function openDomMenu() {
    const menu = document.createElement("div");
    menu.setAttribute("role", "menu");
    menu.dataset.slot = "menu-popup";
    menu.dataset.testModal = "true";
    document.body.appendChild(menu);
    return menu;
  }

  async function connectedNativePane() {
    surfaceBackend("wgpu", null, "rd-wgpu");
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-native", "true"));
    act(() => channels[0].onmessage(statusFrame("connected")));
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-interactive", "true"));
    return { view, pane };
  }

  it("suspends input and hides the native surface beneath a modal off macOS, restoring on close", async () => {
    const { pane } = await connectedNativePane();
    const canvas = screen.getByTestId("remote-desktop-canvas");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", expect.objectContaining({
      rdSessionId: "rd-wgpu",
      visible: true,
    })));

    const dialog = await act(async () => openModal());
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-interactive", "false"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", {
      rdSessionId: "rd-wgpu",
      bounds: null,
      visible: false,
    }));
    // A child surface above the WebView would paint over the dialog.
    expect(pane).toHaveAttribute("data-rd-surface-visible", "false");
    expect(pane).toHaveAttribute("data-native-terminal-input-owner", "false");
    expect(fireEvent.keyDown(canvas, { code: "KeyA" })).toBe(true);
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_input", expect.anything());

    await act(async () => {
      dialog.remove();
    });
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-interactive", "true"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", {
      rdSessionId: "rd-wgpu",
      bounds: expect.objectContaining({ width: expect.any(Number) }),
      visible: true,
    }));
    expect(pane).toHaveAttribute("data-rd-surface-visible", "true");
    // The surface is up, so the terminal behind it must hand over document keystrokes.
    expect(pane).toHaveAttribute("data-native-terminal-input-owner", "true");
  });

  it.each(["modal", "menu"])("shows current canvas frames while a %s hides the video window off macOS", async (kind) => {
    const clearRect = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ clearRect } as unknown as CanvasRenderingContext2D);
    const { pane } = await connectedNativePane();
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-surface-visible", "true"));
    const canvasRequests = () => invoke.mock.calls
      .filter(([command]) => command === "cmd_rd_set_options")
      .map(([, args]) => (args as { options: { canvasPresentation?: boolean } }).options.canvasPresentation)
      .filter((value) => value !== undefined);
    // Later requests are the ones made while the video window is on screen.
    clearRect.mockClear();
    invoke.mockClear();
    act(() => channels[0].onmessage(nativePresentedFrame(1280, 720)));
    expect(canvasRequests()).toEqual([]);

    const overlay = await act(async () => (kind === "menu" ? openDomMenu() : openModal()));
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-surface-visible", "false"));
    // The picture from before the video window took over must not show through.
    expect(clearRect).toHaveBeenCalled();
    expect(canvasRequests()).toEqual([true]);

    await act(async () => {
      overlay.remove();
    });
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-surface-visible", "true"));
    expect(canvasRequests()).toEqual([true, false]);
  });

  it("keeps the macOS surface beneath a modal while still suspending input", async () => {
    platform.mac = true;
    const { pane } = await connectedNativePane();

    await act(async () => {
      openModal();
      openDomMenu();
    });
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-interactive", "false"));
    // The canvas has nothing to stand in for there.
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_set_options", {
      rdSessionId: "rd-wgpu",
      options: { canvasPresentation: true },
    });
    // WKWebView paints the dialog over the native view, so the surface may stay up.
    expect(pane).toHaveAttribute("data-rd-surface-visible", "true");
    // Staying painted is not owning input: the modal takes the keys, not this canvas.
    expect(pane).toHaveAttribute("data-native-terminal-input-owner", "false");
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_surface_update_bounds", expect.objectContaining({ bounds: null }));
  });

  it("hands the keys to a terminal that takes focus, and keeps them while its own menu is open", async () => {
    const { pane } = await connectedNativePane();
    const canvas = screen.getByTestId("remote-desktop-canvas");
    expect(pane).toHaveAttribute("data-native-terminal-input-owner", "true");

    // An open menu lives inside the pane and the canvas keeps focus, so the desktop keeps the
    // keys: the menu handles Escape itself and must not hand it to the terminal behind.
    act(() => {
      fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    });
    expect(screen.getByTestId("rd-keys-menu")).toBeInTheDocument();
    expect(pane).toHaveAttribute("data-native-terminal-input-owner", "true");
    act(() => {
      fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    });
    expect(screen.queryByTestId("rd-keys-menu")).not.toBeInTheDocument();

    // A terminal pane that the user clicks takes DOM focus, and with it the document keys.
    const terminalSink = document.createElement("textarea");
    document.body.appendChild(terminalSink);
    act(() => { terminalSink.focus(); });
    await waitFor(() => expect(pane).toHaveAttribute("data-native-terminal-input-owner", "false"));

    // Focusing the desktop again reclaims them.
    act(() => { canvas.focus(); });
    await waitFor(() => expect(pane).toHaveAttribute("data-native-terminal-input-owner", "true"));
    terminalSink.remove();
  });

  it("releases the keys until a session is connected, even with focus inside the pane", async () => {
    surfaceBackend("wgpu", null, "rd-idle");
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-native", "true"));
    act(() => { screen.getByTestId("remote-desktop-canvas").focus(); });
    // Nothing is streaming yet, so the canvas cannot claim keystrokes meant for the terminal.
    expect(pane).not.toHaveAttribute("data-rd-state", "connected");
    expect(pane).toHaveAttribute("data-native-terminal-input-owner", "false");
  });

  it("hides the surface on every platform when the tab is hidden or the pane is occluded", async () => {
    platform.mac = true;
    surfaceBackend("wgpu", null, "rd-1");
    const hidden = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible={false} />);
    const hiddenPane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(hiddenPane).toHaveAttribute("data-rd-native", "true"));
    // `visible=false` is an owner hide, so it overrides the macOS keep-visible rule.
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", {
      rdSessionId: "rd-1",
      bounds: null,
      visible: false,
    }));
    expect(hiddenPane).toHaveAttribute("data-rd-surface-visible", "false");
    expect(hiddenPane).toHaveAttribute("data-native-terminal-input-owner", "false");
    hidden.unmount();
    // The session outlives the pane (GAP-7), so the second phase needs a fresh session id to
    // prove the covered pane hides its own surface rather than the one that just unmounted.
    remoteDesktopStore.reset();

    invoke.mockClear();
    surfaceBackend("wgpu", null, "rd-2");
    render(<RemoteDesktopPane hostId="host-1" label="Studio" visible occluded />);
    const coveredPane = screen.getByTestId("remote-desktop-pane");
    await waitFor(() => expect(coveredPane).toHaveAttribute("data-rd-native", "true"));
    // A drop covering the pane hides it everywhere, macOS included.
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", {
      rdSessionId: "rd-2",
      bounds: null,
      visible: false,
    }));
    expect(coveredPane).toHaveAttribute("data-rd-surface-visible", "false");
    expect(coveredPane).toHaveAttribute("data-native-terminal-input-owner", "false");
  });
});

describe("RemoteDesktopPane toolbar and stats HUD wiring", () => {
  it("applies cursor, scroll, codec and clipboard session controls", async () => {
    const { canvas } = await connectPane();
    act(() => channels[0].onmessage(metaFrame()));
    fireEvent.change(screen.getByRole("combobox", { name: "Cursor presentation" }), { target: { value: "hidden" } });
    expect(canvas).toHaveStyle({ cursor: "none" });
    fireEvent.change(screen.getByRole("combobox", { name: "Scroll sensitivity" }), { target: { value: "2" } });
    fireEvent.wheel(canvas, { deltaX: 3, deltaY: 5, deltaMode: 0 });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "wheel", dx: 6, dy: 10, discrete: false }));
    fireEvent.change(screen.getByRole("combobox", { name: "Stream codec" }), { target: { value: "h264" } });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_options", { rdSessionId: "rd-1", options: { codec: "h264" } }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Share clipboard" }));
    await waitFor(() => expect(screen.getByRole("checkbox", { name: "Share clipboard" })).not.toBeChecked());
    expect(invoke).toHaveBeenCalledWith("cmd_rd_set_options", { rdSessionId: "rd-1", options: { clipboardEnabled: false } });
  });

  it("toggles the stats HUD from Ctrl+Shift+Alt+S without forwarding the chord", async () => {
    const { canvas } = await connectPane();

    fireEvent.keyDown(canvas, { code: "KeyS", key: "s", ctrlKey: true, shiftKey: true, altKey: true });
    const overlay = await screen.findByTestId("remote-desktop-stats-overlay");
    expect(overlay).toBeInTheDocument();
    // The chord belongs to the viewer: the host must never see a KeyS it did not receive.
    expect(sentInputEvents()).not.toContainEqual({ kind: "key", code: "KeyS", down: true });
    expect(window.localStorage.getItem(RD_STATS_OVERLAY_STORAGE_KEY)).toBe("true");

    fireEvent.keyDown(canvas, { code: "KeyS", key: "s", ctrlKey: true, shiftKey: true, altKey: true });
    await waitFor(() => expect(screen.queryByTestId("remote-desktop-stats-overlay")).toBeNull());
    expect(window.localStorage.getItem(RD_STATS_OVERLAY_STORAGE_KEY)).toBe("false");
  });

  it("mounts the HUD from the toolbar button and re-issues the playout preset and mute", async () => {
    await connectPane();

    fireEvent.click(screen.getByRole("button", { name: "Toggle stats overlay" }));
    expect(await screen.findByTestId("remote-desktop-stats-overlay")).toBeInTheDocument();
    act(() => channels[0].onmessage(metaFrame({ route: "relay", routeReason: "direct probe failed" })));
    expect(screen.getByTestId("remote-desktop-stream-path")).toHaveTextContent("Relay (direct probe failed)");

    fireEvent.click(screen.getByRole("tab", { name: "Competitive" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_options", {
      rdSessionId: "rd-1",
      options: { playoutMode: "latest_wins" },
    }));
    // The preference is written only after the host accepts the change.
    await waitFor(() => expect(window.localStorage.getItem(RD_PLAYOUT_MODE_STORAGE_KEY)).toBe("latest_wins"));

    fireEvent.click(screen.getByRole("button", { name: "Mute audio" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_audio", {
      rdSessionId: "rd-1",
      muted: true,
      volume: 1,
    }));
    await waitFor(() => expect(window.localStorage.getItem(RD_AUDIO_MUTED_STORAGE_KEY)).toBe("true"));
  });

  it("names the relay reason beside the route without opening stats, and none on a direct path", async () => {
    await connectPane();
    act(() => channels[0].onmessage(metaFrame({ route: "relay", routeReason: "direct probe failed" })));
    expect(screen.queryByTestId("remote-desktop-stats-overlay")).toBeNull();
    expect(screen.getByTestId("rd-route-badge").textContent).toBe("Relay · direct probe failed");

    // Only the reason changes here.
    act(() => channels[0].onmessage(metaFrame({ route: "relay", routeReason: "direct stalled" })));
    expect(screen.getByTestId("rd-route-badge").textContent).toBe("Relay · direct stalled");

    // The controls stay expanded until the first picture arrives.
    act(() => channels[0].onmessage(nativePresentedFrame(400, 200)));
    fireEvent.click(screen.getByTestId("rd-controls-minimize"));
    const collapsed = screen.getByTestId("rd-collapsed-route-badge");
    expect(collapsed.textContent).toBe("Relay · direct stalled");

    act(() => channels[0].onmessage(metaFrame({ route: "relay", routeReason: null })));
    expect(collapsed.textContent).toBe("Relay");

    // The backend also names why a path is direct; that is not a fallback.
    act(() => channels[0].onmessage(metaFrame({ route: "direct", routeReason: "direct upgraded" })));
    expect(collapsed.textContent).toBe("Direct");
    expect(screen.getByTestId("rd-route-badge").textContent).toBe("Direct");
  });

  it("lists audio output devices when Session details open and switches output device", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
      if (command === "cmd_rd_list_audio_devices") {
        return [
          { name: "MacBook Speakers", isDefault: true },
          { name: "Studio Headphones", isDefault: false },
        ];
      }
      if (command === "cmd_rd_set_audio_device") return undefined;
      return undefined;
    });
    await connectPane();
    fireEvent.click(screen.getByRole("button", { name: "More session controls" }));
    const select = await screen.findByLabelText("Audio output device");
    await waitFor(() => expect(select).not.toBeDisabled());
    fireEvent.change(select, { target: { value: "Studio Headphones" } });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_audio_device", {
      rdSessionId: "rd-1",
      deviceName: "Studio Headphones",
    }));
  });

  it("forwards Unicode/IME input, touch gestures, clipboard images, and file transfers", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
      if (command === "cmd_rd_send_clipboard_image") return 64;
      if (command === "cmd_rd_copy_clipboard_image") return undefined;
      if (command === "cmd_rd_upload_file") {
        return { remotePath: "/tmp/ferryx-paste/notes.txt", byteLength: 5 };
      }
      if (command === "cmd_rd_download_file") {
        return { localPath: "/Users/test/Downloads/report.pdf", remotePath: "~/report.pdf", byteLength: 1024 };
      }
      return undefined;
    });

    await connectPane();
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(paneRect(400, 200));
    act(() => channels[0].onmessage(new Uint8Array([0x07, 144, 1, 0, 0, 200, 0, 0, 0]))); // nativePresented 400x200

    // 1. Direct Unicode key & compositionEnd + Keys IME composer
    fireEvent.keyDown(canvas, { key: "한", code: "KeyG" });
    fireEvent.compositionEnd(canvas, { data: "안녕" });
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.change(screen.getByTestId("rd-ime-input"), { target: { value: "테스트" } });
    fireEvent.click(screen.getByTestId("rd-ime-send"));
    await waitFor(() => expect(sentInputEvents()).toEqual(expect.arrayContaining([
      { kind: "unicodeText", text: "한" },
      { kind: "unicodeText", text: "안녕" },
      { kind: "unicodeText", text: "테스트" },
    ])));

    // 2. Touch 1-finger tap + 2-finger scroll (define pointerType/pointerId explicitly for jsdom)
    const dispatchTouch = (type: string, pointerId: number, clientX: number, clientY: number) => {
      const ev = new MouseEvent(type, { bubbles: true, cancelable: true, clientX, clientY, button: 0 });
      Object.defineProperty(ev, "pointerId", { value: pointerId });
      Object.defineProperty(ev, "pointerType", { value: "touch" });
      fireEvent(canvas, ev);
    };
    dispatchTouch("pointerdown", 11, 100, 100);
    dispatchTouch("pointerdown", 12, 120, 100);
    dispatchTouch("pointermove", 11, 100, 80);
    dispatchTouch("pointerup", 11, 100, 80);
    dispatchTouch("pointerup", 12, 120, 100);
    await waitFor(() => expect(sentInputEvents()).toEqual(expect.arrayContaining([
      { kind: "mouseButton", button: 0, down: true },
      { kind: "mouseButton", button: 0, down: false },
      { kind: "wheel", dx: 0, dy: 20 },
    ])));

    // 3. Bidirectional clipboard image. The runtime's own URL.createObjectURL rejects a Blob
    // from another realm (Bun's native implementation vs jsdom's Blob), so the object-URL pair
    // is stubbed here; the pane still has to hand it a real Blob.
    const createObjectURL = vi.fn((_blob: Blob) => "blob:clipboard-1");
    const revokeObjectURL = vi.fn();
    Object.defineProperty(URL, "createObjectURL", { configurable: true, writable: true, value: createObjectURL });
    Object.defineProperty(URL, "revokeObjectURL", { configurable: true, writable: true, value: revokeObjectURL });
    act(() => channels[0].onmessage(new Uint8Array([0x08, 0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])));
    expect(await screen.findByTestId("rd-clipboard-unread")).toBeInTheDocument();
    expect(createObjectURL).toHaveBeenCalledTimes(1);
    expect(createObjectURL.mock.calls[0]?.[0]).toBeInstanceOf(Blob);
    fireEvent.click(screen.getByTestId("rd-clipboard-trigger"));
    expect(screen.getByTestId("rd-clipboard-remote-image-preview")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("rd-clipboard-copy-remote-image"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_copy_clipboard_image", {
      pngBase64: expect.any(String),
    }));
    fireEvent.click(screen.getByTestId("rd-clipboard-send-image"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_send_clipboard_image", {
      rdSessionId: "rd-1",
      pngBase64: null,
    }));

    // 4. File transfer download
    fireEvent.click(screen.getByTestId("rd-files-trigger"));
    fireEvent.change(screen.getByTestId("rd-files-download-input"), { target: { value: "~/report.pdf" } });
    fireEvent.click(screen.getByTestId("rd-files-download-btn"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_download_file", {
      rdSessionId: "rd-1",
      remotePath: "~/report.pdf",
    }));
    expect(await screen.findByTestId("rd-files-history")).toHaveTextContent("report.pdf");
  });
});

describe("RemoteDesktopPane IME proxy, caps, fullscreen and control layout", () => {
  async function renderConnected(backend: "canvas2d" | "wgpu" = "canvas2d") {
    const sessionId = backend === "wgpu" ? "rd-wgpu" : "rd-1";
    surfaceBackend(backend, null, sessionId);
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
    const pane = screen.getByTestId("remote-desktop-pane");
    if (backend === "wgpu") await waitFor(() => expect(pane).toHaveAttribute("data-rd-native", "true"));
    else await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe(sessionId));
    act(() => channels[0].onmessage(statusFrame("connected")));
    await waitFor(() => expect(pane).toHaveAttribute("data-rd-interactive", "true"));
    return { view, pane, sessionId };
  }

  it("forwards IME composition and non-composition proxy changes without double-sending and routes cmdT/cmdN", async () => {
    await renderConnected();
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;
    expect(imeProxy).toHaveAttribute("data-rd-capture-keys", "true");

    fireEvent.compositionStart(imeProxy);
    fireEvent.change(imeProxy, { target: { value: "안" } });
    fireEvent.compositionEnd(imeProxy, { data: "안녕" });
    fireEvent.change(imeProxy, { target: { value: "안녕" } });
    fireEvent.change(imeProxy, { target: { value: "😀" } });
    fireEvent.change(imeProxy, { target: { value: "😀" } });
    fireEvent.change(imeProxy, { target: { value: "café" } });

    await waitFor(() => expect(sentInputEvents()).toEqual([
      { kind: "unicodeText", text: "안녕" },
      { kind: "unicodeText", text: "😀" },
      { kind: "unicodeText", text: "😀" },
      { kind: "unicodeText", text: "café" },
    ]));
    expect(imeProxy.value).toBe("");

    act(() => { imeProxy.focus(); });
    expect(forwardCapturedRemoteDesktopShortcut("cmdT")).toBe(true);
    expect(forwardCapturedRemoteDesktopShortcut("cmdN")).toBe(true);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_special_key", {
      rdSessionId: "rd-1",
      action: "cmdT",
    }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_special_key", {
      rdSessionId: "rd-1",
      action: "cmdN",
    }));
  });

  it("chunks Unicode composer text across 64 UTF-16 code units without splitting surrogate pairs and rejects over 4096 units", async () => {
    await renderConnected();
    const payload = `${"a".repeat(63)}😀b`;
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.change(screen.getByTestId("rd-ime-input"), { target: { value: payload } });
    fireEvent.click(screen.getByTestId("rd-ime-send"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_input", {
      rdSessionId: "rd-1",
      events: [
        { kind: "unicodeText", text: "a".repeat(63) },
        { kind: "unicodeText", text: "😀b" },
      ],
    }));
    expect(await screen.findByTestId("rd-toolbar-notice")).toHaveTextContent("Sent text input");

    invoke.mockClear();
    const oversized = "x".repeat(RD_MAX_UNICODE_TEXT_UNITS + 1);
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.change(screen.getByTestId("rd-ime-input"), { target: { value: oversized } });
    fireEvent.click(screen.getByTestId("rd-ime-send"));
    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_input", expect.anything());
    const notice = screen.getByTestId("rd-toolbar-notice");
    expect(notice).toHaveAttribute("role", "alert");
    expect(notice).toHaveTextContent(`exceeds the ${RD_MAX_UNICODE_TEXT_UNITS} UTF-16 code unit limit`);
    expect(notice).not.toHaveTextContent("Sent text input");
    expect(screen.getByTestId("rd-ime-input")).toHaveValue(oversized);
  });

  it("rejects clipboard text exceeding 4096 UTF-8 bytes while preserving the draft", async () => {
    await renderConnected();
    const oversized = "한".repeat(1366);
    fireEvent.click(screen.getByTestId("rd-clipboard-trigger"));
    fireEvent.change(screen.getByTestId("rd-clipboard-input"), { target: { value: oversized } });
    fireEvent.click(screen.getByTestId("rd-clipboard-send-text"));

    expect(invoke).not.toHaveBeenCalledWith("cmd_rd_send_clipboard", expect.anything());
    const notice = screen.getByTestId("rd-toolbar-notice");
    expect(notice).toHaveAttribute("role", "alert");
    expect(notice).toHaveTextContent("Clipboard text exceeds the 4 KiB remote desktop limit.");
    expect(screen.getByTestId("rd-clipboard-input")).toHaveValue(oversized);
  });

  it("consumes a pending fullscreen request when visible and toggles Tauri window fullscreen", async () => {
    remoteDesktopStore.requestFullscreen("host-1");
    const pane = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />).getByTestId("remote-desktop-pane");
    expect(pane).toHaveAttribute("data-rd-fullscreen", "true");
    await waitFor(() => expect(windowFullscreen.setFullscreen).toHaveBeenCalledWith(true));

    fireEvent.click(screen.getByTestId("rd-fullscreen-toggle"));
    expect(pane).toHaveAttribute("data-rd-fullscreen", "false");
    await waitFor(() => expect(windowFullscreen.setFullscreen).toHaveBeenCalledWith(false));
  });

  it("minimizes session controls immediately and suppresses hover re-expand until mouse leave or pill click", async () => {
    await renderConnected();
    act(() => channels[0].onmessage(nativePresentedFrame(400, 200)));
    const controls = screen.getByTestId("remote-desktop-session-controls");
    fireEvent.mouseEnter(controls);

    fireEvent.click(screen.getByTestId("rd-controls-minimize"));
    expect(screen.getByRole("button", { name: "Session controls" })).toBeInTheDocument();

    fireEvent.mouseEnter(controls);
    expect(screen.getByRole("button", { name: "Session controls" })).toBeInTheDocument();

    fireEvent.mouseLeave(controls);
    fireEvent.mouseEnter(controls);
    expect(screen.queryByRole("button", { name: "Session controls" })).toBeNull();

    fireEvent.click(screen.getByTestId("rd-controls-minimize"));
    fireEvent.click(screen.getByRole("button", { name: "Session controls" }));
    expect(screen.queryByRole("button", { name: "Session controls" })).toBeNull();
  });

  it("docks controls in flow and hides the native surface when Details opens off macOS in wgpu mode", async () => {
    const { pane } = await renderConnected("wgpu");
    act(() => channels[0].onmessage(nativePresentedFrame(1280, 720)));
    const controls = screen.getByTestId("remote-desktop-session-controls");
    expect(pane).toHaveAttribute("data-rd-surface-visible", "true");
    expect(controls).toHaveAttribute("data-rd-controls-docked", "true");
    expect(controls).toHaveClass("relative");
    expect(controls).not.toHaveClass("absolute");

    fireEvent.click(screen.getByTestId("rd-session-details-toggle"));
    expect(pane).toHaveAttribute("data-rd-surface-visible", "false");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_surface_update_bounds", {
      rdSessionId: "rd-wgpu",
      bounds: null,
      visible: false,
    }));
  });

  it("flips dropdown menus up and left when the trigger sits in the bottom-left quadrant", async () => {
    const { pane } = await renderConnected();
    vi.spyOn(pane, "getBoundingClientRect").mockReturnValue(paneRect(800, 600));
    const trigger = screen.getByTestId("rd-keys-trigger");
    vi.spyOn(trigger, "getBoundingClientRect").mockReturnValue({
      left: 24,
      top: 540,
      right: 84,
      bottom: 568,
      width: 60,
      height: 28,
      x: 24,
      y: 540,
      toJSON: () => ({}),
    });

    fireEvent.click(trigger);
    const menu = screen.getByTestId("rd-keys-menu");
    expect(menu).toHaveAttribute("data-menu-vertical", "up");
    expect(menu).toHaveAttribute("data-menu-horizontal", "left");
    expect(menu).toHaveClass("bottom-full", "left-0");
  });

  it("does not suppress the next pill click when a drag ends with pointercancel", async () => {
    const { pane } = await renderConnected();
    act(() => channels[0].onmessage(nativePresentedFrame(400, 200)));
    fireEvent.click(screen.getByTestId("rd-controls-minimize"));
    const controls = screen.getByTestId("remote-desktop-session-controls");
    const pill = screen.getByRole("button", { name: "Session controls" });
    Object.defineProperty(pane, "clientWidth", { configurable: true, value: 800 });
    Object.defineProperty(pane, "clientHeight", { configurable: true, value: 600 });
    Object.defineProperty(controls, "offsetWidth", { configurable: true, value: 180 });
    Object.defineProperty(controls, "offsetHeight", { configurable: true, value: 32 });
    vi.spyOn(pane, "getBoundingClientRect").mockReturnValue(paneRect(800, 600));
    vi.spyOn(controls, "getBoundingClientRect").mockReturnValue({
      left: 300,
      top: 12,
      width: 180,
      height: 32,
      right: 480,
      bottom: 44,
      x: 300,
      y: 12,
      toJSON: () => ({}),
    });

    fireEvent.pointerDown(pill, { button: 0, clientX: 320, clientY: 20, pointerId: 9 });
    fireEvent.pointerMove(pill, { button: 0, clientX: 380, clientY: 90, pointerId: 9 });
    fireEvent.pointerCancel(pill, { button: 0, clientX: 380, clientY: 90, pointerId: 9 });
    expect(controls.style.left).toBe("360px");

    fireEvent.click(pill);
    expect(screen.queryByRole("button", { name: "Session controls" })).toBeNull();
  });

  it("syncs rdSetInputCapture on focus, blur, captureShortcuts, remapCmdToCtrl (default true), and unmount", async () => {
    const { view } = await renderConnected();
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;

    // Unfocused initially: capture gate inactive, default remapCmdToCtrl=true.
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: null,
      captureShortcuts: false,
      remapCmdToCtrl: true,
    }));

    act(() => { imeProxy.focus(); });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: true,
    }));

    // Toggle remapCmdToCtrl off in Keys menu and verify persistence + IPC sync.
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-remap-cmd-ctrl-toggle"));
    expect(window.localStorage.getItem(RD_REMAP_CMD_TO_CTRL_STORAGE_KEY)).toBe("false");
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    act(() => { imeProxy.focus(); });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: false,
    }));

    // Toggle captureShortcuts off -> capture gate deactivates.
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-capture-shortcuts-toggle"));
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    act(() => { imeProxy.focus(); });
    await waitFor(() => expect(invoke).toHaveBeenLastCalledWith("cmd_rd_set_input_capture", {
      sessionId: null,
      captureShortcuts: false,
      remapCmdToCtrl: false,
    }));

    // Re-enable captureShortcuts, then blur -> capture gate clears.
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-capture-shortcuts-toggle"));
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    act(() => { imeProxy.focus(); });
    await waitFor(() => expect(invoke).toHaveBeenLastCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: false,
    }));

    fireEvent.blur(imeProxy, { relatedTarget: document.body });
    await waitFor(() => expect(invoke).toHaveBeenLastCalledWith("cmd_rd_set_input_capture", {
      sessionId: null,
      captureShortcuts: false,
      remapCmdToCtrl: false,
    }));

    invoke.mockClear();
    view.unmount();
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: null,
      captureShortcuts: false,
      remapCmdToCtrl: false,
    }));
  });

  it("passes modifier bitmask, lets Dead key pass, blocks post-compositionend duplicate keydown, and respects remote IME mode", async () => {
    await renderConnected();
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;

    // 1. Key events carry the DOM modifier bitmask.
    fireEvent.keyDown(imeProxy, { code: "KeyC", key: "c", ctrlKey: true, shiftKey: true });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({
      kind: "key",
      code: "KeyC",
      down: true,
      modifiers: RD_MOD_CTRL | RD_MOD_SHIFT,
    }));

    // 2. Dead key passes through without preventDefault in local IME mode.
    const deadEvent = new KeyboardEvent("keydown", { key: "Dead", code: "Quote", bubbles: true, cancelable: true });
    imeProxy.dispatchEvent(deadEvent);
    expect(deadEvent.defaultPrevented).toBe(false);
    expect(sentInputEvents().some((e) => e.kind === "key" && e.code === "Quote")).toBe(false);

    // 3. Post-compositionend re-delivered keydown is suppressed (no duplicate unicodeText or KeyDown).
    invoke.mockClear();
    fireEvent.compositionStart(imeProxy);
    fireEvent.compositionEnd(imeProxy, { data: "한" });
    fireEvent.keyDown(imeProxy, { key: "한", code: "KeyG", repeat: false });
    fireEvent.keyUp(imeProxy, { key: "한", code: "KeyG" });
    await waitFor(() => expect(sentInputEvents()).toEqual([{ kind: "unicodeText", text: "한" }]));

    // 4. Switching to Remote IME mode forwards physical key codes (including Lang1 and non-ASCII keys).
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-ime-mode-toggle"));
    expect(screen.getByTestId("rd-ime-mode-label")).toHaveTextContent("Remote IME (Raw keys)");
    expect(window.localStorage.getItem(RD_IME_MODE_STORAGE_KEY)).toBe("remote");
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));

    invoke.mockClear();
    fireEvent.keyDown(imeProxy, { key: "한", code: "KeyG" });
    fireEvent.keyDown(imeProxy, { key: "HangulMode", code: "Lang1" });
    await waitFor(() => expect(sentInputEvents()).toEqual([
      { kind: "key", code: "KeyG", down: true, modifiers: 0 },
      { kind: "key", code: "Lang1", down: true, modifiers: 0 },
    ]));
  });

  it("preserves textarea.value across immediate next compositionstart and renders preedit pill on compositionupdate", async () => {
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", vi.fn((cb: FrameRequestCallback) => {
      frames.push(cb);
      return frames.length;
    }));
    vi.stubGlobal("cancelAnimationFrame", vi.fn());

    await renderConnected();
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;

    fireEvent.compositionStart(imeProxy);
    fireEvent.compositionUpdate(imeProxy, { data: "하" });
    expect(screen.getByTestId("rd-ime-preedit")).toHaveTextContent("하");

    imeProxy.value = "한";
    fireEvent.compositionEnd(imeProxy, { data: "한" });
    // Preedit clears immediately, but textarea.value is NOT wiped synchronously inside compositionend.
    expect(screen.queryByTestId("rd-ime-preedit")).toBeNull();
    expect(imeProxy.value).toBe("한");

    // Next 2-bulsik syllable starts immediately before rAF runs -> deferred wipe must NOT clear it.
    imeProxy.value = "한ㄱ";
    fireEvent.compositionStart(imeProxy);
    for (const cb of frames.splice(0)) cb(16);
    expect(imeProxy.value).toBe("한ㄱ");

    // Once composition ends without a new start, rAF clears textarea.value cleanly.
    fireEvent.compositionEnd(imeProxy, { data: "글" });
    for (const cb of frames.splice(0)) cb(32);
    expect(imeProxy.value).toBe("");
    await waitFor(() => expect(sentInputEvents()).toEqual([
      { kind: "unicodeText", text: "한" },
      { kind: "unicodeText", text: "글" },
    ]));
  });

  it("syncs pasted text via clipboard channel instead of typing unicodeText keystrokes", async () => {
    await renderConnected();
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;

    const clipboardData = {
      items: [{ type: "text/plain" }],
      getData: (type: string) => (type === "text/plain" ? "pasted snippet\nline 2" : ""),
    };
    fireEvent.paste(imeProxy, { clipboardData });

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_send_clipboard", {
      rdSessionId: "rd-1",
      text: "pasted snippet\nline 2",
    }));
    expect(sentInputEvents().some((event) => event.kind === "unicodeText")).toBe(false);
  });

  it("syncs pointer position before wheel events, sends discrete flag, and sets wheel-owner in fullscreen", async () => {
    const { pane } = await renderConnected();
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(paneRect(400, 200));
    act(() => channels[0].onmessage(nativePresentedFrame(400, 200)));

    expect(pane).toHaveAttribute("data-native-terminal-wheel-owner", "false");
    fireEvent.click(screen.getByTestId("rd-fullscreen-toggle"));
    expect(pane).toHaveAttribute("data-rd-fullscreen", "true");
    expect(pane).toHaveAttribute("data-native-terminal-wheel-owner", "true");
    fireEvent.click(screen.getByTestId("rd-fullscreen-toggle"));
    expect(pane).toHaveAttribute("data-native-terminal-wheel-owner", "false");

    // First wheel at (100, 50) syncs pointer position before forwarding the discrete wheel notch.
    fireEvent.wheel(canvas, { clientX: 100, clientY: 50, deltaX: 0, deltaY: 120, deltaMode: 0 });
    await waitFor(() => expect(sentInputEvents()).toEqual([
      { kind: "mouseMove", x: 0.25, y: 0.25 },
      { kind: "wheel", dx: 0, dy: 120, discrete: true },
    ]));

    // Second wheel at the exact same pointer coordinates skips redundant mouseMove.
    invoke.mockClear();
    fireEvent.wheel(canvas, { clientX: 100, clientY: 50, deltaX: 0, deltaY: 3, deltaMode: 1 });
    await waitFor(() => expect(sentInputEvents()).toEqual([
      { kind: "wheel", dx: 0, dy: 100, discrete: true },
    ]));
  });

  it("displays FRAME_KIND_NOTICE banners and uses native clipboard IPC wrappers in clipboard panel", async () => {
    await renderConnected();
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_read_local_clipboard") return "native-local-clip";
      if (command === "cmd_rd_write_local_clipboard") return undefined;
      return undefined;
    });

    act(() => channels[0].onmessage(noticeFrame("error", "Remote host clipboard sync failed")));
    const notice = await screen.findByTestId("rd-toolbar-notice");
    expect(notice).toHaveAttribute("role", "alert");
    expect(notice).toHaveTextContent("Remote host clipboard sync failed");

    act(() => channels[0].onmessage(clipboardFrame("from-remote-host")));
    fireEvent.click(screen.getByTestId("rd-clipboard-trigger"));

    fireEvent.click(screen.getByTestId("rd-clipboard-send-local"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_read_local_clipboard", undefined));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_send_clipboard", {
      rdSessionId: "rd-1",
      text: "native-local-clip",
    }));

    fireEvent.click(screen.getByTestId("rd-clipboard-copy-remote"));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_write_local_clipboard", {
      text: "from-remote-host",
    }));
  });

  it("auto-focuses when autoFocus is set, forces all-keys capture in fullscreen with Ctrl+Shift+Alt+F exit, and keeps focus after minimizing controls", async () => {
    __resetRdInputCaptureForTests();
    const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible autoFocus />);
    await waitFor(() => expect(channels.length).toBeGreaterThanOrEqual(1));
    act(() => channels[0].onmessage(statusFrame("connected")));
    act(() => channels[0].onmessage(nativePresentedFrame(1280, 720)));
    const pane = screen.getByTestId("remote-desktop-pane");
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;

    // Dedicated RD canvas auto-focuses remote input and claims native shortcut capture immediately.
    await waitFor(() => expect(document.activeElement).toBe(imeProxy));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: true,
    }));

    // Even if user turns captureShortcuts off, fullscreen mode forces full capture (`fullscreen: true`).
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    fireEvent.click(screen.getByTestId("rd-capture-shortcuts-toggle"));
    fireEvent.click(screen.getByTestId("rd-keys-trigger"));
    await waitFor(() => expect(invoke).toHaveBeenLastCalledWith("cmd_rd_set_input_capture", {
      sessionId: null,
      captureShortcuts: false,
      remapCmdToCtrl: true,
    }));

    fireEvent.click(screen.getByTestId("rd-fullscreen-toggle"));
    expect(pane).toHaveAttribute("data-rd-fullscreen", "true");
    expect(pane).toHaveAttribute("data-rd-fullscreen-capture", "true");
    await waitFor(() => expect(document.activeElement).toBe(imeProxy));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: true,
      fullscreen: true,
    }));

    // Minimizing controls returns focus to remote input instead of dropping it to document.body.
    fireEvent.click(screen.getByTestId("rd-controls-minimize"));
    expect(document.activeElement).toBe(imeProxy);

    // Even if focus momentarily lands on document.body in fullscreen, keys forward via the window fallback.
    invoke.mockClear();
    imeProxy.blur();
    fireEvent.keyDown(document.body, { key: "Escape", code: "Escape" });
    await waitFor(() => expect(sentInputEvents()).toContainEqual({
      kind: "key",
      code: "Escape",
      down: true,
      modifiers: 0,
    }));

    // An external shortcut recorder (data-shortcut-recorder="") must not have keys stolen in fullscreen.
    const recorder = document.createElement("button");
    recorder.setAttribute("data-shortcut-recorder", "");
    document.body.appendChild(recorder);
    try {
      invoke.mockClear();
      recorder.focus();
      fireEvent.keyDown(recorder, { key: "k", code: "KeyK", metaKey: true });
      expect(sentInputEvents().some((event) => event.kind === "key" && event.code === "KeyK")).toBe(false);
    } finally {
      recorder.remove();
    }

    // Ctrl+Shift+Alt+F exits fullscreen locally and is never forwarded to the remote host.
    invoke.mockClear();
    fireEvent.keyDown(imeProxy, { key: "f", code: "KeyF", ctrlKey: true, shiftKey: true, altKey: true });
    expect(pane).toHaveAttribute("data-rd-fullscreen", "false");
    expect(sentInputEvents().some((event) => event.kind === "key" && event.code === "KeyF")).toBe(false);
    view.unmount();
  });

  it("forwards Option dead-key chords, Korean-IME modified chords, idle function keys, and tracked keyups in local IME mode", async () => {
    await renderConnected();
    const imeProxy = screen.getByTestId("remote-desktop-ime-proxy") as HTMLTextAreaElement;
    act(() => { imeProxy.focus(); });
    invoke.mockClear();

    // 1. macOS Option+E produces key="Dead" with altKey=true: must forward physical KeyE + ALT.
    const optE = new KeyboardEvent("keydown", { key: "Dead", code: "KeyE", altKey: true, bubbles: true, cancelable: true });
    imeProxy.dispatchEvent(optE);
    expect(optE.defaultPrevented).toBe(true);

    // Releasing KeyE after Alt was already released (key="Dead", altKey=false) still forwards keyup so it never sticks.
    const optEUp = new KeyboardEvent("keyup", { key: "Dead", code: "KeyE", altKey: false, bubbles: true, cancelable: true });
    imeProxy.dispatchEvent(optEUp);

    // 2. Interrupting active Korean IME composition with Ctrl+C must forward Ctrl+C and reset
    // local IME state so subsequent non-modified keys are not wedged.
    fireEvent.compositionStart(imeProxy);
    imeProxy.value = "ㅎ";
    fireEvent.keyDown(imeProxy, { key: "Process", keyCode: 229, code: "KeyC", ctrlKey: true });
    expect(imeProxy.value).toBe("");
    fireEvent.keyDown(imeProxy, { key: "a", code: "KeyA" });

    // 3. Idle non-text function key tagged with keyCode=229 forwards cleanly.
    fireEvent.keyDown(imeProxy, { key: "Process", keyCode: 229, code: "F5" });

    await waitFor(() => expect(sentInputEvents()).toEqual([
      { kind: "key", code: "KeyE", down: true, modifiers: RD_MOD_ALT },
      { kind: "key", code: "KeyE", down: false, modifiers: 0 },
      { kind: "key", code: "KeyC", down: true, modifiers: RD_MOD_CTRL },
      { kind: "key", code: "KeyA", down: true, modifiers: 0 },
      { kind: "key", code: "F5", down: true, modifiers: 0 },
    ]));
  });

  it("prevents a hidden or unmounting sibling RemoteDesktopPane from clobbering the active pane's native capture", async () => {
    __resetRdInputCaptureForTests();
    let connectIndex = 0;
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_rd_connect") {
        connectIndex += 1;
        return { rdSessionId: `rd-${connectIndex}` };
      }
      if (command === "cmd_rd_surface_attach") return { backend: "canvas2d", reason: null };
      return undefined;
    });

    const first = render(<RemoteDesktopPane hostId="host-a" label="Alpha" visible autoFocus />);
    await waitFor(() => expect(channels.length).toBe(1));
    act(() => channels[0].onmessage(statusFrame("connected")));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_rd_set_input_capture", {
      sessionId: "rd-1",
      captureShortcuts: true,
      remapCmdToCtrl: true,
    }));

    invoke.mockClear();
    // Mount a second hidden pane and unmount it: must never send sessionId: null over Alpha's capture.
    const second = render(<RemoteDesktopPane hostId="host-b" label="Beta" visible={false} />);
    await waitFor(() => expect(channels.length).toBe(2));
    act(() => channels[1].onmessage(statusFrame("connected")));
    second.unmount();

    const clearedCalls = invoke.mock.calls.filter(
      ([cmd, args]) => cmd === "cmd_rd_set_input_capture" && (args as { sessionId?: unknown })?.sessionId === null,
    );
    expect(clearedCalls).toEqual([]);
    first.unmount();
  });

  it("caches canvas and viewport layout rects across high-rate pointermove/wheel bursts and invalidates on resize/scroll", async () => {
    await renderConnected();
    const canvas = screen.getByTestId("remote-desktop-canvas") as HTMLCanvasElement;
    const viewport = canvas.parentElement as HTMLDivElement;
    act(() => channels[0].onmessage(nativePresentedFrame(400, 200)));

    let currentCanvasRect = paneRect(400, 200);
    const canvasRectSpy = vi.spyOn(canvas, "getBoundingClientRect").mockImplementation(() => currentCanvasRect);
    const viewportRectSpy = vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue(paneRect(400, 200));

    // Burst of 200 pointermove + 50 wheel events must measure canvas layout only once.
    for (let i = 0; i < 200; i += 1) {
      fireEvent.pointerMove(canvas, { clientX: 50 + (i % 100), clientY: 50, pointerId: 1 });
    }
    for (let i = 0; i < 50; i += 1) {
      fireEvent.wheel(canvas, { clientX: 80 + i, clientY: 60, deltaX: 0, deltaY: 120, deltaMode: 0 });
    }
    expect(canvasRectSpy).toHaveBeenCalledTimes(1);

    // Window resize invalidates the cached rect so the next pointermove observes the new geometry.
    currentCanvasRect = paneRect(800, 400);
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    invoke.mockClear();
    fireEvent.pointerMove(canvas, { clientX: 200, clientY: 100, pointerId: 1 });
    expect(canvasRectSpy).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(sentInputEvents()).toContainEqual({ kind: "mouseMove", x: 0.25, y: 0.25 }));

    // Switch to 1:1 (actual) mode: rapid edge pointermoves batch scrollLeft/scrollTop into rAF
    // without calling viewport.getBoundingClientRect() on every event.
    fireEvent.click(screen.getByTestId("rd-quality-trigger"));
    fireEvent.click(screen.getByTestId("rd-scale-actual"));
    await waitFor(() => expect(canvas).toHaveAttribute("data-rd-fit-mode", "actual"));
    canvasRectSpy.mockClear();
    viewportRectSpy.mockClear();

    const rafQueue: FrameRequestCallback[] = [];
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    try {
      viewport.scrollLeft = 100;
      viewport.scrollTop = 100;
      for (let i = 0; i < 20; i += 1) {
        fireEvent.pointerMove(canvas, { clientX: 10, clientY: 10 });
      }
      // Cached rect: 1 read for viewport, 1 read for canvas across all 20 moves.
      expect(viewportRectSpy).toHaveBeenCalledTimes(1);
      expect(canvasRectSpy).toHaveBeenCalledTimes(1);
      // Edge pan writes (and coalesced input flush) are deferred to O(1) rAF callbacks
      // with no synchronous scrollLeft mutation during the 20 pointermove burst.
      expect(viewport.scrollLeft).toBe(100);
      expect(rafQueue.length).toBeGreaterThanOrEqual(1);
      expect(rafQueue.length).toBeLessThanOrEqual(2);
      act(() => {
        while (rafQueue.length > 0) {
          rafQueue.shift()?.(16);
        }
      });
      expect(viewport.scrollLeft).toBeLessThan(100);
      expect(viewport.scrollTop).toBeLessThan(100);
    } finally {
      rafSpy.mockRestore();
    }
  });

  it("auto-retries with capped backoff after an established session drops and shows only Reconnecting…", async () => {
    vi.useFakeTimers();
    try {
      let connects = 0;
      invoke.mockImplementation(async (command: string) => {
        if (command === "cmd_rd_connect") {
          connects += 1;
          if (connects === 2) throw { code: "RD_HOST_OFFLINE", message: "socket reset", details: {} };
          return { rdSessionId: `rd-${connects}` };
        }
        return undefined;
      });

      render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
      await act(async () => { await Promise.resolve(); });
      expect(connects).toBe(1);
      act(() => channels[0].onmessage(statusFrame("connected")));

      // Dropping an established stream shows the Reconnecting… spinner with no reason, label, or Retry button.
      act(() => channels[0].onmessage(statusFrame("ended", "EOF on relay")));
      const overlay = screen.getByTestId("remote-desktop-overlay");
      expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("Reconnecting…");
      expect(overlay).not.toHaveTextContent("EOF on relay");
      expect(overlay).not.toHaveTextContent("Studio");
      expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

      // First retry after 1s fails with transient offline; stays Reconnecting… and backs off to 2s.
      await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
      expect(connects).toBe(2);
      expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("Reconnecting…");

      await act(async () => { await vi.advanceTimersByTimeAsync(1_999); });
      expect(connects).toBe(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(connects).toBe(3);

      act(() => channels[channels.length - 1].onmessage(statusFrame("connected")));
      expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-rd-state", "connected");
    } finally {
      vi.useRealTimers();
    }
  });

  it("stops auto-retrying on non-retryable refusal and never auto-retries after user disconnect or first-connect failure", async () => {
    vi.useFakeTimers();
    try {
      // 1. First-connect refusal must not auto-retry.
      let connects = 0;
      invoke.mockImplementation(async (command: string) => {
        if (command === "cmd_rd_connect") {
          connects += 1;
          throw { code: "RD_HOST_OFFLINE", message: "raw backend trace", details: {} };
        }
        return undefined;
      });
      const first = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
      await act(async () => { await Promise.resolve(); });
      expect(connects).toBe(1);
      expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("offline or unreachable");
      expect(screen.getByRole("button", { name: "Reconnect" })).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(5_000); });
      expect(connects).toBe(1);
      first.unmount();

      // 2. Established session that hits a permission error on retry stops and shows the plain error.
      connects = 0;
      invoke.mockImplementation(async (command: string) => {
        if (command === "cmd_rd_connect") {
          connects += 1;
          if (connects === 1) return { rdSessionId: "rd-1" };
          throw { code: "RD_PERMISSION_REQUIRED", message: "CGPreflightScreenCaptureAccess denied", details: {} };
        }
        return undefined;
      });
      const second = render(<RemoteDesktopPane hostId="host-2" label="Lab" visible />);
      await act(async () => { await Promise.resolve(); });
      act(() => channels[channels.length - 1].onmessage(statusFrame("connected")));
      act(() => channels[channels.length - 1].onmessage(statusFrame("ended")));
      await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
      expect(connects).toBe(2);
      expect(screen.getByTestId("remote-desktop-status")).toHaveTextContent("The machine has not granted remote desktop access to this device.");
      expect(screen.getByRole("button", { name: "Reconnect" })).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
      expect(connects).toBe(2);
      second.unmount();

      // 3. Established session that hits an update-required error on retry stops auto-retrying.
      connects = 0;
      invoke.mockImplementation(async (command: string) => {
        if (command === "cmd_rd_connect") {
          connects += 1;
          if (connects === 1) return { rdSessionId: "rd-upgrade-1" };
          throw { code: "DAEMON_UPGRADE_REQUIRED", message: "daemon protocol too old", details: {} };
        }
        return undefined;
      });
      const upgradeView = render(<RemoteDesktopPane hostId="host-upgrade" label="Build" visible />);
      await act(async () => { await Promise.resolve(); });
      act(() => channels[channels.length - 1].onmessage(statusFrame("connected")));
      act(() => channels[channels.length - 1].onmessage(statusFrame("ended")));
      await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
      expect(connects).toBe(2);
      expect(screen.getByRole("button", { name: "Reconnect" })).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
      expect(connects).toBe(2);
      upgradeView.unmount();

      // 4. Explicit user disconnect never auto-retries.
      connects = 0;
      invoke.mockImplementation(async (command: string) => {
        if (command === "cmd_rd_connect") {
          connects += 1;
          return { rdSessionId: `rd-${connects}` };
        }
        return undefined;
      });
      render(<RemoteDesktopPane hostId="host-3" label="Desk" visible />);
      await act(async () => { await Promise.resolve(); });
      act(() => channels[channels.length - 1].onmessage(statusFrame("connected")));
      fireEvent.click(screen.getByTestId("rd-disconnect-btn"));
      fireEvent.click(screen.getByRole("button", { name: "End session" }));
      await act(async () => { await vi.advanceTimersByTimeAsync(5_000); });
      expect(connects).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });
});
