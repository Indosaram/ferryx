import { useEffect, useState } from "react";
import { Fingerprint, ShieldAlert } from "lucide-react";

import { Button } from "../../ui/button";
import {
  beginPairedVaultJoin,
  cancelVaultJoin,
  confirmPairedVaultJoin,
  extractVaultError,
  formatSasCode,
  listVaultPairedJoinHosts,
  type VaultJoinStart,
  type VaultPairedJoinHost,
} from "../../../lib/vault";

/**
 * In-app joining-device flow for already paired machine hosts.
 *
 * The renderer never receives a paired-host machine bearer. Begin/confirm go through daemon
 * owner IPC ops that proxy over `paired_host::client::host_secure_request`, which captures the
 * bearer inside the daemon process.
 */
export function VaultJoinDevicePanel() {
  const [pending, setPending] = useState<VaultJoinStart | null>(null);
  const [pendingHostId, setPendingHostId] = useState<string | null>(null);
  const [hosts, setHosts] = useState<VaultPairedJoinHost[]>([]);
  const [selectedHostId, setSelectedHostId] = useState("");
  const [deviceName, setDeviceName] = useState("This Mac");
  const [typedSas, setTypedSas] = useState("");
  const [sasConfirmed, setSasConfirmed] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [loaded, setLoaded] = useState(false);

  const refresh = () => {
    setError(null);
    setBusy(true);
    void listVaultPairedJoinHosts().then(
      (value) => {
        setPending(value.pending);
        setHosts(value.hosts);
        setSelectedHostId((prev) => prev || value.hosts[0]?.hostId || "");
        setPendingHostId(value.pending?.hostId ?? null);
        setBusy(false);
        setLoaded(true);
      },
      (failure: unknown) => {
        setError(describe(failure));
        setBusy(false);
        setLoaded(true);
      },
    );
  };

  useEffect(() => {
    refresh();
  }, []);

  const begin = () => {
    if (!selectedHostId) return;
    setError(null);
    setNote(null);
    setBusy(true);
    void beginPairedVaultJoin(selectedHostId, deviceName.trim() || "This device").then(
      (value) => {
        setPending({ deviceId: value.deviceId, name: value.name, sasCode: value.sasCode });
        setPendingHostId(value.hostId);
        setTypedSas("");
        setSasConfirmed(false);
        setBusy(false);
      },
      (failure: unknown) => {
        setError(describe(failure));
        setBusy(false);
      },
    );
  };

  const confirm = () => {
    if (!pendingHostId) {
      setError("Pending join host is unknown. Cancel and start again from a paired host.");
      return;
    }
    setError(null);
    setNote(null);
    setBusy(true);
    void confirmPairedVaultJoin(pendingHostId, typedSas).then(
      (outcome) => {
        setPending(null);
        setPendingHostId(null);
        setTypedSas("");
        setSasConfirmed(false);
        setBusy(false);
        setNote(
          `Joined ${outcome.hostDeviceId}. Pulled ${outcome.pulledItems} item(s) in ${outcome.pushedBatches} push batch(es).`,
        );
        refresh();
      },
      (failure: unknown) => {
        setError(describe(failure));
        setBusy(false);
        refresh();
      },
    );
  };

  const cancel = () => {
    setError(null);
    setNote(null);
    setBusy(true);
    void cancelVaultJoin().then(
      () => {
        setPending(null);
        setPendingHostId(null);
        setTypedSas("");
        setSasConfirmed(false);
        setBusy(false);
      },
      (failure: unknown) => {
        setError(describe(failure));
        setBusy(false);
      },
    );
  };

  if (!loaded) {
    return (
      <p data-testid="vault-join-loading" className="text-[11px] text-muted-foreground">
        Checking for paired hosts and pending joins...
      </p>
    );
  }

  if (!pending) {
    return (
      <div className="space-y-2" data-testid="vault-join-begin">
        <p className="text-[11px] text-muted-foreground">
          Start an in-app join against an already paired machine host. The host machine token stays
          in the daemon secure transport and never reaches this window.
        </p>
        {hosts.length > 0 ? (
          <>
            <label className="block text-[11px]">
              <span className="text-muted-foreground">Paired host</span>
              <select
                value={selectedHostId}
                onChange={(e) => setSelectedHostId(e.target.value)}
                className="mt-0.5 w-full rounded border border-border px-2 py-1 text-[11px]"
                data-testid="vault-join-host"
              >
                {hosts.map((host) => (
                  <option key={host.hostId} value={host.hostId}>
                    {host.displayLabel} ({host.status})
                  </option>
                ))}
              </select>
            </label>
            <label className="block text-[11px]">
              <span className="text-muted-foreground">Device name</span>
              <input
                value={deviceName}
                onChange={(e) => setDeviceName(e.target.value)}
                className="mt-0.5 w-full rounded border border-border px-2 py-1 text-[11px]"
                data-testid="vault-join-device-name"
              />
            </label>
            <div className="flex gap-2">
              <Button type="button" size="sm" disabled={busy || !selectedHostId} onClick={begin} data-testid="vault-join-begin-btn" className="h-7 px-2 text-[11px]">
                Begin join
              </Button>
              <Button type="button" variant="outline" size="sm" disabled={busy} onClick={refresh} data-testid="vault-join-refresh" className="h-7 px-2 text-[11px]">
                Refresh
              </Button>
            </div>
          </>
        ) : (
          <div className="space-y-2">
            <p className="text-[11px] text-muted-foreground">
              No machine-scoped paired hosts available. Pair a host first, or use CLI: <code className="font-mono">ferryx-cli vault join begin --host &lt;base-url&gt; --token-stdin</code> with the machine bearer piped on stdin.
            </p>
            <Button type="button" variant="outline" size="sm" disabled={busy} onClick={refresh} data-testid="vault-join-refresh" className="h-7 px-2 text-[11px]">
              Refresh
            </Button>
          </div>
        )}
        {note ? <p role="status" className="text-[11px] text-muted-foreground">{note}</p> : null}
        {error ? <Failure message={error} /> : null}
      </div>
    );
  }

  return (
    <div className="space-y-2 rounded-md border border-border p-2 text-[11px]" data-testid="vault-join-pending">
      <p className="flex items-center gap-1.5 font-medium">
        <Fingerprint className="size-3.5" aria-hidden />
        Joining {pending.name}
      </p>
      <p className="text-muted-foreground">
        This device computed the code below. Compare it with the code shown on the host screen.
      </p>
      <p data-testid="vault-join-code" className="font-mono text-[13px] tabular-nums">
        {formatSasCode(pending.sasCode)}
      </p>
      <label className="block">
        <span className="text-muted-foreground">Code shown on the host</span>
        <input
          type="text"
          inputMode="numeric"
          autoComplete="off"
          value={typedSas}
          onChange={(e) => setTypedSas(e.target.value)}
          placeholder="123-456"
          data-testid="vault-join-typed-sas"
          className="mt-0.5 w-28 rounded border border-border px-2 py-1 font-mono text-[12px] tabular-nums"
        />
      </label>
      <label className="flex items-start gap-2">
        <input
          type="checkbox"
          checked={sasConfirmed}
          onChange={(e) => setSasConfirmed(e.target.checked)}
          data-testid="vault-join-sas-confirm"
          className="mt-0.5"
        />
        <span>Codes match on both screens</span>
      </label>
      <div className="flex justify-end gap-2">
        <Button type="button" variant="outline" size="sm" disabled={busy} onClick={cancel} data-testid="vault-join-cancel" className="h-7 px-2 text-[11px]">
          Cancel
        </Button>
        <Button type="button" size="sm" disabled={busy || !sasConfirmed || !typedSas.trim() || !pendingHostId} onClick={confirm} data-testid="vault-join-confirm" className="h-7 px-2 text-[11px]">
          Confirm join
        </Button>
      </div>
      {!pendingHostId ? (
        <p className="text-[11px] text-amber-600">Pending join host metadata missing; cancel and restart join from a paired host.</p>
      ) : null}
      {error ? <Failure message={error} /> : null}
    </div>
  );
}

function Failure({ message }: { message: string }) {
  return (
    <p role="alert" className="flex items-start gap-1.5 text-destructive">
      <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
      {message}
    </p>
  );
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
