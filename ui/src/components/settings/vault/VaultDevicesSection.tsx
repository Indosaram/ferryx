import { useEffect, useState } from "react";
import { Fingerprint, ShieldAlert } from "lucide-react";

import { Button } from "../../ui/button";
import {
  approveVaultDeviceJoin,
  extractVaultError,
  formatSasCode,
  listVaultDeviceJoins,
  listVaultDevices,
  removeVaultDevice,
  type VaultDevice,
  type VaultDeviceJoin,
} from "../../../lib/vault";

/** Paired devices plus pending joins. A join is never approved before both codes match. */
export function VaultDevicesSection() {
  const [devices, setDevices] = useState<VaultDevice[]>([]);
  const [joins, setJoins] = useState<VaultDeviceJoin[]>([]);
  const [sasConfirmed, setSasConfirmed] = useState<Record<string, boolean>>({});
  const [typedSas, setTypedSas] = useState<Record<string, string>>({});
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);

  const load = () => {
    setError(null);
    setLoaded(false);
    void Promise.all([listVaultDevices(), listVaultDeviceJoins()]).then(
      ([nextDevices, nextJoins]) => {
        setDevices(nextDevices);
        setJoins(nextJoins);
        setLoaded(true);
      },
      (failure: unknown) => setError(describe(failure)),
    );
  };

  useEffect(() => {
    let cancelled = false;
    void Promise.all([listVaultDevices(), listVaultDeviceJoins()]).then(
      ([nextDevices, nextJoins]) => {
        if (cancelled) return;
        setDevices(nextDevices);
        setJoins(nextJoins);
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

  const approveJoin = (deviceId: string) => {
    const sasCode = typedSas[deviceId] ?? "";
    setError(null);
    void approveVaultDeviceJoin(deviceId, sasCode).then(
      (device) => {
        setJoins((prev) => prev.filter((item) => item.deviceId !== deviceId));
        setDevices((prev) => [...prev.filter((item) => item.deviceId !== device.deviceId), device]);
      },
      (failure: unknown) => setError(describe(failure)),
    );
  };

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
    <div className="space-y-3">
      {!loaded ? (
        <div data-testid="vault-devices-unloaded" className="flex items-start gap-2 text-[11px] text-destructive">
          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0">
            {error ? <p role="alert" className="break-words">{error}</p> : <p>Reading paired devices...</p>}
            {error ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={load}
                data-testid="vault-devices-retry"
                className="mt-1 h-7 px-2 text-[11px]"
              >
                Try again
              </Button>
            ) : null}
          </div>
        </div>
      ) : null}

      {joins.length > 0 ? (
        <div className="space-y-2" data-testid="vault-device-joins">
          {joins.map((join) => (
            <div key={join.deviceId} className="rounded-md border border-border p-2 text-[11px]">
              <p className="flex items-center gap-1.5 font-medium">
                <Fingerprint className="size-3.5" aria-hidden />
                {join.name ?? join.deviceId} wants to join this vault
              </p>
              <p className="mt-1 text-muted-foreground">Confirm the same code appears on both screens:</p>
              <p data-testid="vault-sas-code" className="mt-0.5 font-mono text-[13px] tabular-nums">
                {formatSasCode(join.sasCode)}
              </p>
              <label className="mt-1.5 block">
                <span className="text-muted-foreground">Code shown on the other device</span>
                <input
                  type="text"
                  inputMode="numeric"
                  autoComplete="off"
                  value={typedSas[join.deviceId] ?? ""}
                  onChange={(event) =>
                    setTypedSas((prev) => ({ ...prev, [join.deviceId]: event.target.value }))
                  }
                  placeholder="123-456"
                  data-testid="vault-sas-typed"
                  className="mt-0.5 w-24 rounded border border-border px-2 py-1 font-mono text-[12px] tabular-nums"
                />
              </label>
              <label className="mt-1.5 flex items-start gap-2">
                <input
                  type="checkbox"
                  checked={sasConfirmed[join.deviceId] === true}
                  onChange={(event) =>
                    setSasConfirmed((prev) => ({ ...prev, [join.deviceId]: event.target.checked }))
                  }
                  data-testid="vault-sas-confirm"
                  className="mt-0.5"
                />
                <span>Codes match on both screens</span>
              </label>
              <div className="mt-2 flex justify-end">
                <Button
                  type="button"
                  size="sm"
                  disabled={
                    sasConfirmed[join.deviceId] !== true ||
                    !(typedSas[join.deviceId] ?? "").trim()
                  }
                  onClick={() => approveJoin(join.deviceId)}
                  data-testid="vault-join-approve"
                  className="h-7 px-3 text-[11px]"
                >
                  Approve device
                </Button>
              </div>
            </div>
          ))}
        </div>
      ) : null}

      {loaded ? (
        <div className="divide-y divide-border/40 border-t border-border">
          {devices.length === 0 ? (
            <p data-testid="vault-devices-empty" className="py-3 text-center text-[11px] text-muted-foreground">
              No other devices paired.
            </p>
          ) : (
            devices.map((device) => (
              <div key={device.deviceId} data-testid="vault-device-row" className="flex items-center gap-2 py-2 text-[11px]">
                <div className="min-w-0 flex-1">
                  <div className="truncate font-medium">{device.name ?? device.deviceId}</div>
                  <div className="truncate font-mono text-muted-foreground">{device.deviceId}</div>
                </div>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => remove(device.deviceId)}
                  data-testid="vault-device-remove"
                  className="h-7 px-2 text-[11px]"
                >
                  Remove
                </Button>
              </div>
            ))
          )}
        </div>
      ) : null}

      {note ? (
        <p role="status" data-testid="vault-device-note" className="text-[11px] text-muted-foreground">
          {note}
        </p>
      ) : null}
      {loaded && error ? (
        <p role="alert" className="flex items-start gap-1.5 text-[11px] text-destructive">
          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          {error}
        </p>
      ) : null}
    </div>
  );
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
