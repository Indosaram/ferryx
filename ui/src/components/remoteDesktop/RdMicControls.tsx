import { useCallback, useEffect, useId, useState } from "react";
import { ChevronDown, Mic, MicOff, TriangleAlert } from "lucide-react";

import { cn } from "../../lib/cn";
import {
  rdListMicDevices,
  rdSetMic,
  rdSetMicDevice,
  useRdMicState,
  type RdAudioDeviceInfo,
  type RdMicReason,
  type RdMicState,
} from "../../lib/remoteDesktop";
import { getHostPlatform } from "../../lib/platform";
import { RD_MIC_DEVICE_STORAGE_KEY } from "../../lib/storageKeys";
import { openPermissionsSystemSettings } from "../../lib/tauri";

const REASON_TEXT: Record<RdMicReason, string> = {
  peer_unsupported: "The remote computer cannot receive a microphone yet. It may be reconnecting or running an older Ferryx.",
  not_granted: "The host has not allowed the microphone. Turn on Allow microphone in its remote desktop settings.",
  not_installed: "Ferryx Microphone is not installed on the host. Install it from the host's remote desktop settings.",
  needs_update: "Ferryx Microphone on the host is out of date. Update it from the host's remote desktop settings.",
  host_unsupported: "The host cannot provide a virtual microphone, or its virtual microphone failed.",
  permission_denied: "Ferryx may not use this computer's microphone. Allow it in your system privacy settings.",
  device_error: "The microphone could not be opened. Check that it is connected, or choose another input.",
  other_pane_active: "Another remote desktop pane is using the microphone. Turn it on here to take over.",
};

/** Windows keeps refusing a running program after the user allows it. */
function windowsPermissionDeniedText(): string {
  return "Ferryx may not use this computer's microphone. Allow it in your system privacy settings, then restart Ferryx.";
}

/** Reasons only the host can clear: the switch does nothing while one of them holds. */
const BLOCKING: readonly RdMicReason[] = ["peer_unsupported", "not_granted", "not_installed", "needs_update", "host_unsupported"];

function notReachingText(): string {
  return "Microphone is on, but the host has not confirmed any audio yet";
}

function notReadyText(): string {
  return "The microphone is not ready yet.";
}
/** Quietest input the level ring still shows. */
const LEVEL_FLOOR_DB = -60;

function readMicDevice(): string {
  try {
    return window.localStorage.getItem(RD_MIC_DEVICE_STORAGE_KEY) ?? "";
  } catch {
    return "";
  }
}

function writeMicDevice(name: string): void {
  try {
    if (name) window.localStorage.setItem(RD_MIC_DEVICE_STORAGE_KEY, name);
    else window.localStorage.removeItem(RD_MIC_DEVICE_STORAGE_KEY);
  } catch {
    // Disabled storage: the choice still applies to this session.
  }
}

/** A switched-on microphone that fails stays on while the backend retries it. */
function reasonText(state: RdMicState, reason: RdMicReason): string {
  const text = reason === "permission_denied" && getHostPlatform() === "windows" ? windowsPermissionDeniedText() : REASON_TEXT[reason];
  return state.enabled
    ? `Microphone is on but not working. ${text} Select the microphone button to turn it off.`
    : text;
}

function describe(state: RdMicState | null): string {
  if (!state) return notReadyText();
  if (state.reason) return reasonText(state, state.reason);
  if (!state.enabled) return "Turn on microphone";
  if (!state.reachingHost) return notReachingText();
  return state.latencyMs === null
    ? "Microphone is live"
    : `Microphone is live, ${Math.round(state.latencyMs)} ms`;
}

type RdMicButtonProps = {
  rdSessionId: string | null;
  connected: boolean;
  className: string;
  onError: (error: unknown) => void;
  /** Runs after a click, for toolbars that hand the keyboard back to the stream. */
  afterClick?: () => void;
};

/**
 * The microphone switch. It stays focusable while blocked (`aria-disabled`), so the reason is
 * readable from the keyboard, and keeps one size in every state.
 */
export function RdMicButton({ rdSessionId, connected, className, onError, afterClick }: RdMicButtonProps) {
  const state = useRdMicState(rdSessionId);
  const descriptionId = useId();
  const blocked = !connected || !state || (state.reason !== null && BLOCKING.includes(state.reason));
  // An ended session sends no further state, so its last "on" must not outlive the connection.
  const enabled = connected && (state?.enabled ?? false);
  const failing = !blocked && enabled && state?.reason != null;
  const on = !blocked && enabled && !failing;
  // Live is what the host confirms, not what this side sends.
  const live = on && (state?.reachingHost ?? false);
  const level = live && state?.levelDb != null ? Math.min(1, Math.max(0, 1 - state.levelDb / LEVEL_FLOOR_DB)) : null;
  const text = connected ? describe(state) : notReadyText();
  // On, off and failing differ by glyph, so none of them relies on colour or a level reading.
  const look = blocked ? "blocked" : failing ? "failing" : enabled ? "on" : "off";
  const Icon = failing ? TriangleAlert : enabled && !blocked ? Mic : MicOff;

  return (
    <button
      type="button"
      data-testid="rd-mic-toggle"
      data-mic-live={live ? "true" : "false"}
      data-mic-look={look}
      aria-label="Microphone"
      aria-pressed={enabled}
      aria-disabled={blocked}
      aria-describedby={descriptionId}
      title={text}
      className={cn(
        "relative inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        className,
        blocked && "cursor-default opacity-45",
        on && !live && "bg-accent text-foreground",
        live && "bg-destructive/15 text-destructive hover:bg-destructive/25 hover:text-destructive",
        failing && "bg-status-warning/15 text-status-warning hover:bg-status-warning/25 hover:text-status-warning",
      )}
      onClick={() => {
        afterClick?.();
        if (blocked || !rdSessionId) return;
        void rdSetMic(rdSessionId, !enabled).catch(onError);
      }}
    >
      {level === null ? null : (
        <span
          aria-hidden="true"
          data-testid="rd-mic-level"
          data-level={level.toFixed(2)}
          className="pointer-events-none absolute inset-0.5 rounded-full border border-destructive motion-safe:transition-[transform,opacity] motion-safe:duration-75"
          style={{ transform: `scale(${0.75 + 0.35 * level})`, opacity: 0.35 + 0.65 * level }}
        />
      )}
      <Icon className="size-3.5" aria-hidden="true" />
      <span id={descriptionId} className="sr-only">
        {text}
      </span>
    </button>
  );
}

