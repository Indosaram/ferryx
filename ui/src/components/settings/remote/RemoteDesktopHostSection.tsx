import { useCallback, useEffect, useRef, useState } from "react";
import { Bot, Laptop, Mic, ShieldCheck, Users } from "lucide-react";
import {
  listRemoteDevices,
  revokeRemoteDevice,
  toIpcError,
  type DeviceInfo,
} from "../../../lib/tauri";
import {
  RD_ERROR_MESSAGES,
  onRdHostConsent,
  onRdHostHandoffChanged,
  onRdHostMic,
  onRdHostStateChanged,
  rdHostKickAgent,
  rdHostMicDriver,
  rdHostResolveHandoff,
  rdHostRespond,
  rdHostSet,
  rdHostState,
  useRemoteDesktopSupported,
  type RdHandoffRecord,
  type RdHostConsentRequest,
  type RdHostMicDriverAction,
  type RdHostMicSink,
  type RdHostMicState,
  type RdHostSettings,
  type RdHostState,
} from "../../../lib/remoteDesktop";
import { cn } from "../../../lib/cn";
import { isMacHost } from "../../../lib/platform";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import { localized, tr } from "../../../mail/app/i18n/language";
import { Button } from "../../ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../../ui/dialog";
import { ErrorNote } from "../../ui/ErrorNote";
import { Switch } from "../../ui/switch";
import { MicroButton } from "../primitives";

const RD_HOST_MIC_ERROR_MESSAGES: Record<string, string> = localized({
  en: {
    RD_HOST_MIC_REVOKE_FAILED: "The microphone was not turned off.",
    MIC_INSTALL_CANCELLED: "The administrator prompt was dismissed.",
  },
  ko: {
    RD_HOST_MIC_REVOKE_FAILED: "마이크를 끄지 못했습니다.",
    MIC_INSTALL_CANCELLED: "관리자 승인 창이 취소되었습니다.",
  },
});

function rdPlainError(err: unknown, lead: string): PlainError {
  const ipc = toIpcError(err);
  const known = RD_HOST_MIC_ERROR_MESSAGES[ipc.code] ?? RD_ERROR_MESSAGES[ipc.code];
  if (known) {
    const detail = errorDetail(ipc);
    return { text: known, detail: detail && detail !== known ? detail : null };
  }
  return plainError(ipc, lead);
}

type ToggleKey = keyof RdHostSettings;

const TOGGLES: ReadonlyArray<{ key: ToggleKey; label: string; description: string }> = [
  { key: "enabled", label: "Allow remote desktop", description: "Let your paired devices view this machine's screen." },
  { key: "allowInput", label: "Allow input", description: "Viewers can control the mouse and keyboard." },
  { key: "allowClipboard", label: "Allow clipboard", description: "Share the clipboard with viewers." },
  {
    key: "allowAgentControl",
    label: "Allow agent control",
    description: "Let coding agents view and drive this desktop through Ferryx.",
  },
  {
    key: "allowMicrophone",
    label: "Allow microphone",
    description: "Viewers can talk into this machine's apps through Ferryx Microphone.",
  },
];

/**
 * A host with a driver path whose build has none: the backend sends a notice only for those, never
 * for Linux. macOS keeps its own texts. A Store install's notice points at the standalone
 * installer, which has no driver either while the sink is unsupported.
 */
const buildHasNoMic = (mic: RdHostMicState | null | undefined) =>
  mic?.sink === "unsupported" && !mic.daemonOutdated && Boolean(mic.notice) && !isMacHost();
/** Matches `MISSING_PACKAGE_NOTICE` in `remote_desktop_host_mic.rs`. */
const NO_MIC_DRIVER_NOTICE = "This Ferryx build does not include the virtual microphone driver";

const MIC_SINK_TEXT: Record<RdHostMicSink, string> = {
  ready: "Ferryx Microphone is installed.",
  notInstalled: "Ferryx Microphone is not installed.",
  needsUpdate: "Ferryx Microphone needs an update.",
  unsupported: "This machine has no virtual microphone.",
  failed: "Ferryx Microphone could not start.",
};

type MicDriverStep = { action: RdHostMicDriverAction; label: string; title: string; confirm: string };

const MIC_INSTALL: MicDriverStep = {
  action: "install",
  label: "Install",
  title: "Install Ferryx Microphone?",
  confirm: "Installing needs administrator approval and may briefly interrupt sound on this machine.",
};
const MIC_UPDATE: MicDriverStep = {
  action: "install",
  label: "Update",
  title: "Update Ferryx Microphone?",
  confirm: "Updating needs administrator approval and may briefly interrupt sound on this machine.",
};
const MIC_UNINSTALL: MicDriverStep = {
  action: "uninstall",
  label: "Uninstall",
  title: "Remove Ferryx Microphone?",
  confirm: "Removing needs administrator approval and may briefly interrupt sound on this machine.",
};

