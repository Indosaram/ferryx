// Comprehensive browser-rendered QA harness for all 6 Maho Remote Desktop surfaces over mocked IPC.
// Supports legacy params (`?state=session|connecting|error&theme=dark|light`, `?mic=<fixture>`,
// `&stats=1`, `?view=only`) plus `?view=<surface>`:
//   library | library-empty | library-filtered-empty | sidebar-states |
//   modal-wake | host-standalone | host-standalone-stopped | host-consent |
//   session-live | session-details | session-minimized |
//   session-menu-display | session-menu-keys | session-menu-quality |
//   session-menu-clipboard | session-menu-files |
//   session-connecting | session-waiting-frame | session-error | session-degraded-hud
import { emit } from "@tauri-apps/api/event";
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import React, { useEffect, useState } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import {
  APPEARANCE_SETTINGS_STORAGE_KEY,
  RD_AUDIO_MUTED_STORAGE_KEY,
  RD_PLAYOUT_MODE_STORAGE_KEY,
  RD_SCALE_MODE_STORAGE_KEY,
  RD_STATS_OVERLAY_STORAGE_KEY,
} from "../lib/storageKeys";
import {
  RD_FRAME_KIND_CLIPBOARD,
  RD_FRAME_KIND_CLIPBOARD_IMAGE,
  RD_FRAME_KIND_META,
  RD_FRAME_KIND_NATIVE_PRESENTED,
  RD_FRAME_KIND_STATUS,
  RD_FRAME_KIND_VIDEO,
  RD_HOST_CONSENT_EVENT,
  RD_MIC_STATE_EVENT,
  RD_VIDEO_HEADER_BYTES,
  type RdHostState,
  type RdSessionMeta,
  type RdSessionStats,
} from "../lib/remoteDesktop";
import { GlobalRemoteDesktopCanvas } from "../components/remoteDesktop/GlobalRemoteDesktopCanvas";
import { RemoteDesktopActivitySidebar } from "../components/remoteDesktop/RemoteDesktopActivitySidebar";
import {
  RemoteDesktopConsentDialog,
  RemoteDesktopHostSection,
} from "../components/settings/remote/RemoteDesktopHostSection";
import { remoteDesktopStore } from "../state/remoteDesktopStore";
import { remoteHostStore, type HostEndpoint } from "../state/remoteHostStore";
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
const viewParam = params.get("view") ?? "";
/** `view=only`: a connected session whose host cannot inject input, drawn by a native surface. */
const viewOnly = viewParam === "only";
const view = viewOnly
  ? "session-view-only"
  : viewParam ||
    (stateParam === "session"
      ? "session-live"
      : stateParam === "connecting"
        ? "session-connecting"
        : stateParam === "error"
          ? "session-error"
          : micState
            ? "session-live"
            : "library");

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

const isLiveSessionView =
  view.startsWith("session-") &&
  view !== "session-connecting" &&
  view !== "session-waiting-frame" &&
  view !== "session-error" &&
  !viewOnly;
const wantsStatsOpen =
  showStats ||
  (params.get("stats") !== "0" &&
    !micState &&
    !viewOnly &&
    (view === "session-live" ||
      view === "session-details" ||
      view === "session-minimized" ||
      view === "session-degraded-hud"));

window.localStorage.setItem(RD_STATS_OVERLAY_STORAGE_KEY, wantsStatsOpen ? "true" : "false");
window.localStorage.setItem(RD_PLAYOUT_MODE_STORAGE_KEY, view === "session-degraded-hud" ? "adaptive" : "immediate");
window.localStorage.setItem(RD_SCALE_MODE_STORAGE_KEY, "fit");
window.localStorage.setItem(RD_AUDIO_MUTED_STORAGE_KEY, "false");

function encodeJsonFrame(kind: number, payload: unknown): Uint8Array {
  const body = new TextEncoder().encode(JSON.stringify(payload));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = kind;
  bytes.set(body, 1);
  return bytes;
}

