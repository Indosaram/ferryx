import { useCallback, useEffect, useState } from "react";
import { RefreshCw, ShieldAlert } from "lucide-react";

import { AlertText, MicroButton, SubsectionHeading } from "../primitives";
import {
  extractVaultError,
  getVaultSyncStatus,
  listVaultDevices,
  removeVaultDevice,
  syncVaultNow,
  type VaultDevice,
  type VaultSyncHost,
} from "../../../lib/vault";
import { VaultHolderBlock } from "./VaultHolderBlock";

/** How often the sync block re-reads host state while the section is open. */
const SYNC_REFRESH_MS = 10_000;

/** Paired devices plus the automatic sync state of each paired machine. */
export function VaultDevicesSection() {
  const [devices, setDevices] = useState<VaultDevice[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);

  const load = () => {
    setError(null);
    setLoaded(false);
    void listVaultDevices().then(
      (next) => {
        setDevices(next);
        setLoaded(true);
      },
      (failure: unknown) => setError(describe(failure)),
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
        if (!cancelled) setError(describe(failure));
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const remove = (deviceId: string) => {
    setError(null);
    void removeVaultDevice(deviceId).then(
      (result) => {
        setDevices((prev) => prev.filter((item) => item.deviceId !== deviceId));
        setNote(
          result.rotatedItems.length
            ? `Removed the device. Rotate ${result.rotatedItems.length} item(s) it had received: ${result.rotatedItems
                .map((item) => item.title)
                .join(", ")}.`
            : "Removed the device. It cannot decrypt anything written from now on.",
        );
      },
      (failure: unknown) => setError(describe(failure)),
    );
  };

  return (
    <div className="space-y-5">
      <VaultHolderBlock />
      <VaultSyncBlock />

      <div className="space-y-3">
        <SubsectionHeading>Paired devices</SubsectionHeading>
        {!loaded ? (
          <div data-testid="vault-devices-unloaded" className="flex items-start gap-2 text-[13px] text-destructive">
            <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
            <div className="min-w-0">
              {error ? <AlertText className="break-words">{error}</AlertText> : <p>Reading paired devices...</p>}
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
              devices.map((device) => (
                <div key={device.deviceId} data-testid="vault-device-row" className="flex items-center gap-2 py-2 text-[13px]">
                  <div className="min-w-0 flex-1">
                    <div className="truncate font-medium">{device.name ?? device.deviceId}</div>
                    <div className="truncate font-mono text-muted-foreground">{device.deviceId}</div>
                  </div>
                  <MicroButton
                    type="button"
                    variant="outline"
                    onClick={() => remove(device.deviceId)}
                    data-testid="vault-device-remove"
                  >
                    Remove
                  </MicroButton>
                </div>
              ))
            )}
          </div>
        ) : null}

        {note ? (
          <p role="status" data-testid="vault-device-note" className="text-[13px] text-muted-foreground">
            {note}
          </p>
        ) : null}
        {loaded && error ? (
          <AlertText className="flex items-start gap-1.5">
            <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
            {error}
          </AlertText>
        ) : null}
      </div>
    </div>
  );
}

/** One row per paired machine with its automatic-sync state. */
function VaultSyncBlock() {
  const [hosts, setHosts] = useState<VaultSyncHost[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const visible = useVisibleDocument();

  const read = useCallback(() => {
    void getVaultSyncStatus().then(
      (status) => {
        setHosts(status.hosts);
        setError(null);
      },
      (failure: unknown) => setError(describe(failure)),
    );
  }, []);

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
      .then(read, (failure: unknown) => setError(describe(failure)))
      .finally(() => setBusy(false));
  };

  return (
    <div className="space-y-2" data-testid="vault-sync-block">
      <div className="flex items-center justify-between gap-2">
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

      {hosts === null ? (
        <p data-testid="vault-sync-loading" className="py-2 text-[13px] text-muted-foreground">
          Reading sync state...
        </p>
      ) : hosts.length === 0 ? (
        <p data-testid="vault-sync-empty" className="py-2 text-[13px] text-muted-foreground">
          No paired machines. Pair a machine in Settings &gt; Remote and its vault joins automatically.
        </p>
      ) : (
        <div className="divide-y divide-border/40 border-t border-border">
          {hosts.map((host) => {
            const state = describeSyncHost(host);
            return (
              <div
                key={host.hostId}
                data-testid="vault-sync-host"
                data-state={state.kind}
                className="flex items-center gap-2 py-2 text-[13px]"
              >
                <div className="min-w-0 flex-1 truncate font-medium">{host.displayLabel}</div>
                <div
                  data-testid="vault-sync-host-state"
                  className={`max-w-[55%] shrink-0 text-right ${state.kind === "error" ? "text-destructive" : "text-muted-foreground"}`}
                >
                  {state.text}
                </div>
              </div>
            );
          })}
        </div>
      )}

      {error ? <AlertText>{error}</AlertText> : null}
    </div>
  );
}

type SyncHostState = { kind: "synced" | "enrolling" | "offline" | "pending" | "error"; text: string };

/** What one host's row says. A recorded failure outranks reachability: it is what the owner has to act on. */
function describeSyncHost(host: VaultSyncHost): SyncHostState {
  if (host.lastError) return { kind: "error", text: describeSyncErrorCode(host.lastError) };
  if (!host.online) return { kind: "offline", text: "Offline" };
  if (!host.enrolled) return { kind: "enrolling", text: "Enrolling..." };
  if (host.lastSyncAt === null) return { kind: "pending", text: "Waiting for first sync" };
  return { kind: "synced", text: `Synced ${relativeTime(host.lastSyncAt)}` };
}

/**
 * Sync failures are codes, not prose. The two the daemon names itself get plain words; anything
 * else is shown as the code so an unexpected failure stays reportable.
 */
function describeSyncErrorCode(code: string): string {
  switch (code) {
    case "DEVICE_REMOVED":
      return "Sync stopped: this vault removed that machine's device.";
    case "HOST_VAULT_CHANGED":
      return "Sync stopped: that machine has a different vault now.";
    default:
      return code;
  }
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

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
