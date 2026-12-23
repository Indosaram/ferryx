import { emit } from "@tauri-apps/api/event";
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import React, { useState } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import { RD_FRAME_KIND_META, RD_FRAME_KIND_STATUS, RD_FRAME_KIND_VIDEO, RD_MIC_STATE_EVENT, RD_VIDEO_HEADER_BYTES } from "../lib/remoteDesktop";
import { APPEARANCE_SETTINGS_STORAGE_KEY, RD_STATS_OVERLAY_STORAGE_KEY } from "../lib/storageKeys";
import { GlobalRemoteDesktopCanvas } from "../components/remoteDesktop/GlobalRemoteDesktopCanvas";
import { RemoteDesktopActivitySidebar } from "../components/remoteDesktop/RemoteDesktopActivitySidebar";
import { remoteDesktopStore } from "../state/remoteDesktopStore";
import { remoteHostStore } from "../state/remoteHostStore";
import micStates from "./fixtures/rd-mic-states.json";

const params = new URLSearchParams(window.location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
const stateParam = params.get("state");
/** A key of fixtures/rd-mic-states.json: connects the session and reports that microphone state. */
const fixtureMicState = micStates[params.get("mic") as keyof typeof micStates];
/** `stats=1` opens the statistics overlay and gives a switched-on microphone host statistics. */
const showStats = params.get("stats") === "1";
const micState =
  showStats && fixtureMicState?.enabled
    ? { ...fixtureMicState, stats: { lossPermille: 4, fecFrames: 3, plcFrames: 1, bufferedMs: 40 } }
    : fixtureMicState;
if (showStats) window.localStorage.setItem(RD_STATS_OVERLAY_STORAGE_KEY, "true");
/** `view=only`: a connected session whose host cannot inject input, drawn by a native surface. */
const viewOnly = params.get("view") === "only";

/** Stands in for the native child window: it sits above the WebView and covers its bounds. */
function drawNativeSurface(bounds: { x: number; y: number; width: number; height: number }) {
  const surface = document.getElementById("qa-native-surface") ?? document.body.appendChild(document.createElement("div"));
  surface.id = "qa-native-surface";
  surface.textContent = "native video surface";
  surface.style.cssText = `position:fixed;z-index:2147483647;display:flex;align-items:center;justify-content:center;background:#1f4e79;color:#fff;left:${bounds.x}px;top:${bounds.y}px;width:${bounds.width}px;height:${bounds.height}px`;
}
document.documentElement.dataset.theme = theme;
window.localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme }));
applyAppearanceSettings(loadAppearanceSettings());

const latency = (p50Us: number, p95Us: number, p99Us: number) => ({ frames: 600, p50Us, p95Us, p99Us, maxUs: p99Us });

/** One video frame message: a plain desktop with a window on it. */
async function videoFrame(): Promise<Uint8Array> {
  const canvas = document.createElement("canvas");
  canvas.width = 1280;
  canvas.height = 720;
  const context = canvas.getContext("2d");
  if (!context) throw new Error("no 2d canvas");
  context.fillStyle = "#1f3a5f";
  context.fillRect(0, 0, 1280, 720);
  context.fillStyle = "#e8edf3";
  context.fillRect(520, 140, 640, 440);
  context.fillStyle = "#9fb3c8";
  context.fillRect(520, 140, 640, 32);
  const jpeg = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/jpeg"));
  if (!jpeg) throw new Error("no JPEG encoder");
  const message = new Uint8Array(RD_VIDEO_HEADER_BYTES + jpeg.size);
  const header = new DataView(message.buffer);
  header.setUint8(0, RD_FRAME_KIND_VIDEO);
  header.setUint32(1, canvas.width, true);
  header.setUint32(5, canvas.height, true);
  header.setBigUint64(9, 1n, true);
  message.set(new Uint8Array(await jpeg.arrayBuffer()), RD_VIDEO_HEADER_BYTES);
  return message;
}