function encodeNativePresentedFrame(width: number, height: number): Uint8Array {
  const bytes = new Uint8Array(9);
  const dv = new DataView(bytes.buffer);
  bytes[0] = RD_FRAME_KIND_NATIVE_PRESENTED;
  dv.setUint32(1, width, true);
  dv.setUint32(5, height, true);
  return bytes;
}

function encodeVideoFrame(width: number, height: number, frameId: number, jpeg: Uint8Array): Uint8Array {
  const bytes = new Uint8Array(RD_VIDEO_HEADER_BYTES + jpeg.length);
  const dv = new DataView(bytes.buffer);
  bytes[0] = RD_FRAME_KIND_VIDEO;
  dv.setUint32(1, width, true);
  dv.setUint32(5, height, true);
  dv.setBigUint64(9, BigInt(frameId), true);
  bytes.set(jpeg, RD_VIDEO_HEADER_BYTES);
  return bytes;
}

/** Synchronously draws a crisp realistic desktop frame onto an offscreen canvas and encodes JPEG bytes. */
function buildMockDesktopJpegSync(light: boolean): Uint8Array {
  const w = 1280;
  const h = 720;
  const canvas = document.createElement("canvas");
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext("2d");
  if (!ctx) return new Uint8Array();

  // Subtle studio wallpaper gradient
  const bg = ctx.createLinearGradient(0, 0, w, h);
  if (light) {
    bg.addColorStop(0, "#cfd9e8");
    bg.addColorStop(0.5, "#c2cfdf");
    bg.addColorStop(1, "#b4c3d8");
  } else {
    bg.addColorStop(0, "#131722");
    bg.addColorStop(0.5, "#171d2b");
    bg.addColorStop(1, "#111622");
  }
  ctx.fillStyle = bg;
  ctx.fillRect(0, 0, w, h);

  // macOS top menu bar
  ctx.fillStyle = light ? "rgba(248, 250, 252, 0.90)" : "rgba(18, 22, 30, 0.90)";
  ctx.fillRect(0, 0, w, 28);
  ctx.fillStyle = light ? "#1e293b" : "#e2e8f0";
  ctx.font = "600 12px -apple-system, BlinkMacSystemFont, sans-serif";
  ctx.fillText("Finder   File   Edit   View   Window   Help", 22, 18);
  ctx.font = "500 12px ui-monospace, SFMono-Regular, monospace";
  ctx.fillText("Thu Dec 24   21:08", w - 148, 18);

  // Primary IDE / Editor window
  const wx = 74;
  const wy = 92;
  const ww = 760;
  const wh = 548;
  ctx.fillStyle = light ? "#ffffff" : "#1a1e27";
  ctx.beginPath();
  ctx.roundRect(wx, wy, ww, wh, 12);
  ctx.fill();
  ctx.strokeStyle = light ? "rgba(15, 23, 42, 0.14)" : "rgba(255, 255, 255, 0.09)";
  ctx.lineWidth = 1;
  ctx.stroke();

  // Window titlebar
  ctx.fillStyle = light ? "#f1f5f9" : "#151821";
  ctx.beginPath();
  ctx.roundRect(wx, wy, ww, 36, [12, 12, 0, 0]);
  ctx.fill();
  const dots = ["#ef4444", "#f59e0b", "#22c55e"];
  dots.forEach((c, i) => {
    ctx.fillStyle = c;
    ctx.beginPath();
    ctx.arc(wx + 20 + i * 18, wy + 18, 5.5, 0, Math.PI * 2);
    ctx.fill();
  });
  ctx.fillStyle = light ? "#475569" : "#94a3b8";
  ctx.font = "500 12px ui-monospace, SFMono-Regular, monospace";
  ctx.fillText("ferryx-rd / session.rs — Studio Mac", wx + 92, wy + 22);

  // Code lines
  const lines = [
    "pub async fn negotiate_stream(&mut self, cfg: StreamConfig) -> Result<SessionMeta> {",
    "    let direct = self.probe_quic_datagram(cfg.peer_addr).await;",
    "    let route = if direct.is_ok() { Route::Direct } else { Route::Relay };",
    "    let encoder = HardwareEncoder::select(cfg.codec, cfg.target_fps)?;",
    "    self.abr.reset(cfg.max_bitrate_bps, cfg.scale_permille);",
    "    tracing::info!(?route, fps = cfg.target_fps, \"remote desktop stream ready\");",
    "    Ok(SessionMeta::from_active(route, encoder.caps(), &self.displays))",
    "}",
    "",
    "impl FramePacer {",
    "    pub fn next_deadline(&self, now: Instant) -> Instant {",
    "        match self.mode {",
    "            PlayoutMode::Immediate => now,",
    "            PlayoutMode::LatestWins => now + Duration::from_micros(400),",
    "            PlayoutMode::Adaptive => self.smoothed_interval(now),",
    "        }",
    "    }",
    "}",
  ];
  ctx.font = "13px ui-monospace, SFMono-Regular, Menlo, monospace";
  lines.forEach((line, idx) => {
    const y = wy + 68 + idx * 25;
    ctx.fillStyle = light ? "#94a3b8" : "#4b5563";
    ctx.fillText(String(idx + 1).padStart(2, " "), wx + 18, y);
    ctx.fillStyle = line.includes("pub ") || line.includes("impl ") || line.includes("match ")
      ? (light ? "#2563eb" : "#60a5fa")
      : line.includes("\"")
        ? (light ? "#15803d" : "#86efac")
        : (light ? "#1e293b" : "#d1d5db");
    ctx.fillText(line, wx + 54, y);
  });

  // Secondary floating terminal window on the right
  const tx = 796;
  const ty = 136;
  const tw = 420;
  const th = 310;
  ctx.fillStyle = light ? "#0f172a" : "#0e1118";
  ctx.beginPath();
  ctx.roundRect(tx, ty, tw, th, 10);
  ctx.fill();
  ctx.strokeStyle = "rgba(255,255,255,0.12)";
  ctx.stroke();
  ctx.fillStyle = "#94a3b8";
  ctx.font = "500 11px ui-monospace, Menlo, monospace";
  ctx.fillText("zsh — cargo test -p ferryx-rd-host", tx + 16, ty + 24);
  const termLines = [
    "$ cargo test --lib direct_path",
    "running 14 tests",
    "test direct_path::quic_handshake_ok ... ok",
    "test direct_path::fallback_to_relay ... ok",
    "test abr::converges_at_60fps ... ok",
    "test result: ok. 14 passed; 0 failed",
  ];
  termLines.forEach((l, i) => {
    ctx.fillStyle = l.includes("ok") ? "#86efac" : "#e2e8f0";
    ctx.fillText(l, tx + 16, ty + 58 + i * 24);
  });

  // Bottom dock pill
  ctx.fillStyle = light ? "rgba(255,255,255,0.78)" : "rgba(30,36,48,0.78)";
  ctx.beginPath();
  ctx.roundRect(w / 2 - 190, h - 54, 380, 42, 14);
  ctx.fill();

  const dataUrl = canvas.toDataURL("image/jpeg", 0.88);
  const comma = dataUrl.indexOf(",");
  if (comma < 0) return new Uint8Array();
  const bin = atob(dataUrl.slice(comma + 1));
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) out[i] = bin.charCodeAt(i);
  return out;
}