/** Which installer buttons the microphone state offers: one primary step and an optional removal. */
export function micDriverSteps(mic: RdHostMicState): { primary: MicDriverStep | null; uninstall: boolean } {
  if (!mic.installable) return { primary: null, uninstall: false };
  // The buttons follow `sink`, as the status line does. Only a failed sink leaves open whether a
  // driver is there.
  const installed =
    mic.sink === "ready" || mic.sink === "needsUpdate" || (mic.sink === "failed" && mic.installedVersion !== null);
  if (!installed) return { primary: MIC_INSTALL, uninstall: false };
  const outdated =
    mic.sink === "needsUpdate" ||
    (mic.installedVersion !== null && mic.bundledVersion !== null && mic.installedVersion < mic.bundledVersion);
  return { primary: outdated ? MIC_UPDATE : null, uninstall: true };
}

/** How long turning the microphone off waits for the host's other settings before it goes out without them. */
const MIC_OFF_READ_WAIT_MS = 1_000;

/** The host's state, or `null` when it cannot be read before the microphone has to go off. */
async function readHostBeforeMicOff(): Promise<RdHostState | null> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<null>((resolve) => {
    timer = setTimeout(() => resolve(null), MIC_OFF_READ_WAIT_MS);
  });
  try {
    return await Promise.race([rdHostState().catch(() => null), late]);
  } finally {
    clearTimeout(timer);
  }
}

export type RemoteDesktopHostSectionProps = {
  /** When embedded inside an existing panel card (e.g. Computers library), omit the redundant outer frame and heading. */
  embedded?: boolean;
  /** Omit the Trusted devices list when the surrounding surface already renders the unified Authorized Devices list. */
  hideTrustedDevices?: boolean;
};

/**
 * Settings > Remote: hosting this machine's desktop for paired devices. Hidden in builds without
 * the remote-desktop feature.
 */
export function RemoteDesktopHostSection({ embedded = false, hideTrustedDevices = false }: RemoteDesktopHostSectionProps = {}) {
  const supported = useRemoteDesktopSupported();
  return supported ? <RemoteDesktopHostSettings embedded={embedded} hideTrustedDevices={hideTrustedDevices} /> : null;
}