mockWindows("main");
(window as unknown as { isTauri?: boolean }).isTauri = true;
mockIPC((command, args) => {
  if (command === "cmd_rd_supported" || command === "cmd_rd_is_supported") return true;
  if (command === "cmd_rd_host_state") {
    return {
      running: true,
      enabled: true,
      allowInput: true,
      allowClipboard: true,
      sessions: [],
      pending: [],
      error: null,
    };
  }
  if (command === "cmd_remote_devices") {
    return [
      { id: "dev-1", name: "MacBook Pro (Work)" },
    ];
  }
  if (command === "cmd_ssh_list_hosts") {
    return [
      {
        id: "dev-ssh-box",
        label: "Dev SSH Box",
        hostname: "100.80.12.5",
        username: "indo",
        source: "config",
        authMethod: "agent",
      },
    ];
  }
  if (command === "cmd_rd_list_audio_devices") {
    return [
      { name: "MacBook Pro Speakers", isDefault: true },
      { name: "Studio Display Audio", isDefault: false },
    ];
  }
  if (command === "cmd_rd_list_mic_devices") {
    return [
      { name: "MacBook Pro Microphone", isDefault: true },
      { name: "USB Podcast Microphone", isDefault: false },
    ];
  }
  if (command === "cmd_rd_stats") {
    return {
      rdSessionId: "rd-qa-1",
      presentBackend: "wgpu",
      hwAccel: "VideoToolbox",
      codec: "H.264",
      transportMode: "quic_datagram",
      frameWidth: 2560,
      frameHeight: 1440,
      scalePermille: 1000,
      targetFps: 60,
      presentFps: 59.8,
      abrTargetBitrate: 18_400_000,
      packetLossRatio: 0,
      droppedFrames: 0,
      audioActive: true,
      audioUnderruns: 0,
      audioDrops: 0,
      decodeUs: latency(1400, 2100, 2900),
      presentUs: latency(400, 700, 1100),
      networkUs: latency(4200, 5800, 7100),
      captureToPresentUs: latency(9800, 12400, 14900),
    };
  }
  if (viewOnly && command === "cmd_rd_surface_attach") {
    drawNativeSurface((args as { bounds: Parameters<typeof drawNativeSurface>[0] }).bounds);
    return { backend: "wgpu" };
  }
  if (viewOnly && command === "cmd_rd_surface_update_bounds") {
    const { bounds, visible } = args as { bounds: Parameters<typeof drawNativeSurface>[0]; visible: boolean };
    if (visible) drawNativeSurface(bounds);
    return null;
  }
  if (command === "cmd_rd_connect") {
    if (stateParam === "error") {
      return Promise.reject({ code: "RD_HOST_OFFLINE", message: "The remote machine is offline or unreachable." });
    }
    if (micState) {
      const { frames } = args as { frames: { onmessage: (payload: Uint8Array) => void } };
      const status = new TextEncoder().encode(JSON.stringify({ state: "connected", reason: null }));
      // Like the backend: the status follows the connect reply, and the state repeats.
      window.setTimeout(() => frames.onmessage(Uint8Array.of(RD_FRAME_KIND_STATUS, ...status)), 50);
      window.setInterval(() => void emit(RD_MIC_STATE_EVENT, micState), 200);
      // The statistics overlay reads over the desktop picture, not over "Waiting for video".
      if (showStats) void videoFrame().then((frame) => window.setTimeout(() => frames.onmessage(frame), 100));
    }
    if (viewOnly) {
      const { frames } = args as { frames: { onmessage: (payload: Uint8Array) => void } };
      const encode = (kind: number, body: unknown) => Uint8Array.of(kind, ...new TextEncoder().encode(JSON.stringify(body)));
      window.setTimeout(() => {
        frames.onmessage(encode(RD_FRAME_KIND_STATUS, { state: "connected", reason: null }));
        frames.onmessage(encode(RD_FRAME_KIND_META, {
          route: "direct", hostName: "Studio Mac", displays: [], activeDisplay: 0, supportsStreamOptions: true,
          width: 2560, height: 1440, codec: "h264", targetFps: 60, scalePermille: 1000, jpegQuality: 72,
          maxPresentFps: 60, fps: 60, rttMs: 8, packetLossRatio: 0, clipboardAllowed: true,
          inputAllowed: false, inputUnavailable: true, audioAvailable: true, audioMuted: false,
          displayModes: [], displayModeError: null,
        }));
      }, 50);
    }
    return { rdSessionId: "rd-qa-1", supportsStreamOptions: true };
  }
  return null;
}, { shouldMockEvents: true });

remoteHostStore.setHosts([
  {
    hostId: "studio-mac",
    machineId: "studio-mac",
    name: "Studio Mac",
    displayName: "Studio Mac",
    address: "100.65.239.35",
    transport: "tailscale",
    authStatus: "paired",
    online: true,
    grantScope: "machine",
    generation: "1",
    latencyMs: 8,
  },
  {
    hostId: "omarchy-work",
    machineId: "omarchy-work",
    name: "Omarchy Linux",
    displayName: "Omarchy Linux",
    address: "https://relay.ferryx.dev",
    transport: "relay",
    authStatus: "paired",
    online: true,
    grantScope: "machine",
    generation: "1",
    latencyMs: 24,
  },
  {
    hostId: "maho-win",
    machineId: "maho-win",
    name: "Windows Box",
    displayName: "Windows Box",
    address: "100.78.73.120",
    transport: "tailscale",
    authStatus: "paired",
    online: false,
    grantScope: "machine",
    generation: "1",
    lastSeenAt: Date.now() - 2 * 60 * 60 * 1000,
  },
]);

if (stateParam === "session" || stateParam === "connecting" || stateParam === "error") {
  void remoteDesktopStore.connect("studio-mac", "Studio Mac");
}

function Harness() {
  const [activeHostId, setActiveHostId] = useState<string | null>(
    stateParam === "session" || stateParam === "connecting" || stateParam === "error" ? "studio-mac" : null,
  );
  return (
    <div className="flex h-screen w-screen overflow-hidden bg-background text-foreground">
      <div className="hidden w-12 shrink-0 border-r border-border bg-sidebar md:block" data-testid="harness-activity-rail" />
      <div className="hidden h-full md:flex">
        <RemoteDesktopActivitySidebar activeHostId={activeHostId} onSelectHost={(id) => setActiveHostId(id ?? null)} />
      </div>
      <GlobalRemoteDesktopCanvas
        active
        activeHostId={activeHostId}
        onSelectHost={(id) => setActiveHostId(id ?? null)}
      />
    </div>
  );
}

const el = document.getElementById("root");
if (el) {
  ReactDOM.createRoot(el).render(
    <React.StrictMode>
      <Harness />
    </React.StrictMode>,
  );
}