function buildMockClipboardPngSync(): Uint8Array {
  const canvas = document.createElement("canvas");
  canvas.width = 240;
  canvas.height = 120;
  const ctx = canvas.getContext("2d");
  if (ctx) {
    ctx.fillStyle = "#1e2433";
    ctx.fillRect(0, 0, 240, 120);
    ctx.fillStyle = "#60a5fa";
    ctx.fillRect(16, 18, 96, 12);
    ctx.fillStyle = "#86efac";
    ctx.fillRect(16, 42, 168, 10);
    ctx.fillStyle = "#94a3b8";
    ctx.fillRect(16, 64, 132, 10);
    ctx.fillStyle = "#334155";
    ctx.fillRect(16, 86, 208, 16);
  }
  const dataUrl = canvas.toDataURL("image/png");
  const comma = dataUrl.indexOf(",");
  if (comma < 0) return new Uint8Array();
  const bin = atob(dataUrl.slice(comma + 1));
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) out[i] = bin.charCodeAt(i);
  return out;
}

const PREBUILT_DESKTOP_JPEG = isLiveSessionView ? buildMockDesktopJpegSync(theme === "light") : new Uint8Array();
const PREBUILT_CLIPBOARD_PNG = view === "session-menu-clipboard" ? buildMockClipboardPngSync() : new Uint8Array();

