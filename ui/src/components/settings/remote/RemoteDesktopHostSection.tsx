import { useCallback, useEffect, useRef, useState } from "react";
import { Check, Copy, KeyRound, Laptop, ScreenShare, ShieldCheck, Users } from "lucide-react";
import {
  createPairingCode,
  listRemoteDevices,
  revokeRemoteDevice,
  toIpcError,
  type CreatePairingCodeResponse,
  type DeviceInfo,
} from "../../../lib/tauri";
import {
  onRdHostConsent,
  rdErrorMessage,
  rdHostRespond,
  rdHostSet,
  rdHostState,
  useRemoteDesktopSupported,
  type RdHostConsentRequest,
  type RdHostSettings,
  type RdHostState,
} from "../../../lib/remoteDesktop";
import { cn } from "../../../lib/cn";
import { Button } from "../../ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../../ui/dialog";
import { Switch } from "../../ui/switch";
import { MicroButton } from "../primitives";

type ToggleKey = keyof RdHostSettings;

const TOGGLES: ReadonlyArray<{ key: ToggleKey; label: string; description: string }> = [
  { key: "enabled", label: "Allow remote desktop", description: "Let your paired devices view this machine's screen." },
  { key: "allowInput", label: "Allow input", description: "Viewers can control the mouse and keyboard." },
  { key: "allowClipboard", label: "Allow clipboard", description: "Share the clipboard with viewers." },
];

export type RemoteDesktopHostSectionProps = {
  /** When embedded inside an existing panel card (e.g. Computers library), omit the redundant outer frame and heading. */
  embedded?: boolean;
};

/**
 * Settings > Remote: hosting this machine's desktop for paired devices. Hidden in builds without
 * the remote-desktop feature.
 */
export function RemoteDesktopHostSection({ embedded = false }: RemoteDesktopHostSectionProps = {}) {
  const supported = useRemoteDesktopSupported();
  return supported ? <RemoteDesktopHostSettings embedded={embedded} /> : null;
}

