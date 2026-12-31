import { useCallback, useEffect, useState } from "react";
import { AlertTriangle, RefreshCw, ShieldAlert } from "lucide-react";

import { SupervisorReconnecting } from "../../supervisorPanel/SupervisorReconnecting";
import { Badge } from "../../ui/badge";
import { ErrorNote } from "../../ui/ErrorNote";
import { Switch } from "../../ui/switch";
import { MicroButton, SubsectionHeading } from "../primitives";
import { isSupervisorConnectionFailure } from "../../../lib/supervisorConnection";
import { errorDetail, plainError, userFacingError, type PlainError } from "../../../lib/userFacingError";
import {
  describeSyncErrorCode,
  extractVaultError,
  getVaultSyncStatus,
  listVaultDevices,
  REMOVE_MACHINE_CONFIRM_TEXT,
  removeSyncedMachine,
  removeVaultDevice,
  setVaultAccountSync,
  syncVaultNow,
  type VaultDevice,
  type VaultDeviceSyncStatus,
  type VaultSyncHost,
  type VaultSyncRoute,
  type VaultSyncStatus,
} from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";
import { VaultHolderBlock } from "./VaultHolderBlock";

/** How often the sync block re-reads host state while the section is open. */
const SYNC_REFRESH_MS = 10_000;

const ROUTE_LABEL: Record<VaultSyncRoute, string> = {
  direct: "Direct",
  account: "Account",
  both: "Direct + Account",
  none: "Offline",
};