function buildMeta(degraded: boolean): RdSessionMeta {
  return {
    route: degraded ? "relay" : "direct",
    hostName: degraded ? "Omarchy Linux" : "Studio Mac",
    hostOs: degraded ? "linux" : "windows",
    displays: [
      { index: 0, name: "Studio Display", width: 2560, height: 1440, primary: true },
      { index: 1, name: "Side Monitor", width: 1920, height: 1080, primary: false },
    ],
    activeDisplay: 0,
    supportsStreamOptions: true,
    width: 2560,
    height: 1440,
    codec: "h264",
    targetFps: 60,
    scalePermille: 1000,
    jpegQuality: 85,
    maxPresentFps: 60,
    fps: degraded ? 38 : 60,
    rttMs: degraded ? 74 : 8,
    packetLossRatio: degraded ? 0.024 : 0,
    clipboardAllowed: true,
    inputAllowed: true,
    inputUnavailable: false,
    audioAvailable: true,
    audioMuted: false,
    displayModes: [
      {
        displayIndex: 0,
        customAllowed: true,
        changed: true,
        current: { width: 2560, height: 1440, logicalWidth: 2560, logicalHeight: 1440, refreshMillihertz: 60000 },
        modes: [
          { width: 3840, height: 2160, logicalWidth: 1920, logicalHeight: 1080, refreshMillihertz: 60000 },
          { width: 2560, height: 1440, logicalWidth: 2560, logicalHeight: 1440, refreshMillihertz: 60000 },
          { width: 1920, height: 1080, logicalWidth: 1920, logicalHeight: 1080, refreshMillihertz: 60000 },
          { width: 1440, height: 900, logicalWidth: 1440, logicalHeight: 900, refreshMillihertz: 60000 },
        ],
      },
    ],
    displayModeError: null,
  };
}

function buildViewOnlyMeta(): RdSessionMeta {
  return {
    route: "direct",
    hostName: "Studio Mac",
    hostOs: "macos",
    displays: [],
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
    rttMs: 8,
    packetLossRatio: 0,
    clipboardAllowed: true,
    inputAllowed: false,
    inputUnavailable: true,
    audioAvailable: true,
    audioMuted: false,
    displayModes: [],
    displayModeError: null,
  };
}

let mockHostState: RdHostState =
  view === "host-standalone-stopped"
    ? {
        running: false,
        enabled: false,
        allowInput: true,
        allowClipboard: true,
        allowMicrophone: false,
        mic: {
          sink: "notInstalled",
          activeGuests: [],
          installedVersion: null,
          bundledVersion: 1,
          installable: true,
          notice: null,
          daemonOutdated: false,
        },
        sessions: [],
        pending: [],
        error: "Screen Recording permission is required in System Settings > Privacy & Security.",
      }
    : {
        running: true,
        enabled: true,
        allowInput: true,
        allowClipboard: true,
        allowMicrophone: true,
        mic: {
          sink: "ready",
          activeGuests: [],
          installedVersion: 1,
          bundledVersion: 1,
          installable: true,
          notice: null,
          daemonOutdated: false,
        },
        sessions: [{ sessionId: "sess-1", clientName: "MacBook Air (Travel)" }],
        pending: [{ requestId: "req-1", clientName: "iPad Pro · Studio" }],
        error: null,
      };