export function RemoteDesktopHostSettings({ embedded = false }: RemoteDesktopHostSectionProps = {}) {
  const [state, setState] = useState<RdHostState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [pairing, setPairing] = useState<CreatePairingCodeResponse | null>(null);
  const [pairingBusy, setPairingBusy] = useState(false);
  const [pinCopied, setPinCopied] = useState(false);
  const [devices, setDevices] = useState<DeviceInfo[]>([]);
  const mountedRef = useRef(true);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const refresh = useCallback(() => {
    rdHostState().then(
      (next) => {
        if (!mountedRef.current) return;
        setState(next);
        setError(null);
      },
      (err: unknown) => {
        if (mountedRef.current) setError(rdErrorMessage(toIpcError(err)));
      },
    );
    listRemoteDevices().then(
      (list) => {
        if (mountedRef.current) setDevices(Array.isArray(list) ? list : []);
      },
      () => undefined,
    );
  }, []);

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
    return () => {
      mountedRef.current = false;
      disposed = true;
      unlisten?.();
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    };
  }, [refresh]);

  const handleToggle = (key: ToggleKey, value: boolean) => {
    if (!state) return;
    const settings: RdHostSettings = {
      enabled: state.enabled,
      allowInput: state.allowInput,
      allowClipboard: state.allowClipboard,
      [key]: value,
    };
    setBusy(true);
    rdHostSet(settings)
      .then(
        (next) => {
          if (!mountedRef.current) return;
          setState(next);
          setError(null);
        },
        (err: unknown) => {
          if (mountedRef.current) setError(rdErrorMessage(toIpcError(err)));
        },
      )
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const handleGeneratePin = () => {
    setPairingBusy(true);
    setPinCopied(false);
    setError(null);
    createPairingCode("control")
      .then(
        (response) => {
          if (mountedRef.current) setPairing(response);
        },
        (err: unknown) => {
          if (mountedRef.current) setError(rdErrorMessage(toIpcError(err)));
        },
      )
      .finally(() => {
        if (mountedRef.current) setPairingBusy(false);
      });
  };

  const handleCopyPin = () => {
    if (!pairing?.code || !navigator.clipboard?.writeText) return;
    void navigator.clipboard.writeText(pairing.code).then(() => {
      if (!mountedRef.current) return;
      setPinCopied(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => {
        if (mountedRef.current) setPinCopied(false);
      }, 2000);
    }, () => undefined);
  };

  const handleRespondPending = (requestId: string, approve: boolean) => {
    setBusy(true);
    rdHostRespond(requestId, approve)
      .then(() => refresh(), (err: unknown) => {
        if (mountedRef.current) setError(rdErrorMessage(toIpcError(err)));
      })
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const handleRevokeDevice = (deviceId: string) => {
    setBusy(true);
    revokeRemoteDevice(deviceId)
      .then(() => refresh(), (err: unknown) => {
        if (mountedRef.current) setError(rdErrorMessage(toIpcError(err)));
      })
      .finally(() => {
        if (mountedRef.current) setBusy(false);
      });
  };

  const hostError = error ?? state?.error ?? null;
  const isRunning = Boolean(state?.running);

  return (
    <section
      aria-labelledby={embedded ? undefined : "remote-desktop-host"}
      aria-label={embedded ? "Remote desktop host" : undefined}
      className={cn(
        embedded
          ? "divide-y divide-border/50"
          : "overflow-hidden rounded-xl border border-border bg-panel shadow-elevation-1 divide-y divide-border/50",
      )}
      data-testid="remote-desktop-host-section"
    >
      <div
        className={cn(
          "flex items-center justify-between gap-3",
          embedded ? "pb-3.5" : "bg-muted/25 px-4 py-3.5",
        )}
      >
        <div className={cn("min-w-0", !embedded && "flex items-center gap-2.5")}>
          {!embedded ? (
            <span
              aria-hidden="true"
              className="flex size-8 shrink-0 items-center justify-center rounded-lg border border-border/70 bg-background/70 text-muted-foreground"
            >
              <ScreenShare className="size-4" />
            </span>
          ) : null}
          <div className="min-w-0">
            {!embedded ? (
              <h2 id="remote-desktop-host" className="text-[13.5px] font-semibold tracking-[-0.01em] text-foreground">
                Remote desktop host
              </h2>
            ) : null}
            <p className={cn("text-[12.5px] text-muted-foreground", !embedded && "mt-0.5")}>
              {state ? (isRunning ? "Hosting is running." : "Hosting is stopped.") : "Loading…"}
            </p>
          </div>
        </div>
        {state ? (
          <span
            className={cn(
              "inline-flex shrink-0 items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[12px] font-medium",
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
        ) : null}
      </div>

      {hostError ? (
        <div className={cn(embedded ? "py-3" : "px-4 py-3")}>
          <p
            role="alert"
            className="break-words rounded-lg border border-destructive/25 bg-destructive/10 px-3 py-2 text-[12.5px] leading-snug text-destructive"
          >
            {hostError}
          </p>
        </div>
      ) : null}

      <div className={cn("divide-y divide-border/40", !embedded && "px-4")}>
        {TOGGLES.map(({ key, label, description }) => {
          const id = `remote-desktop-host-${key}`;
          const dependent = key !== "enabled";
          const disabled = !state || busy || (dependent && !state.enabled);
          return (
            <div key={key} className="flex items-center justify-between gap-4 py-3">
              <div className={cn("min-w-0", dependent && state && !state.enabled && "opacity-60")}>
                <label
                  htmlFor={id}
                  className={cn(
                    "block text-[13px] font-medium leading-[18px] text-foreground",
                    !disabled && "cursor-pointer",
                  )}
                >
                  {label}
                </label>
                <p className="mt-0.5 text-pretty text-[12.5px] leading-snug text-muted-foreground">{description}</p>
              </div>
              <Switch
                id={id}
                aria-label={label}
                checked={state ? state[key] : false}
                disabled={disabled}
                onCheckedChange={(value) => handleToggle(key, value)}
              />
            </div>
          );
        })}
      </div>

      <div
        className={cn("space-y-2.5 py-3.5", !embedded && "px-4")}
        data-testid="rd-host-pairing-pin"
      >
        <div className="flex items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-1.5 text-[12.5px] font-medium text-foreground">
            <KeyRound aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
            <span>Pairing PIN</span>
          </div>
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="h-9 shrink-0 px-3 text-[12px] md:h-7 md:px-2.5"
            disabled={pairingBusy}
            onClick={handleGeneratePin}
          >
            {pairing ? "Regenerate PIN" : "Generate PIN"}
          </Button>
        </div>
        {pairing ? (
          <div className="flex items-center justify-between gap-3 rounded-lg border border-border/80 bg-background/80 px-3.5 py-2.5">
            <div className="min-w-0 space-y-1">
              <span
                data-testid="rd-host-pin-code"
                className="block select-text font-mono text-[18px] font-semibold leading-none tracking-[0.22em] tabular-nums text-foreground"
              >
                {pairing.code}
              </span>
              <p className="text-[12px] leading-snug text-muted-foreground md:text-[11px]">
                One-time 6-digit code
              </p>
            </div>
            <button
              type="button"
              aria-label="Copy pairing PIN"
              onClick={handleCopyPin}
              className={cn(
                "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-md border px-2.5 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-7",
                pinCopied
                  ? "border-status-success-border/40 bg-status-success-container text-status-success-on"
                  : "border-border/70 bg-panel text-foreground/85 hover:bg-surface-hover hover:text-foreground",
              )}
            >
              {pinCopied ? (
                <Check aria-hidden="true" className="size-3.5 text-status-success" />
              ) : (
                <Copy aria-hidden="true" className="size-3.5 text-muted-foreground" />
              )}
              <span>{pinCopied ? "Copied" : "Copy"}</span>
            </button>
          </div>
        ) : (
          <p className="rounded-lg border border-border/60 bg-background/50 px-3 py-2.5 text-pretty text-[12.5px] leading-snug text-muted-foreground">
            Generate a one-time PIN to pair another device.
          </p>
        )}
      </div>

      {state && state.pending.length > 0 ? (
        <div className={cn("space-y-2.5 py-3.5", !embedded && "px-4")} data-testid="rd-host-pending-requests">
          <div className="flex items-center justify-between gap-2">
            <h3 className="flex items-center gap-1.5 text-[12.5px] font-medium text-status-warning">
              <ShieldCheck aria-hidden="true" className="size-3.5 shrink-0" />
              <span>Pending guest requests</span>
            </h3>
            <span className="inline-flex min-w-[20px] items-center justify-center rounded-full border border-status-warning-border/30 bg-status-warning-container px-1.5 py-0.5 tabular-nums text-[12px] font-medium leading-none text-status-warning-on md:text-[11px]">
              {state.pending.length}
            </span>
          </div>
          <ul aria-label="Pending guest requests" className="space-y-2">
            {state.pending.map((req) => (
              <li
                key={req.requestId}
                className="flex items-center justify-between gap-2.5 rounded-lg border border-status-warning-border/30 bg-status-warning-container/40 px-3 py-2 text-[12.5px] text-foreground"
              >
                <div className="min-w-0 flex-1">
                  <span className="block truncate font-medium text-foreground">
                    {req.clientName || "Guest device"}
                  </span>
                  <span className="block text-[12px] text-muted-foreground md:text-[11px]">
                    Requesting screen access
                  </span>
                </div>
                <span className="flex shrink-0 items-center gap-1.5">
                  <MicroButton
                    type="button"
                    variant="default"
                    className="h-9 px-3 text-[12px] md:h-7 md:px-2.5"
                    disabled={busy}
                    onClick={() => handleRespondPending(req.requestId, true)}
                  >
                    Allow
                  </MicroButton>
                  <MicroButton
                    type="button"
                    variant="outline"
                    className="h-9 border-border/80 bg-panel px-3 text-[12px] text-foreground/85 shadow-none transition-colors hover:border-destructive/30 hover:bg-destructive/10 hover:text-destructive md:h-7 md:px-2.5"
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

      <div className={cn("space-y-2.5 py-3.5", !embedded && "px-4")}>
        <div className="flex items-center justify-between gap-2">
          <h3 className="flex items-center gap-1.5 text-[12.5px] font-medium text-foreground">
            <Users aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
            <span>Active sessions</span>
          </h3>
          {state && state.sessions.length > 0 ? (
            <span className="inline-flex min-w-[20px] items-center justify-center rounded-full border border-status-success-border/35 bg-status-success-container px-1.5 py-0.5 tabular-nums text-[12px] font-medium leading-none text-status-success-on md:text-[11px]">
              {state.sessions.length}
            </span>
          ) : null}
        </div>
        {state && state.sessions.length > 0 ? (
          <ul aria-label="Active remote desktop sessions" className="space-y-1.5">
            {state.sessions.map((session) => (
              <li
                key={session.sessionId}
                className="flex items-center justify-between gap-2 rounded-lg border border-border/60 bg-background/60 px-3 py-2 text-[12.5px] text-foreground"
              >
                <span className="flex min-w-0 items-center gap-2">
                  <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-success" />
                  <span className="truncate font-medium">{session.clientName || "Unknown device"}</span>
                </span>
                <span className="shrink-0 text-[12px] font-medium text-status-success md:text-[11px]">
                  Viewing
                </span>
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-[12.5px] text-muted-foreground">No one is viewing this machine.</p>
        )}
      </div>

      <div className={cn("space-y-2.5", embedded ? "pt-3.5" : "px-4 py-3.5")} data-testid="rd-host-trusted-devices">
        <div className="flex items-center justify-between gap-2">
          <h3 className="flex items-center gap-1.5 text-[12.5px] font-medium text-foreground">
            <Laptop aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
            <span>Trusted devices</span>
          </h3>
          {devices.length > 0 ? (
            <span className="inline-flex min-w-[20px] items-center justify-center rounded-full border border-border/70 bg-background/70 px-1.5 py-0.5 tabular-nums text-[12px] font-medium leading-none text-muted-foreground md:text-[11px]">
              {devices.length}
            </span>
          ) : null}
        </div>
        {devices.length > 0 ? (
          <ul aria-label="Trusted remote desktop devices" className="space-y-1.5">
            {devices.map((device) => (
              <li
                key={device.id}
                className="flex items-center justify-between gap-2.5 rounded-lg border border-border/60 bg-background/60 px-3 py-2 text-[12.5px] text-foreground transition-colors hover:border-border/80 hover:bg-background/80"
              >
                <span className="truncate font-medium">{device.name}</span>
                <MicroButton
                  type="button"
                  variant="outline"
                  className="h-9 shrink-0 border-border/70 bg-panel px-2.5 text-[12px] text-foreground/85 shadow-none transition-colors hover:border-destructive/30 hover:bg-destructive/10 hover:text-destructive md:h-7"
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
          <p className="text-[12.5px] text-muted-foreground">No trusted devices yet.</p>
        )}
      </div>
    </section>
  );
}

/**
 * App-wide consent prompt: a paired device asks to view this machine. Mounted once at the app
 * root so a request is answered even while Settings is closed. Deny is the default action.
 */
export function RemoteDesktopConsentDialog() {
  const supported = useRemoteDesktopSupported();
  const [queue, setQueue] = useState<RdHostConsentRequest[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!supported) return;
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void onRdHostConsent((request) => {
      setQueue((current) =>
        current.some((item) => item.requestId === request.requestId) ? current : [...current, request],
      );
    }).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    });
    return () => {
      disposed = true;
      unlisten?.();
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
          setError(rdErrorMessage(ipcError));
        },
      )
      .finally(() => setBusy(false));
  };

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
            <DialogTitle className="text-[14px] font-semibold leading-snug text-foreground">
              Allow remote desktop?
            </DialogTitle>
            <p className="text-[12px] text-muted-foreground">
              Incoming screen-sharing request
            </p>
          </div>
        </div>
        <DialogDescription className="rounded-lg border border-border/70 bg-background/75 px-3 py-2 text-pretty text-[12.5px] font-medium leading-relaxed text-foreground">
          {clientName} wants to view this machine&apos;s screen with Ferryx.
        </DialogDescription>
        {error ? (
          <p
            role="alert"
            className="break-words rounded-lg border border-destructive/25 bg-destructive/10 px-3 py-2 text-[12.5px] leading-snug text-destructive"
          >
            {error}
          </p>
        ) : null}
        <div className="flex items-center justify-end gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-9 px-3.5 text-[12.5px] md:h-8"
            disabled={busy}
            onClick={() => respond(true)}
          >
            Allow
          </Button>
          <Button
            type="button"
            size="sm"
            className="h-9 px-4 text-[12.5px] md:h-8"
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