export function RemoteDesktopHostSettings({ embedded = false, hideTrustedDevices = false }: RemoteDesktopHostSectionProps = {}) {
  const [state, setState] = useState<RdHostState | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [busy, setBusy] = useState(false);
  const [devices, setDevices] = useState<DeviceInfo[]>([]);
  const mountedRef = useRef(true);
  // The owner turned the microphone off here and the host has reported it as on ever since.
  const micRevokedRef = useRef(false);

  const showState = useCallback((next: RdHostState) => {
    if (!next.allowMicrophone) micRevokedRef.current = false;
    if (mountedRef.current) setState(next);
  }, []);

  const refresh = useCallback(() => {
    rdHostState().then(
      (next) => {
        if (!mountedRef.current) return;
        showState(next);
        setError(null);
      },
      (err: unknown) => {
        if (mountedRef.current) {
          setError(rdPlainError(err, tr("Couldn't load remote desktop settings.", "원격 데스크톱 설정을 불러오지 못했습니다.")));
        }
      },
    );
    if (!hideTrustedDevices) {
      listRemoteDevices().then(
        (list) => {
          if (mountedRef.current) setDevices(Array.isArray(list) ? list : []);
        },
        () => undefined,
      );
    }
  }, [hideTrustedDevices, showState]);

  useEffect(() => {
    mountedRef.current = true;
    refresh();
    let unlisten: (() => void) | null = null;
    let disposed = false;
    // A consent prompt changes `pending`; refresh so the list stays current.
    void onRdHostConsent(() => refresh()).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    });
    // A guest starting or stopping to talk changes the microphone line.
    let unlistenMic: (() => void) | null = null;
    void onRdHostMic(() => refresh()).then((dispose) => {
      if (disposed) dispose();
      else unlistenMic = dispose;
    });
    let unlistenState: (() => void) | null = null;
    void onRdHostStateChanged(() => refresh()).then((dispose) => {
      if (disposed) dispose();
      else unlistenState = dispose;
    });
    let unlistenHandoff: (() => void) | null = null;
    void onRdHostHandoffChanged(() => refresh()).then((dispose) => {
      if (disposed) dispose();
      else unlistenHandoff = dispose;
    });
    return () => {
      mountedRef.current = false;
      disposed = true;
      unlisten?.();
      unlistenMic?.();
      unlistenState?.();
      unlistenHandoff?.();
    };
  }, [refresh]);

  const handleToggle = async (key: ToggleKey, value: boolean) => {
    if (!state) return;
    setBusy(true);
    try {
      // The change goes out with every other setting, and another copy of this card or another
      // window may have changed those since this one read them.
      const read = key === "allowMicrophone" && !value ? await readHostBeforeMicOff() : await rdHostState();
      if (read) showState(read);
      const current = read ?? state;
      if (key === "allowMicrophone") micRevokedRef.current = !value;
      const next = await rdHostSet({
        enabled: current.enabled,
        allowInput: current.allowInput,
        allowClipboard: current.allowClipboard,
        allowMicrophone: !micRevokedRef.current && (current.allowMicrophone ?? false),
        ...(current.allowAgentControl !== undefined
          ? { allowAgentControl: current.allowAgentControl }
          : {}),
        [key]: value,
      });
      showState(next);
      if (mountedRef.current) setError(null);
    } catch (err) {
      if (!mountedRef.current) return;
      setError(rdPlainError(err, tr("Couldn't update remote desktop settings.", "원격 데스크톱 설정을 업데이트하지 못했습니다.")));
      // The host can save a change and still fail to apply it.
      try {
        showState(await rdHostState());
      } catch {
        // The failed change is already on screen.
      }
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const handleKickAgent = () => {
    setBusy(true);
    rdHostKickAgent()
      .then((next) => {
        showState(next);
        if (mountedRef.current) setError(null);
      }, (err: unknown) => {
        if (mountedRef.current) {
          setError(rdPlainError(err, tr("Couldn't stop agent control.", "에이전트 제어를 중지하지 못했습니다.")));
        }
      })
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const handleResolveHandoff = (requestId: string, outcome: "completed" | "cancelled") => {
    setBusy(true);
    rdHostResolveHandoff(requestId, outcome)
      .then((next) => {
        showState(next);
        if (mountedRef.current) setError(null);
      }, (err: unknown) => {
        if (mountedRef.current) {
          setError(rdPlainError(err, tr("Couldn't update agent handoff.", "에이전트 전환 상태를 업데이트하지 못했습니다.")));
        }
      })
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const handleRespondPending = (requestId: string, approve: boolean) => {
    setBusy(true);
    rdHostRespond(requestId, approve)
      .then(() => refresh(), (err: unknown) => {
        if (mountedRef.current) {
          setError(rdPlainError(err, tr("Couldn't answer the screen-sharing request.", "화면 공유 요청에 응답하지 못했습니다.")));
        }
      })
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const handleRevokeDevice = (deviceId: string) => {
    setBusy(true);
    revokeRemoteDevice(deviceId)
      .then(() => refresh(), (err: unknown) => {
        if (mountedRef.current) {
          setError(rdPlainError(err, tr("Couldn't revoke that trusted device.", "신뢰하는 기기의 권한을 해제하지 못했습니다.")));
        }
      })
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const hostError: PlainError | null =
    error ??
    (state?.error
      ? {
          text: tr("Remote desktop hosting hit an error.", "원격 데스크톱 호스팅에 오류가 발생했습니다."),
          detail: state.error,
        }
      : null);
  const isRunning = Boolean(state?.running);
  const showDependentControls = Boolean(state?.enabled || state?.allowMicrophone);
  const visibleToggles = showDependentControls ? TOGGLES : TOGGLES.filter((item) => item.key === "enabled");

  const statusPill = state ? (
    <span
      className={cn(
        "inline-flex shrink-0 items-center gap-1.5 rounded-full border px-2 py-0.5 text-[12px] font-medium",
        isRunning
          ? "border-status-success-border/40 bg-status-success-container text-status-success-on"
          : "border-status-idle-border/40 bg-status-idle-container text-status-idle-on",
      )}
    >
      <span
        aria-hidden="true"
        className={cn("size-1.5 rounded-full", isRunning ? "bg-status-success" : "bg-status-idle")}
      />
      {isRunning ? "Active" : "Off"}
    </span>
  ) : null;

  const cardBody = (
    <div
      className={cn(
        embedded
          ? "divide-y divide-border/50"
          : "overflow-hidden rounded-[10px] border border-border bg-panel divide-y divide-border/50",
      )}
    >
      {embedded ? (
        <div className="flex items-center justify-between gap-3 pb-3.5">
          <p className="text-[13px] text-muted-foreground">
            {state ? (isRunning ? "Hosting is running." : "Hosting is stopped.") : "Loading…"}
          </p>
          {statusPill}
        </div>
      ) : null}

      {hostError ? (
        <div className={cn(embedded ? "py-3" : "px-4 py-3")}>
          <ErrorNote
            error={hostError}
            className="rounded-lg border border-destructive/25 bg-destructive/10 px-3 py-2 text-[13px] leading-snug"
          />
        </div>
      ) : null}

      <div className={cn("divide-y divide-border/50", !embedded && "px-4")}>
        {visibleToggles.map(({ key, label, description }) => {
          const id = `remote-desktop-host-${key}`;
          const dependent = key !== "enabled";
          // The grant needs a background service that knows it; an older one would drop it. A host
          // without a virtual microphone takes no new grant, but a saved one can still be revoked.
          const unavailable =
            key === "allowMicrophone" &&
            (!state?.mic || state.mic.daemonOutdated || (state.mic.sink === "unsupported" && !state.allowMicrophone));
          const disabled = !state || busy || (dependent && !state.enabled) || unavailable;
          return (
            <div key={key} className="flex items-center justify-between gap-4 py-3">
              <div className={cn("min-w-0", state && ((dependent && !state.enabled) || unavailable) && "opacity-60")}>
                <label
                  htmlFor={id}
                  className={cn(
                    "block text-[13px] font-medium leading-[18px] text-foreground",
                    !disabled && "cursor-pointer",
                  )}
                >
                  {label}
                </label>
                {key === "allowMicrophone" && buildHasNoMic(state?.mic) ? null : (
                  <p className="mt-0.5 text-pretty text-[12px] leading-snug text-muted-foreground">{description}</p>
                )}
              </div>
              <Switch
                id={id}
                aria-label={label}
                checked={
                  state
                    ? key === "allowAgentControl"
                      ? (state.allowAgentControl ?? true)
                      : (state[key] ?? false)
                    : false
                }
                disabled={disabled}
                onCheckedChange={(value) => void handleToggle(key, value)}
              />
            </div>
          );
        })}
      </div>

      {state?.agentLease ? (
        <div
          className={cn("flex items-center justify-between gap-3 py-3", !embedded && "px-4")}
          data-testid="rd-host-agent-lease"
        >
          <div className="flex min-w-0 items-center gap-2">
            <Bot aria-hidden="true" className="size-4 shrink-0 text-status-warning" />
            <div className="min-w-0">
              <p className="truncate text-[13px] font-medium text-foreground">
                Agent controlling desktop: {state.agentLease.label || state.agentLease.controllerId}
              </p>
              <p className="text-[12px] text-muted-foreground">
                {tr("An agent currently controls this desktop.", "현재 에이전트가 이 데스크톱을 제어하고 있습니다.")}
              </p>
            </div>
          </div>
          <MicroButton
            type="button"
            variant="outline"
            className="h-9 shrink-0 border-destructive/40 bg-destructive/10 px-3 text-[13px] text-destructive shadow-none transition-colors hover:bg-destructive/20 md:h-7 md:px-2.5"
            disabled={busy}
            onClick={handleKickAgent}
          >
            Stop agent
          </MicroButton>
        </div>
      ) : null}

      {state?.agentHandoff?.status === "pending" ? (
        <div
          className={cn("space-y-2.5 py-3.5", !embedded && "px-4")}
          data-testid="rd-host-agent-handoff"
        >
          <div className="space-y-2 rounded-lg border border-status-warning-border/40 bg-status-warning-container/45 px-3 py-2.5">
            <div className="flex items-center gap-1.5 text-[13px] font-semibold text-status-warning">
              <ShieldCheck aria-hidden="true" className="size-3.5 shrink-0" />
              <span>Agent requested your help</span>
            </div>
            <p className="text-pretty text-[13px] leading-snug text-foreground">
              {state.agentHandoff.reason || "Complete the step on screen, then return control to the agent."}
            </p>
            <div className="flex flex-wrap items-center gap-2 pt-0.5">
              <MicroButton
                type="button"
                variant="default"
                className="h-9 px-3 text-[13px] md:h-7 md:px-2.5"
                disabled={busy}
                onClick={() => handleResolveHandoff(state.agentHandoff!.requestId, "completed")}
              >
                Done (return control)
              </MicroButton>
              <MicroButton
                type="button"
                variant="outline"
                className="h-9 border-border/80 bg-panel px-3 text-[13px] text-foreground/85 shadow-none transition-colors hover:border-destructive/30 hover:bg-destructive/10 hover:text-destructive md:h-7 md:px-2.5"
                disabled={busy}
                onClick={() => handleResolveHandoff(state.agentHandoff!.requestId, "cancelled")}
              >
                Cancel
              </MicroButton>
            </div>
          </div>
        </div>
      ) : null}

      {showDependentControls && state?.mic ? (
        <RemoteDesktopHostMicrophone
          mic={state.mic}
          granted={state.allowMicrophone ?? false}
          embedded={embedded}
          disabled={busy}
          onState={showState}
          onSettled={refresh}
        />
      ) : null}

      {state && state.pending.length > 0 ? (
        <div className={cn("space-y-2.5 py-3.5", !embedded && "px-4")} data-testid="rd-host-pending-requests">
          <div className="flex items-center justify-between gap-2">
            <h3 className="flex items-center gap-1.5 text-[13px] font-semibold text-status-warning">
              <ShieldCheck aria-hidden="true" className="size-3.5 shrink-0" />
              <span>Pending guest requests</span>
            </h3>
            <span className="inline-flex min-w-[20px] items-center justify-center rounded-full border border-status-warning-border/30 bg-status-warning-container px-1.5 py-0.5 tabular-nums text-[12px] font-medium leading-none text-status-warning-on">
              {state.pending.length}
            </span>
          </div>
          <ul aria-label="Pending guest requests" className="space-y-2">
            {state.pending.map((req) => (
              <li
                key={req.requestId}
                className="flex items-center justify-between gap-2.5 rounded-lg border border-status-warning-border/30 bg-status-warning-container/40 px-3 py-2 text-[13px] text-foreground"
              >
                <div className="min-w-0 flex-1">
                  <span className="block truncate font-medium text-foreground">
                    {req.clientName || "Guest device"}
                  </span>
                  <span className="block text-[12px] text-muted-foreground">
                    Requesting screen access
                  </span>
                </div>
                <span className="flex shrink-0 items-center gap-1.5">
                  <MicroButton
                    type="button"
                    variant="default"
                    className="h-9 px-3 text-[13px] md:h-7 md:px-2.5"
                    disabled={busy}
                    onClick={() => handleRespondPending(req.requestId, true)}
                  >
                    Allow
                  </MicroButton>
                  <MicroButton
                    type="button"
                    variant="outline"
                    className="h-9 border-border/80 bg-panel px-3 text-[13px] text-foreground/85 shadow-none transition-colors hover:border-destructive/30 hover:bg-destructive/10 hover:text-destructive md:h-7 md:px-2.5"
                    disabled={busy}
                    onClick={() => handleRespondPending(req.requestId, false)}
                  >
                    Deny
                  </MicroButton>
                </span>
              </li>
            ))}
          </ul>
        </div>
      ) : null}

      {state && state.sessions.length > 0 ? (
        <div className={cn("space-y-2.5 py-3.5", !embedded && "px-4")}>
          <div className="flex items-center justify-between gap-2">
            <h3 className="flex items-center gap-1.5 text-[13px] font-semibold text-foreground">
              <Users aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
              <span>Active sessions</span>
            </h3>
            <span className="inline-flex min-w-[20px] items-center justify-center rounded-full border border-status-success-border/35 bg-status-success-container px-1.5 py-0.5 tabular-nums text-[12px] font-medium leading-none text-status-success-on">
              {state.sessions.length}
            </span>
          </div>
          <ul aria-label="Active remote desktop sessions" className="space-y-1.5">
            {state.sessions.map((session) => (
              <li
                key={session.sessionId}
                className="flex items-center justify-between gap-2 rounded-lg border border-border/60 bg-background/60 px-3 py-2 text-[13px] text-foreground"
              >
                <span className="flex min-w-0 items-center gap-2">
                  <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-success" />
                  <span className="truncate font-medium">{session.clientName || "Unknown device"}</span>
                </span>
                <span className="shrink-0 text-[12px] font-medium text-status-success">
                  Viewing
                </span>
              </li>
            ))}
          </ul>
        </div>
      ) : null}

      {!hideTrustedDevices ? (
        <div className={cn("space-y-2.5", embedded ? "pt-3.5" : "px-4 py-3.5")} data-testid="rd-host-trusted-devices">
          <div className="flex items-center justify-between gap-2">
            <h3 className="flex items-center gap-1.5 text-[13px] font-semibold text-foreground">
              <Laptop aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
              <span>Trusted devices</span>
            </h3>
            {devices.length > 0 ? (
              <span className="inline-flex min-w-[20px] items-center justify-center rounded-full border border-border/70 bg-background/70 px-1.5 py-0.5 tabular-nums text-[12px] font-medium leading-none text-muted-foreground">
                {devices.length}
              </span>
            ) : null}
          </div>
          {devices.length > 0 ? (
            <ul aria-label="Trusted remote desktop devices" className="space-y-1.5">
              {devices.map((device) => (
                <li
                  key={device.id}
                  className="flex items-center justify-between gap-2.5 rounded-lg border border-border/60 bg-background/60 px-3 py-2 text-[13px] text-foreground transition-colors hover:border-border/80 hover:bg-background/80"
                >
                  <span className="truncate font-medium">{device.name}</span>
                  <MicroButton
                    type="button"
                    variant="outline"
                    className="h-9 shrink-0 border-border/70 bg-panel px-2.5 text-[13px] text-foreground/85 shadow-none transition-colors hover:border-destructive/30 hover:bg-destructive/10 hover:text-destructive md:h-7"
                    disabled={busy}
                    aria-label={`Revoke ${device.name}`}
                    onClick={() => handleRevokeDevice(device.id)}
                  >
                    Revoke
                  </MicroButton>
                </li>
              ))}
            </ul>
          ) : (
            <p className="text-[13px] text-muted-foreground">No trusted devices yet.</p>
          )}
        </div>
      ) : null}
    </div>
  );

  if (embedded) {
    return (
      <section aria-label="Remote desktop host" data-testid="remote-desktop-host-section">
        {cardBody}
      </section>
    );
  }

  return (
    <section aria-labelledby="remote-desktop-host" data-testid="remote-desktop-host-section" className="space-y-2">
      <div className="flex items-end justify-between gap-3 px-1">
        <div className="min-w-0">
          <h2 id="remote-desktop-host" className="text-[13px] font-semibold text-foreground">
            Remote desktop host
          </h2>
          <p className="mt-0.5 text-[12px] text-muted-foreground">
            {state ? (isRunning ? "Hosting is running." : "Hosting is stopped.") : "Loading…"}
          </p>
        </div>
        {statusPill}
      </div>
      {cardBody}
    </section>
  );
}

type MicDriverError = { code: string; error: PlainError };

/**
 * Host settings' virtual microphone: who is talking into it, its install state, and the one-step
 * installer. On macOS every driver change asks first, since it interrupts system audio.
 */
function RemoteDesktopHostMicrophone({
  mic,
  granted,
  embedded,
  disabled,
  onState,
  onSettled,
}: {
  mic: RdHostMicState;
  granted: boolean;
  embedded: boolean;
  disabled: boolean;
  onState: (next: RdHostState) => void;
  onSettled: () => void;
}) {
  const [running, setRunning] = useState<MicDriverStep | null>(null);
  const [confirming, setConfirming] = useState<MicDriverStep | null>(null);
  const [driverError, setDriverError] = useState<MicDriverError | null>(null);
  const { primary, uninstall } = micDriverSteps(mic);
  const talking = mic.activeGuests.length > 0;

  const run = (step: MicDriverStep) => {
    setConfirming(null);
    setRunning(step);
    setDriverError(null);
    rdHostMicDriver(step.action)
      .then(onState, (err: unknown) => {
        const ipcError = toIpcError(err);
        setDriverError({
          code: ipcError.code,
          error: rdPlainError(
            ipcError,
            tr("Couldn't update the virtual microphone driver.", "가상 마이크 드라이버를 업데이트하지 못했습니다."),
          ),
        });
        // The prompt may have been dismissed or the step may have half-run; show what is there now.
        onSettled();
      })
      .finally(() => setRunning(null));
  };

  const start = (step: MicDriverStep) => {
    if (isMacHost()) setConfirming(step);
    else run(step);
  };

  const busy = disabled || running !== null;

  return (
    <div className={cn("space-y-2.5 py-3.5", !embedded && "px-4")} data-testid="rd-host-microphone">
      <div className="flex items-center justify-between gap-2">
        <h3 className="flex min-w-0 items-center gap-1.5 text-[14px] font-semibold text-foreground">
          <Mic aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
          <span>Virtual microphone</span>
        </h3>
        {primary || uninstall ? (
          <span className="flex shrink-0 items-center gap-1.5">
            {primary ? (
              <Button
                type="button"
                size="sm"
                className="h-9 min-w-[5.5rem] px-3 text-[13px] md:h-7 md:px-2.5"
                disabled={busy}
                onClick={() => start(primary)}
              >
                {running === primary ? "Waiting…" : primary.label}
              </Button>
            ) : null}
            {uninstall ? (
              <MicroButton
                type="button"
                variant="outline"
                className="h-9 min-w-[5.5rem] shrink-0 border-border/70 bg-panel px-2.5 text-[13px] text-foreground/85 shadow-none transition-colors hover:border-destructive/30 hover:bg-destructive/10 hover:text-destructive md:h-7"
                disabled={busy}
                onClick={() => start(MIC_UNINSTALL)}
              >
                {running === MIC_UNINSTALL ? "Waiting…" : MIC_UNINSTALL.label}
              </MicroButton>
            ) : null}
          </span>
        ) : null}
      </div>
      {/* A notice says why there is no virtual microphone, so it stands alone. */}
      {mic.sink === "unsupported" && mic.notice ? null : (
        <p className="text-[13px] text-muted-foreground" data-testid="rd-host-mic-sink" data-sink={mic.sink}>
          {MIC_SINK_TEXT[mic.sink]}
        </p>
      )}
      {talking ? (
        <p
          role="status"
          className="flex items-center gap-2 rounded-lg border border-status-warning-border/30 bg-status-warning-container px-3 py-2 text-[13px] font-medium text-status-warning-on"
          data-testid="rd-host-mic-in-use"
        >
          <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-warning" />
          <span className="truncate">Microphone in use by {mic.activeGuests.join(", ")}</span>
        </p>
      ) : granted || mic.sink === "unsupported" ? null : (
        <p className="text-pretty text-[13px] leading-snug text-muted-foreground" data-testid="rd-host-mic-grant-hint">
          Viewers cannot talk into this machine until you allow the microphone.
        </p>
      )}
      {mic.notice ? (
        <p className="text-pretty text-[13px] leading-snug text-muted-foreground" data-testid="rd-host-mic-notice">
          {buildHasNoMic(mic) ? NO_MIC_DRIVER_NOTICE : mic.notice}
        </p>
      ) : null}
      {driverError ? (
        <div
          data-testid="rd-host-mic-error"
          data-code={driverError.code}
          className="rounded-lg border border-destructive/25 bg-destructive/10 px-3 py-2"
        >
          <ErrorNote error={driverError.error} className="text-[13px] leading-snug" />
        </div>
      ) : null}
      <Dialog open={confirming !== null} onOpenChange={(open) => { if (!open) setConfirming(null); }}>
        <DialogContent
          className="max-w-[420px] gap-4 border-border bg-popover p-5 shadow-elevation-4"
          data-testid="rd-host-mic-confirm"
        >
          <div className="flex items-start gap-3 pr-6">
            <span
              aria-hidden="true"
              className="mt-0.5 flex size-9 shrink-0 items-center justify-center rounded-lg border border-status-warning-border/35 bg-status-warning-container/60 text-status-warning"
            >
              <ShieldCheck className="size-4" />
            </span>
            <div className="min-w-0 space-y-0.5">
              <DialogTitle className="text-[16px] font-semibold leading-snug text-foreground">
                {confirming?.title}
              </DialogTitle>
              <p className="text-[13px] text-muted-foreground">
                Virtual microphone driver change
              </p>
            </div>
          </div>
          <DialogDescription className="rounded-lg border border-border/70 bg-background/75 px-3 py-2 text-pretty text-[13px] font-medium leading-relaxed text-foreground">
            {confirming?.confirm}
          </DialogDescription>
          <div className="flex items-center justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="h-9 px-3.5 text-[13px] md:h-8"
              autoFocus
              onClick={() => setConfirming(null)}
            >
              Cancel
            </Button>
            <Button
              type="button"
              size="sm"
              className="h-9 px-4 text-[13px] md:h-8"
              onClick={() => confirming && run(confirming)}
            >
              {confirming?.label}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  );
}

/**
 * App-wide consent prompt: a paired device asks to view this machine. Mounted once at the app
 * root so a request is answered even while Settings is closed. Deny is the default action.
 */
export function RemoteDesktopConsentDialog() {
  const supported = useRemoteDesktopSupported();
  const [queue, setQueue] = useState<RdHostConsentRequest[]>([]);
  const [handoff, setHandoff] = useState<RdHandoffRecord | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    if (!supported) return;
    let unlisten: (() => void) | null = null;
    let unlistenHandoff: (() => void) | null = null;
    let disposed = false;
    // Hydrate any handoff or consent request that was already pending before mount or reload.
    void rdHostState()
      .then((initial) => {
        if (disposed) return;
        if (initial.agentHandoff?.status === "pending") {
          setHandoff((current) => current ?? initial.agentHandoff ?? null);
        }
        if (initial.pending?.length) {
          setQueue((current) => {
            const seen = new Set(current.map((item) => item.requestId));
            const additions = initial.pending.filter((item) => !seen.has(item.requestId));
            return additions.length ? [...current, ...additions] : current;
          });
        }
      })
      .catch(() => undefined);
    void onRdHostConsent((request) => {
      setQueue((current) =>
        current.some((item) => item.requestId === request.requestId) ? current : [...current, request],
      );
    }).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    });
    void onRdHostHandoffChanged((record) => {
      setHandoff(record && record.status === "pending" ? record : null);
    }).then((dispose) => {
      if (disposed) dispose();
      else unlistenHandoff = dispose;
    });
    return () => {
      disposed = true;
      unlisten?.();
      unlistenHandoff?.();
    };
  }, [supported]);

  const current = queue[0] ?? null;

  const respond = (approve: boolean) => {
    if (!current) return;
    setBusy(true);
    setError(null);
    rdHostRespond(current.requestId, approve)
      .then(
        () => {
          setQueue((items) => items.filter((item) => item.requestId !== current.requestId));
        },
        (err: unknown) => {
          const ipcError = toIpcError(err);
          // The request is gone (expired or answered elsewhere); drop it instead of trapping the user.
          if (ipcError.code === "RD_NOT_FOUND") {
            setQueue((items) => items.filter((item) => item.requestId !== current.requestId));
            return;
          }
          setError(
            rdPlainError(ipcError, tr("Couldn't answer the screen-sharing request.", "화면 공유 요청에 응답하지 못했습니다.")),
          );
        },
      )
      .finally(() => setBusy(false));
  };

  const resolveHandoff = (outcome: "completed" | "cancelled") => {
    if (!handoff) return;
    setBusy(true);
    setError(null);
    rdHostResolveHandoff(handoff.requestId, outcome)
      .then(
        () => {
          setHandoff(null);
        },
        (err: unknown) => {
          const ipcError = toIpcError(err);
          if (ipcError.code === "RD_NOT_FOUND") {
            setHandoff(null);
            return;
          }
          setError(
            rdPlainError(ipcError, tr("Couldn't update agent handoff.", "에이전트 전환 상태를 업데이트하지 못했습니다.")),
          );
        },
      )
      .finally(() => setBusy(false));
  };

  if (!current && handoff?.status === "pending") {
    return (
      <Dialog open onOpenChange={(open) => { if (!open && !busy) resolveHandoff("cancelled"); }}>
        <DialogContent
          className="max-w-[420px] gap-4 border-border bg-popover p-5 shadow-elevation-4"
          closeDisabled={busy}
          onInteractOutside={(event) => event.preventDefault()}
          data-testid="remote-desktop-handoff-dialog"
        >
          <div className="flex items-start gap-3 pr-6">
            <span
              aria-hidden="true"
              className="mt-0.5 flex size-9 shrink-0 items-center justify-center rounded-lg border border-status-warning-border/35 bg-status-warning-container/60 text-status-warning"
            >
              <Bot className="size-4" />
            </span>
            <div className="min-w-0 space-y-0.5">
              <DialogTitle className="text-[16px] font-semibold leading-snug text-foreground">
                Agent requested your help
              </DialogTitle>
              <p className="text-[13px] text-muted-foreground">
                Remote desktop agent control is paused
              </p>
            </div>
          </div>
          <DialogDescription className="rounded-lg border border-border/70 bg-background/75 px-3 py-2 text-pretty text-[13px] font-medium leading-relaxed text-foreground">
            {handoff.reason || "Complete the action on this desktop, then return control to the agent."}
          </DialogDescription>
          {error ? (
            <ErrorNote
              error={error}
              className="rounded-lg border border-destructive/25 bg-destructive/10 px-3 py-2 text-[13px] leading-snug"
            />
          ) : null}
          <div className="flex items-center justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="h-9 px-3.5 text-[13px] md:h-8"
              disabled={busy}
              onClick={() => resolveHandoff("cancelled")}
            >
              Cancel
            </Button>
            <Button
              type="button"
              size="sm"
              className="h-9 px-4 text-[13px] md:h-8"
              autoFocus
              disabled={busy}
              onClick={() => resolveHandoff("completed")}
            >
              Done (return control)
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    );
  }

  if (!current) return null;
  const clientName = current.clientName || "A paired device";

  return (
    <Dialog open onOpenChange={(open) => { if (!open && !busy) respond(false); }}>
      <DialogContent
        className="max-w-[420px] gap-4 border-border bg-popover p-5 shadow-elevation-4"
        closeDisabled={busy}
        onInteractOutside={(event) => event.preventDefault()}
        data-testid="remote-desktop-consent-dialog"
      >
        <div className="flex items-start gap-3 pr-6">
          <span
            aria-hidden="true"
            className="mt-0.5 flex size-9 shrink-0 items-center justify-center rounded-lg border border-status-warning-border/35 bg-status-warning-container/60 text-status-warning"
          >
            <ShieldCheck className="size-4" />
          </span>
          <div className="min-w-0 space-y-0.5">
            <DialogTitle className="text-[16px] font-semibold leading-snug text-foreground">
              Allow remote desktop?
            </DialogTitle>
            <p className="text-[13px] text-muted-foreground">
              Incoming screen-sharing request
            </p>
          </div>
        </div>
        <DialogDescription className="rounded-lg border border-border/70 bg-background/75 px-3 py-2 text-pretty text-[13px] font-medium leading-relaxed text-foreground">
          {clientName} wants to view this machine&apos;s screen with Ferryx.
        </DialogDescription>
        {error ? (
          <ErrorNote
            error={error}
            className="rounded-lg border border-destructive/25 bg-destructive/10 px-3 py-2 text-[13px] leading-snug"
          />
        ) : null}
        <div className="flex items-center justify-end gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-9 px-3.5 text-[13px] md:h-8"
            disabled={busy}
            onClick={() => respond(true)}
          >
            Allow
          </Button>
          <Button
            type="button"
            size="sm"
            className="h-9 px-4 text-[13px] md:h-8"
            autoFocus
            disabled={busy}
            onClick={() => respond(false)}
          >
            Deny
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