/** Paired devices plus the automatic sync health of each synced machine. */
export function VaultDevicesSection() {
  const [devices, setDevices] = useState<VaultDevice[]>([]);
  const [syncStatus, setSyncStatus] = useState<VaultSyncStatus | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [pendingRemove, setPendingRemove] = useState<VaultDevice | null>(null);
  const [removing, setRemoving] = useState(false);

  const load = () => {
    setError(null);
    setLoaded(false);
    void listVaultDevices().then(
      (next) => {
        setDevices(next);
        setLoaded(true);
      },
      (failure: unknown) =>
        setError(deviceError(failure, tr("Couldn't load paired devices.", "연결된 기기 목록을 불러오지 못했습니다."))),
    );
  };

  useEffect(() => {
    let cancelled = false;
    void listVaultDevices().then(
      (next) => {
        if (cancelled) return;
        setDevices(next);
        setLoaded(true);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(deviceError(failure, tr("Couldn't load paired devices.", "연결된 기기 목록을 불러오지 못했습니다.")));
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const confirmText = syncStatus?.confirmText?.trim() || REMOVE_MACHINE_CONFIRM_TEXT;

  const executeRemove = (deviceId: string) => {
    if (removing) return;
    setRemoving(true);
    setError(null);

    const runLegacyRemove = () =>
      removeVaultDevice(deviceId).then((result) => {
        setDevices((prev) => prev.filter((item) => item.deviceId !== deviceId));
        setPendingRemove(null);
        setNote(
          result.rotatedItems.length
            ? `Removed the device. Rotate ${result.rotatedItems.length} item(s) it had received: ${result.rotatedItems
                .map((item) => item.title)
                .join(", ")}.`
            : "Removed the device. It cannot decrypt anything written from now on.",
        );
      });

    // Always attempt unified machine removal first (removing the machine across both vault and
    // browser sync and rotating the account sync key in one resumable action), falling back to
    // legacy vault-only removal only when the daemon predates `browserSyncV1` or is unavailable.
    const promise = removeSyncedMachine(deviceId).then(
      (outcome) => {
        setDevices((prev) => prev.filter((item) => item.deviceId !== deviceId));
        setPendingRemove(null);
        const parts: string[] = [];
        if (outcome.rotatedItems.length > 0) {
          parts.push(
            `Removed the machine. Rotate ${outcome.rotatedItems.length} item(s) it had received: ${outcome.rotatedItems
              .map(([, title]) => title)
              .join(", ")}.`,
          );
        } else {
          parts.push("Removed the machine. It cannot decrypt anything written from now on.");
        }
        if (outcome.rotationPending) {
          parts.push(
            "Account sync key rotation is pending until the account server is reachable.",
          );
        } else if (outcome.recoverySecretChanged) {
          parts.push("Your account sync key rotated and your recovery secret changed.");
        }
        setNote(parts.join(" "));
        void getVaultSyncStatus()
          .then((next) => setSyncStatus(next))
          .catch(() => undefined);
      },
      (failure: unknown) => {
        const code = extractVaultError(failure).code;
        if (code === "DAEMON_UPGRADE_REQUIRED" || code === "VAULT_UNAVAILABLE") {
          return runLegacyRemove();
        }
        throw failure;
      },
    );

    void promise
      .catch((failure: unknown) =>
        setError(deviceError(failure, tr("Couldn't remove that device.", "기기를 제거하지 못했습니다."))),
      )
      .finally(() => setRemoving(false));
  };

  return (
    <div className="space-y-5">
      <VaultHolderBlock />
      <VaultSyncBlock onStatusLoaded={setSyncStatus} />

      <div className="space-y-3">
        <SubsectionHeading>Paired devices</SubsectionHeading>
        {!loaded ? (
          <div data-testid="vault-devices-unloaded" className="flex items-start gap-2 text-[13px] text-destructive">
            <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
            <div className="min-w-0">
              {error ? <ErrorNote error={error} className="text-[13px]" /> : <p>Reading paired devices...</p>}
              {error ? (
                <MicroButton
                  type="button"
                  variant="outline"
                  onClick={load}
                  data-testid="vault-devices-retry"
                  className="mt-1"
                >
                  Try again
                </MicroButton>
              ) : null}
            </div>
          </div>
        ) : null}

        {loaded ? (
          <div className="divide-y divide-border/40 border-t border-border">
            {devices.length === 0 ? (
              <p data-testid="vault-devices-empty" className="py-3 text-center text-[13px] text-muted-foreground">
                No other devices paired.
              </p>
            ) : (
              devices.map((device) => {
                const isConfirming = pendingRemove?.deviceId === device.deviceId;
                return (
                  <div key={device.deviceId} className="py-2 text-[13px]">
                    <div
                      data-testid="vault-device-row"
                      className="flex flex-wrap items-center gap-2"
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate font-medium">{device.name ?? device.deviceId}</div>
                        <div className="truncate font-mono text-[12px] text-muted-foreground">
                          {device.deviceId}
                        </div>
                      </div>
                      <MicroButton
                        type="button"
                        variant="outline"
                        disabled={removing}
                        onClick={() => {
                          setError(null);
                          setPendingRemove(device);
                        }}
                        data-testid="vault-device-remove"
                      >
                        Remove
                      </MicroButton>
                    </div>
                    {isConfirming ? (
                      <div
                        data-testid="vault-device-remove-confirm-panel"
                        className="mt-2 space-y-2 rounded-md border border-destructive/40 bg-destructive/5 p-2.5 text-[12px]"
                      >
                        <p
                          data-testid="vault-device-remove-confirm-text"
                          className="leading-relaxed text-foreground"
                        >
                          {confirmText}
                        </p>
                        <div className="flex flex-wrap items-center justify-end gap-2">
                          <MicroButton
                            type="button"
                            variant="outline"
                            disabled={removing}
                            onClick={() => setPendingRemove(null)}
                            data-testid="vault-device-remove-cancel"
                          >
                            Cancel
                          </MicroButton>
                          <MicroButton
                            type="button"
                            variant="destructive"
                            disabled={removing}
                            onClick={() => executeRemove(device.deviceId)}
                            data-testid="vault-device-remove-confirm"
                          >
                            {removing ? "Removing..." : "Confirm remove"}
                          </MicroButton>
                        </div>
                      </div>
                    ) : null}
                  </div>
                );
              })
            )}
          </div>
        ) : null}

        {note ? (
          <p role="status" data-testid="vault-device-note" className="text-[13px] text-muted-foreground">
            {note}
          </p>
        ) : null}
        {loaded && error ? (
          <div className="flex items-start gap-1.5">
            <ShieldAlert className="mt-0.5 size-3.5 shrink-0 text-destructive" aria-hidden />
            <ErrorNote error={error} className="text-[13px]" />
          </div>
        ) : null}
      </div>
    </div>
  );
}

/** Per-machine sync health across direct paired-host sync and encrypted account mailbox sync. */
function VaultSyncBlock({
  onStatusLoaded,
}: {
  onStatusLoaded?: (status: VaultSyncStatus) => void;
}) {
  const [status, setStatus] = useState<VaultSyncStatus | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  const [busy, setBusy] = useState(false);
  const [togglingAccountSync, setTogglingAccountSync] = useState(false);
  const visible = useVisibleDocument();

  const read = useCallback(() => {
    void getVaultSyncStatus().then(
      (next) => {
        setStatus(next);
        onStatusLoaded?.(next);
        setError(null);
        setReconnecting(false);
      },
      (failure: unknown) => {
        if (isSupervisorConnectionFailure(failure)) {
          setReconnecting(true);
          setError(null);
        } else {
          setReconnecting(false);
          setError(deviceError(failure, tr("Couldn't read sync status.", "동기화 상태를 불러오지 못했습니다.")));
        }
      },
    );
  }, [onStatusLoaded]);

  useEffect(() => {
    read();
  }, [read]);

  useEffect(() => {
    if (!visible) return;
    const timer = window.setInterval(read, SYNC_REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [read, visible]);

  const syncNow = () => {
    setBusy(true);
    setError(null);
    void syncVaultNow()
      .then(read, (failure: unknown) =>
        setError(deviceError(failure, tr("Couldn't sync right now.", "지금 동기화하지 못했습니다."))),
      )
      .finally(() => setBusy(false));
  };

  const toggleAccountSync = (enabled: boolean) => {
    if (togglingAccountSync) return;
    setTogglingAccountSync(true);
    setError(null);
    void setVaultAccountSync(enabled)
      .then(
        () => {
          setStatus((prev) => (prev ? { ...prev, accountSyncEnabled: enabled } : prev));
          read();
        },
        (failure: unknown) =>
          setError(
            deviceError(
              failure,
              tr("Couldn't update account mailbox sync.", "계정 동기화 설정을 변경하지 못했습니다."),
            ),
          ),
      )
      .finally(() => setTogglingAccountSync(false));
  };

  const rows = status ? buildSyncRows(status) : null;
  const policySync = status?.policySync;
  const showAccountSyncToggle = status?.accountSyncEnabled !== undefined;

  return (
    <div className="space-y-3" data-testid="vault-sync-block">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <SubsectionHeading>Sync</SubsectionHeading>
        <MicroButton
          type="button"
          variant="outline"
          disabled={busy}
          onClick={syncNow}
          data-testid="vault-sync-now"
          className="gap-1"
        >
          <RefreshCw className="size-3" aria-hidden />
          Sync now
        </MicroButton>
      </div>

      {showAccountSyncToggle ? (
        <div
          data-testid="vault-account-sync-row"
          className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-border/70 bg-panel/40 px-3 py-2.5 text-[13px]"
        >
          <div className="min-w-0 flex-1">
            <div className="font-medium text-foreground">Account mailbox sync</div>
            <p className="text-[12px] text-muted-foreground">
              Keep encrypted vault items and agent policy synced through your Ferryx account when machines are not online together.
            </p>
          </div>
          <Switch
            checked={Boolean(status?.accountSyncEnabled)}
            disabled={togglingAccountSync}
            onCheckedChange={toggleAccountSync}
            aria-label="Account mailbox sync"
            data-testid="vault-account-sync-toggle"
          />
        </div>
      ) : null}

      {status?.rotationPending ? (
        <div
          role="status"
          data-testid="vault-rotation-pending"
          className="flex flex-wrap items-start gap-2 rounded-md bg-status-warning-container p-2.5 text-[13px] text-status-warning-on"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0 flex-1">
            <p className="font-medium">Account sync key rotation pending</p>
            <p className="mt-0.5 text-[12px]">
              {status.pendingRotationDeviceId
                ? `Machine ${status.pendingRotationDeviceId} was revoked locally. Key rotation and re-upload will finish automatically once the account server is reachable.`
                : "A removed machine was revoked locally. Key rotation and re-upload will finish automatically once the account server is reachable."}
            </p>
          </div>
        </div>
      ) : null}

      {policySync?.lastRefusal ? (
        <div
          role="alert"
          data-testid="vault-sync-policy-refusal"
          className="flex items-start gap-2 rounded-md border border-destructive/40 bg-destructive/10 p-2.5 text-[13px] text-destructive"
        >
          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0 flex-1">
            <p className="font-medium">
              {policySync.lastRefusal.plainMessage ||
                tr("Refused an incoming policy update.", "들어온 정책 업데이트를 거부했습니다.")}
            </p>
            <details className="mt-1 text-[12px] opacity-90">
              <summary className="w-fit cursor-pointer select-none">{tr("Details", "자세히")}</summary>
              <p data-testid="error-detail" className="mt-1 whitespace-pre-wrap break-all font-mono">
                {`Signer: ${policySync.lastRefusal.signerDeviceId} (${policySync.lastRefusal.code})`}
              </p>
            </details>
          </div>
        </div>
      ) : null}

      {policySync?.lastMerge ? (
        <div
          role="status"
          data-testid="vault-sync-policy-merge"
          className="flex items-start gap-2 rounded-md bg-status-warning-container p-2.5 text-[13px] text-status-warning-on"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0 flex-1">
            <p className="font-medium">
              Concurrent policy edits merged with stricter rules winning
              {policySync.lastMerge.peerDeviceName ? ` (${policySync.lastMerge.peerDeviceName})` : ""}.
            </p>
            {policySync.lastMerge.tightenedRules.length > 0 ? (
              <p className="mt-0.5 text-[12px]">
                Tightened {policySync.lastMerge.tightenedRules.length} rule(s):{" "}
                {policySync.lastMerge.tightenedRules.join("; ")}
              </p>
            ) : null}
          </div>
        </div>
      ) : null}

      {rows === null ? (
        <p data-testid="vault-sync-loading" className="py-2 text-[13px] text-muted-foreground">
          Reading sync state...
        </p>
      ) : rows.length === 0 ? (
        <p data-testid="vault-sync-empty" className="py-2 text-[13px] text-muted-foreground">
          No paired machines. Pair a machine in Settings &gt; Remote and its vault joins automatically.
        </p>
      ) : (
        <div className="divide-y divide-border/40 border-t border-border">
          {rows.map((row) => (
            <div
              key={row.key}
              data-testid="vault-sync-host"
              data-state={row.state.kind}
              className="flex flex-wrap items-center justify-between gap-2 py-2.5 text-[13px]"
            >
              <div className="min-w-0 flex-1 space-y-1">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span className="truncate font-medium">{row.name}</span>
                  {row.route !== null ? (
                    <Badge
                      variant="outline"
                      data-testid="vault-sync-route"
                      className="px-1.5 py-0 text-[12px] font-normal"
                    >
                      {ROUTE_LABEL[row.route]}
                    </Badge>
                  ) : null}
                  {row.pendingCount !== null ? (
                    <span
                      data-testid="vault-sync-pending"
                      className="text-[12px] text-muted-foreground"
                    >
                      {row.pendingCount === 0
                        ? "Up to date"
                        : `${row.pendingCount} pending`}
                    </span>
                  ) : null}
                </div>
              </div>
              <div
                data-testid="vault-sync-host-state"
                className={`max-w-full shrink-0 text-right sm:max-w-[55%] ${
                  row.state.kind === "error" ? "text-destructive" : "text-muted-foreground"
                }`}
              >
                {row.state.kind === "error" ? (
                  <ErrorNote error={row.state.error} className="text-right text-[13px]" />
                ) : (
                  row.state.text
                )}
              </div>
            </div>
          ))}
        </div>
      )}

      {reconnecting ? <SupervisorReconnecting /> : null}
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

type SyncHostState =
  | { kind: "synced" | "enrolling" | "offline" | "pending"; text: string }
  | { kind: "error"; error: PlainError };

type SyncDisplayRow = {
  key: string;
  name: string;
  route: VaultSyncRoute | null;
  pendingCount: number | null;
  state: SyncHostState;
};

function buildSyncRows(status: VaultSyncStatus): SyncDisplayRow[] {
  const hostsById = new Map<string, VaultSyncHost>();
  const hostsByDeviceId = new Map<string, VaultSyncHost>();
  for (const host of status.hosts ?? []) {
    hostsById.set(host.hostId, host);
    if (host.hostDeviceId) hostsByDeviceId.set(host.hostDeviceId, host);
  }

  if (status.devices && status.devices.length > 0) {
    return status.devices.map((device) => {
      const host =
        (device.hostId ? hostsById.get(device.hostId) : undefined) ??
        hostsByDeviceId.get(device.deviceId);
      return {
        key: device.deviceId,
        name: device.name,
        route: device.route,
        pendingCount: device.pendingCount,
        state: describeSyncDevice(device, host),
      };
    });
  }

  return (status.hosts ?? []).map((host) => ({
    key: host.hostId,
    name: host.displayLabel,
    route: null,
    pendingCount: null,
    state: describeSyncHost(host),
  }));
}

function describeSyncDevice(device: VaultDeviceSyncStatus, host?: VaultSyncHost): SyncHostState {
  if (device.lastError) {
    return {
      kind: "error",
      error: syncRowError(device.plainError, device.lastError),
    };
  }
  if (host && !host.enrolled && device.route === "direct") {
    return { kind: "enrolling", text: "Enrolling..." };
  }
  if (device.route === "none" && device.lastSync === null) {
    return { kind: "offline", text: "Offline" };
  }
  if (device.lastSync === null) {
    return { kind: "pending", text: "Waiting for first sync" };
  }
  return { kind: "synced", text: `Synced ${relativeTime(device.lastSync)}` };
}

/** What one host's row says. A recorded failure outranks reachability: it is what the owner has to act on. */
function describeSyncHost(host: VaultSyncHost): SyncHostState {
  if (host.lastError) {
    return {
      kind: "error",
      error: syncRowError(host.plainError, host.lastError),
    };
  }
  if (!host.online) return { kind: "offline", text: "Offline" };
  if (!host.enrolled) return { kind: "enrolling", text: "Enrolling..." };
  if (host.lastSyncAt === null) return { kind: "pending", text: "Waiting for first sync" };
  return { kind: "synced", text: `Synced ${relativeTime(host.lastSyncAt)}` };
}

function syncRowError(plain: string | null | undefined, code: string): PlainError {
  const trimmedCode = code.trim();
  const fromBackend = plain?.trim();
  if (fromBackend) {
    return { text: fromBackend, detail: trimmedCode || null };
  }
  const described = describeSyncErrorCode(trimmedCode);
  if (described && described !== trimmedCode) {
    return { text: described, detail: trimmedCode || null };
  }
  return {
    text: userFacingError(
      { code: trimmedCode },
      { lead: tr("Couldn't sync with that computer.", "그 컴퓨터와 동기화하지 못했습니다.") },
    ),
    detail: trimmedCode || null,
  };
}

/** `just now`, `4m ago`, `2h ago`, `3d ago` for a millisecond timestamp. */
function relativeTime(atMs: number, now = Date.now()): string {
  const seconds = Math.max(0, Math.round((now - atMs) / 1000));
  if (seconds < 45) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.round(hours / 24)}d ago`;
}

/** True while the document is visible; the sync poll is suspended otherwise. */
function useVisibleDocument(): boolean {
  const [visible, setVisible] = useState(() =>
    typeof document === "undefined" ? true : document.visibilityState !== "hidden",
  );
  useEffect(() => {
    if (typeof document === "undefined") return;
    const onChange = () => setVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", onChange);
    return () => document.removeEventListener("visibilitychange", onChange);
  }, []);
  return visible;
}

function deviceError(failure: unknown, lead: string): PlainError {
  const code = extractVaultError(failure).code;
  switch (code) {
    case "BROKER_BUSY":
    case "VAULT_LOCKED":
      return {
        text: tr(
          "The vault is busy with another operation. Try again in a moment.",
          "보관함이 다른 작업을 처리하고 있습니다. 잠시 후 다시 시도하세요.",
        ),
        detail: errorDetail(failure),
      };
    case "METHOD_NOT_AVAILABLE":
    case "DAEMON_UPGRADE_REQUIRED":
      return {
        text: tr(
          "This version of Ferryx doesn't support device sync yet. Update Ferryx and try again.",
          "현재 Ferryx 버전에서는 기기 동기화를 지원하지 않습니다. Ferryx를 업데이트한 뒤 다시 시도하세요.",
        ),
        detail: errorDetail(failure),
      };
    case "BROKER_UNAVAILABLE":
      return {
        text: tr("The vault service is not available right now.", "지금은 보관함 서비스를 사용할 수 없습니다."),
        detail: errorDetail(failure),
      };
    case "VAULT_UNAVAILABLE":
      return {
        text: tr("The vault needs the desktop app.", "보관함을 사용하려면 데스크톱 앱이 필요합니다."),
        detail: errorDetail(failure),
      };
    default:
      return plainError(failure, lead);
  }
}