/**
 * Says next to a session's name that its microphone is on, so a hidden pane cannot listen unseen.
 * Renders nothing while it is off or blocked.
 */
export function RdMicIndicator({ rdSessionId, connected, testId }: { rdSessionId: string | null; connected: boolean; testId: string }) {
  const state = useRdMicState(rdSessionId);
  if (!connected || !state?.enabled || (state.reason !== null && BLOCKING.includes(state.reason))) return null;
  const failing = state.reason !== null;
  const live = !failing && state.reachingHost;
  const text = failing
    ? "Microphone is on but not working"
    : live
      ? "Microphone is live"
      : notReachingText();
  const Icon = failing ? TriangleAlert : Mic;
  return (
    <span
      data-testid={testId}
      data-mic-look={failing ? "failing" : "on"}
      title={text}
      className={cn("inline-flex shrink-0 items-center", failing ? "text-status-warning" : live ? "text-destructive" : "text-foreground")}
    >
      <Icon className="size-3" aria-hidden="true" />
      <span className="sr-only">{text}</span>
    </span>
  );
}

/** The reason spelled out next to the switch, with the way to the OS privacy setting. */
export function RdMicNotice({ rdSessionId, connected, onError }: { rdSessionId: string | null; connected: boolean; onError: (error: unknown) => void }) {
  const state = useRdMicState(rdSessionId);
  if (!connected || !state?.reason) return null;
  const openSettings = () => {
    void openPermissionsSystemSettings("microphone").then((result) => {
      if (!result.opened) onError(new Error(result.reason ?? "The system settings could not be opened."));
    }, onError);
  };
  return (
    <p data-testid="rd-mic-notice" data-mic-reason={state.reason} role="status" className="basis-full text-[11px] text-muted-foreground">
      {reasonText(state, state.reason)}
      {state.reason === "permission_denied" ? (
        <button
          type="button"
          className="ml-1.5 font-medium text-foreground underline underline-offset-2 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          onClick={openSettings}
        >
          Open microphone settings
        </button>
      ) : null}
    </p>
  );
}

type RdMicDeviceSelectProps = {
  rdSessionId: string | null;
  connected: boolean;
  /** True while the picker is on screen; the device list is read then. */
  open: boolean;
  className: string;
  onError: (error: unknown) => void;
};

/**
 * Input device picker. It stays mounted with the pane, so the saved device reaches each session as
 * soon as its microphone exists; choosing a device never turns the microphone on.
 */
export function RdMicDeviceSelect({ rdSessionId, connected, open, className, onError }: RdMicDeviceSelectProps) {
  const ready = useRdMicState(rdSessionId) !== null;
  const [devices, setDevices] = useState<RdAudioDeviceInfo[]>([]);
  const [selected, setSelected] = useState(readMicDevice);

  const loadDevices = useCallback(() => {
    void rdListMicDevices().then((list) => setDevices(Array.isArray(list) ? list : []), onError);
  }, [onError]);

  useEffect(() => {
    if (open) loadDevices();
  }, [open, loadDevices]);

  useEffect(() => {
    if (!rdSessionId || !ready) return;
    const saved = readMicDevice();
    setSelected(saved);
    if (saved) void rdSetMicDevice(rdSessionId, saved).catch(onError);
  }, [rdSessionId, ready, onError]);

  const missing = selected !== "" && !devices.some((device) => device.name === selected);

  return (
    <label className="flex min-w-0 flex-col gap-1 text-[11px] font-medium text-muted-foreground">
      <span>Microphone input</span>
      <span className="relative">
        <select
          aria-label="Microphone input device"
          value={selected}
          disabled={!connected || !ready}
          onFocus={loadDevices}
          onChange={(event) => {
            const name = event.target.value;
            if (!rdSessionId) return;
            void rdSetMicDevice(rdSessionId, name || null).then(() => {
              setSelected(name);
              writeMicDevice(name);
            }, onError);
          }}
          className={className}
        >
          <option value="">System default</option>
          {missing ? <option value={selected}>{`${selected} (not connected)`}</option> : null}
          {devices.map((device) => (
            <option key={device.name} value={device.name}>
              {device.isDefault ? `${device.name} (Default)` : device.name}
            </option>
          ))}
        </select>
        <ChevronDown aria-hidden="true" className="pointer-events-none absolute right-2 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
      </span>
    </label>
  );
}