const activeChannels = new Map<string, { onmessage?: (payload: unknown) => void }>();

mockWindows("main");
(window as unknown as { isTauri?: boolean }).isTauri = true;
mockIPC(
  (command, rawArgs) => {
    const args = (rawArgs ?? {}) as Record<string, unknown>;
    if (command === "cmd_rd_supported" || command === "cmd_rd_is_supported") return true;
    if (command === "cmd_rd_host_state") {
      return mockHostState;
    }
    if (command === "cmd_rd_host_set") {
      mockHostState = {
        ...mockHostState,
        enabled: typeof args.enabled === "boolean" ? args.enabled : mockHostState.enabled,
        running: typeof args.enabled === "boolean" ? args.enabled : mockHostState.running,
        allowInput: typeof args.allowInput === "boolean" ? args.allowInput : mockHostState.allowInput,
        allowClipboard: typeof args.allowClipboard === "boolean" ? args.allowClipboard : mockHostState.allowClipboard,
        allowMicrophone: typeof args.allowMicrophone === "boolean" ? args.allowMicrophone : mockHostState.allowMicrophone,
      };
      return mockHostState;
    }
    if (command === "cmd_rd_host_mic_driver") {
      const installed = args.action !== "uninstall";
      mockHostState = {
        ...mockHostState,
        mic: {
          sink: installed ? "ready" : "notInstalled",
          activeGuests: [],
          installedVersion: installed ? 1 : null,
          bundledVersion: 1,
          installable: true,
          notice: null,
          daemonOutdated: false,
        },
      };
      return mockHostState;
    }
    if (command === "cmd_rd_host_respond") {
      const requestId = typeof args.requestId === "string" ? args.requestId : null;
      if (requestId) {
        mockHostState = {
          ...mockHostState,
          pending: mockHostState.pending.filter((entry) => entry.requestId !== requestId),
        };
      }
      return null;
    }
    if (command === "cmd_remote_devices") {
      return [
        { id: "dev-1", name: "MacBook Pro (Work)" },
        { id: "dev-2", name: "Omarchy Desktop" },
      ];
    }
    if (command === "cmd_ssh_list_hosts") {
      if (view === "library-empty") return [];
      return [
        {
          id: "dev-ssh-box",
          label: "Dev SSH Box",
          hostname: "100.80.12.5",
          username: "indo",
          source: "config",
          authMethod: "agent",
        },
        ...(view === "sidebar-states"
          ? [
              {
                id: "studio-root",
                label: "root@studio-mac",
                hostname: "100.65.239.35",
                username: "root",
                source: "config",
                authMethod: "agent",
              },
            ]
          : []),
      ];
    }
    if (command === "cmd_rd_display_refresh") {
      return { refreshHz: 120, millihertz: 120000, monitorName: "Liquid Retina XDR", source: "macos" };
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
    if (command === "cmd_rd_set_mic" || command === "cmd_rd_set_mic_device" || command === "cmd_rd_set_audio_device") {
      return null;
    }
    if (command === "cmd_rd_surface_attach") {
      if (viewOnly) {
        drawNativeSurface((args as { bounds: Parameters<typeof drawNativeSurface>[0] }).bounds);
        return { backend: "wgpu", reason: null };
      }
      return { backend: "canvas2d", reason: "QA canvas presentation" };
    }
    if (viewOnly && command === "cmd_rd_surface_update_bounds") {
      const { bounds, visible } = args as { bounds: Parameters<typeof drawNativeSurface>[0]; visible: boolean };
      if (visible) drawNativeSurface(bounds);
      return null;
    }
    if (command === "cmd_rd_set_options" || command === "cmd_rd_set_audio" || command === "cmd_rd_set_input_capture") {
      if (view === "session-degraded-hud" && command === "cmd_rd_set_options" && (args.options as Record<string, unknown>)?.playoutMode === "latest_wins") {
        return Promise.reject({ code: "RD_CONNECT_FAILED", message: "Host rejected playout update." });
      }
      return null;
    }
    if (command === "cmd_rd_set_stream_options") {
      return viewOnly ? buildViewOnlyMeta() : buildMeta(view === "session-degraded-hud");
    }
    if (command === "cmd_rd_upload_file") {
      return { remotePath: "/tmp/ferryx-paste/release-notes.md", byteLength: 48_320 };
    }
    if (command === "cmd_rd_download_file") {
      return { localPath: "/Users/indo/Downloads/build-report.json", remotePath: String(args.remotePath ?? "~/build-report.json"), byteLength: 142_800 };
    }
    if (command === "cmd_rd_stats") {
      const degraded = view === "session-degraded-hud";
      const stats: RdSessionStats = {
        rdSessionId: String(args.rdSessionId ?? "rd-qa-1"),
        presentBackend: "wgpu",
        hwAccel: degraded ? "VAAPI" : "VideoToolbox",
        codec: "H.264",
        transportMode: degraded ? "ws_relay" : "quic_datagram",
        playoutMode: degraded ? "adaptive" : "immediate",
        frameWidth: 2560,
        frameHeight: 1440,
        scalePermille: degraded ? 750 : 1000,
        targetFps: 60,
        presentFps: degraded ? 38.4 : 59.8,
        abrTargetBitrate: degraded ? 4_200_000 : 18_400_000,
        udpReceiveBps: degraded ? 3_900_000 : 18_100_000,
        packetLossRatio: degraded ? 0.024 : 0,
        droppedFrames: degraded ? 14 : 0,
        audioActive: true,
        audioUnderruns: degraded ? 3 : 0,
        audioDrops: degraded ? 1 : 0,
        decodeUs: { frames: 600, p50Us: degraded ? 4800 : 1400, p95Us: degraded ? 8200 : 2100, p99Us: degraded ? 11400 : 2900, maxUs: 12000 },
        presentUs: { frames: 600, p50Us: 400, p95Us: 700, p99Us: 1100, maxUs: 1400 },
        totalClientUs: { frames: 600, p50Us: 2100, p95Us: 3200, p99Us: 4400, maxUs: 5100 },
        hostEncodeUs: { frames: 600, p50Us: 2600, p95Us: 4100, p99Us: 5500, maxUs: 6200 },
        networkUs: { frames: 600, p50Us: degraded ? 34200 : 4200, p95Us: degraded ? 58400 : 5800, p99Us: degraded ? 76100 : 7100, maxUs: 82000 },
        captureToPresentUs: { frames: 600, p50Us: degraded ? 44800 : 9800, p95Us: degraded ? 71200 : 12400, p99Us: degraded ? 92100 : 14900, maxUs: 96000 },
        inputToDrawSubmitUs: null,
        audioVideoSourceOffsetUs: null,
      };
      return stats;
    }
    if (command === "cmd_rd_connect") {
      const hostId = String(args.hostId ?? "studio-mac");
      const rdSessionId = hostId === "studio-mac" ? "rd-qa-1" : `rd-qa-${hostId}`;
      if (view === "session-error" || (view === "sidebar-states" && hostId === "omarchy-work")) {
        return Promise.reject({ code: "RD_HOST_OFFLINE", message: "The remote machine is offline or unreachable." });
      }
      const channel = args.frames as { onmessage?: (payload: unknown) => void } | undefined;
      if (channel) activeChannels.set(hostId, channel);
      const degraded = view === "session-degraded-hud";
      if (micState) {
        const sessionMicState = { ...micState, rdSessionId };
        // Like the backend: the microphone state repeats for the active session.
        window.setInterval(() => void emit(RD_MIC_STATE_EVENT, sessionMicState), 200);
      }
      if (viewOnly) {
        const pushViewOnly = () => {
          channel?.onmessage?.(encodeJsonFrame(RD_FRAME_KIND_STATUS, { state: "connected", reason: null }));
          channel?.onmessage?.(encodeJsonFrame(RD_FRAME_KIND_META, buildViewOnlyMeta()));
        };
        window.setTimeout(pushViewOnly, 50);
        window.setTimeout(pushViewOnly, 240);
      } else if (view !== "session-connecting") {
        const pushFrames = () => {
          channel?.onmessage?.(encodeJsonFrame(RD_FRAME_KIND_STATUS, { state: "connected", reason: null }));
          channel?.onmessage?.(encodeJsonFrame(RD_FRAME_KIND_META, buildMeta(degraded)));
          if (isLiveSessionView) {
            channel?.onmessage?.(encodeNativePresentedFrame(1280, 720));
            if (PREBUILT_DESKTOP_JPEG.length > 0) {
              channel?.onmessage?.(encodeVideoFrame(1280, 720, 1, PREBUILT_DESKTOP_JPEG));
            }
          }
          if (view === "session-menu-clipboard") {
            channel?.onmessage?.(
              encodeJsonFrame(RD_FRAME_KIND_CLIPBOARD, {
                text: "cargo test --manifest-path crates/ferryx-rd/Cargo.toml --lib",
              }),
            );
            if (PREBUILT_CLIPBOARD_PNG.length > 0) {
              const buf = new Uint8Array(1 + PREBUILT_CLIPBOARD_PNG.length);
              buf[0] = RD_FRAME_KIND_CLIPBOARD_IMAGE;
              buf.set(PREBUILT_CLIPBOARD_PNG, 1);
              channel?.onmessage?.(buf);
            }
          }
        };
        window.setTimeout(pushFrames, 40);
        // Re-deliver once after pane mount subscription settles so video frame never races React StrictMode mount.
        window.setTimeout(pushFrames, 240);
      }
      return { rdSessionId, supportsStreamOptions: true };
    }
    return null;
  },
  { shouldMockEvents: true },
);

const DEFAULT_HOSTS: HostEndpoint[] = [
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
  {
    hostId: "lab-revoked",
    machineId: "lab-revoked",
    name: "Lab Render Node",
    displayName: "Lab Render Node",
    address: "100.91.14.8",
    transport: "tailscale",
    authStatus: "revoked",
    online: true,
    grantScope: "machine",
    generation: "1",
    latencyMs: 14,
  },
];

remoteHostStore.setHosts(view === "library-empty" ? [] : DEFAULT_HOSTS);

if (view === "library") {
  void remoteDesktopStore.connect("studio-mac", "Studio Mac");
} else if (view === "sidebar-states") {
  void remoteDesktopStore.connect("studio-mac", "Studio Mac");
  void remoteDesktopStore.connect("omarchy-work", "Omarchy Linux");
} else if (view.startsWith("session-")) {
  void remoteDesktopStore.connect("studio-mac", "Studio Mac");
}

function StandaloneHostHarness() {
  return (
    <div className="min-h-screen w-screen bg-background p-8 text-foreground">
      <div className="mx-auto max-w-2xl space-y-6">
        <header className="space-y-1">
          <h1 className="text-[24px] font-semibold leading-tight tracking-[-0.02em] text-foreground">Settings · Remote Desktop Host</h1>
          <p className="text-[12.5px] text-muted-foreground">
            Standalone host sharing controls rendered inside Settings &gt; Remote.
          </p>
        </header>
        <RemoteDesktopHostSection />
      </div>
    </div>
  );
}

function ConsentHarness() {
  useEffect(() => {
    const t = window.setTimeout(() => {
      void emit(RD_HOST_CONSENT_EVENT, {
        requestId: "consent-qa-1",
        clientName: "MacBook Pro (Work) · 100.65.239.35",
      });
    }, 60);
    return () => window.clearTimeout(t);
  }, []);

  return (
    <div className="flex h-screen w-screen overflow-hidden bg-background text-foreground">
      <div className="hidden w-12 shrink-0 border-r border-border bg-sidebar md:block" />
      <div className="hidden h-full md:flex">
        <RemoteDesktopActivitySidebar activeHostId={null} onSelectHost={() => undefined} onOpenBesideTerminal={() => undefined} />
      </div>
      <GlobalRemoteDesktopCanvas active activeHostId={null} onSelectHost={() => undefined} onOpenBesideTerminal={() => undefined} />
      <RemoteDesktopConsentDialog />
    </div>
  );
}

function WorkspaceHarness() {
  const [activeHostId, setActiveHostId] = useState<string | null>(
    view.startsWith("session-") ? "studio-mac" : null,
  );

  useEffect(() => {
    const timer = window.setTimeout(() => {
      if (view === "library-filtered-empty") {
        const input = document.querySelector<HTMLInputElement>('input[aria-label="Search computers"]');
        if (input) {
          const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
          setter?.call(input, "nonexistent-workstation");
          input.dispatchEvent(new Event("input", { bubbles: true }));
        }
      } else if (view === "sidebar-states") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-offline-toggle"]')?.click();
        document.querySelector<HTMLButtonElement>('[data-testid="rd-host-sharing-toggle"]')?.click();
      } else if (view === "modal-wake") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-wake-library-maho-win"]')?.click();
      } else if (view === "session-live") {
        // Keep the floating dock expanded for live-session inspection (minimized state is covered by session-minimized).
        document
          .querySelector<HTMLElement>('[data-testid="remote-desktop-session-controls"]')
          ?.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
      } else if (view === "session-details") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-session-details-toggle"]')?.click();
      } else if (view === "session-minimized") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-controls-minimize"]')?.click();
      } else if (view === "session-menu-display") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-display-trigger"]')?.click();
      } else if (view === "session-menu-keys") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-keys-trigger"]')?.click();
      } else if (view === "session-menu-quality") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-quality-trigger"]')?.click();
      } else if (view === "session-menu-clipboard") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-clipboard-trigger"]')?.click();
      } else if (view === "session-menu-files") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-files-trigger"]')?.click();
        window.setTimeout(() => {
          const dlInput = document.querySelector<HTMLInputElement>('[data-testid="rd-files-download-input"]');
          if (dlInput) {
            const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
            setter?.call(dlInput, "~/Downloads/build-report.json");
            dlInput.dispatchEvent(new Event("input", { bubbles: true }));
            window.setTimeout(() => {
              document.querySelector<HTMLButtonElement>('[data-testid="rd-files-download-btn"]')?.click();
            }, 60);
          }
        }, 80);
      } else if (view === "session-degraded-hud") {
        document.querySelector<HTMLButtonElement>('[data-testid="rd-session-details-toggle"]')?.click();
        window.setTimeout(() => {
          const compTab = document.querySelector<HTMLButtonElement>('[role="tablist"][aria-label="Playout preset"] [role="tab"]:nth-child(2)');
          compTab?.click();
        }, 120);
      }
    }, 140);
    return () => window.clearTimeout(timer);
  }, []);

  return (
    <div className="flex h-screen w-screen overflow-hidden bg-background text-foreground">
      <div className="hidden w-12 shrink-0 border-r border-border bg-sidebar md:block" data-testid="harness-activity-rail" />
      <div className="hidden h-full md:flex">
        <RemoteDesktopActivitySidebar
          activeHostId={activeHostId}
          onSelectHost={(id) => setActiveHostId(id ?? null)}
          onOpenBesideTerminal={() => undefined}
        />
      </div>
      <GlobalRemoteDesktopCanvas
        active
        activeHostId={activeHostId}
        onSelectHost={(id) => setActiveHostId(id ?? null)}
        onOpenBesideTerminal={() => undefined}
      />
    </div>
  );
}

const el = document.getElementById("root");
if (el) {
  ReactDOM.createRoot(el).render(
    <React.StrictMode>
      {view === "host-standalone" || view === "host-standalone-stopped" ? (
        <StandaloneHostHarness />
      ) : view === "host-consent" ? (
        <ConsentHarness />
      ) : (
        <WorkspaceHarness />
      )}
    </React.StrictMode>,
  );
}
