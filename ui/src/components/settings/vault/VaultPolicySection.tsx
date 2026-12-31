import { useCallback, useEffect, useState } from "react";
import { AlertTriangle, ShieldAlert, ShieldCheck } from "lucide-react";

import { ErrorNote } from "../../ui/ErrorNote";
import { MicroButton } from "../primitives";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import {
  applyVaultPolicy,
  extractVaultError,
  getVaultPolicy,
  getVaultPolicySyncStatus,
  type VaultPolicySyncStatus,
} from "../../../lib/vault";

/** Edits the signed TOML policy and surfaces sync status, concurrent merges, and signer refusals. */
export function VaultPolicySection() {
  const [toml, setToml] = useState("");
  const [integrity, setIntegrity] = useState<string | undefined>(undefined);
  const [syncStatus, setSyncStatus] = useState<VaultPolicySyncStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [saved, setSaved] = useState(false);

  const loadSyncStatus = useCallback(() => {
    void getVaultPolicySyncStatus()
      .then((next) => setSyncStatus(next))
      .catch(() => undefined);
  }, []);

  useEffect(() => {
    let cancelled = false;
    void getVaultPolicy().then(
      (policy) => {
        if (cancelled) return;
        setToml(policy.toml);
        setIntegrity(policy.integrity);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(policyError(failure, "Couldn't load the vault policy."));
        }
      },
    );
    void getVaultPolicySyncStatus()
      .then((next) => {
        if (!cancelled) setSyncStatus(next);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, []);

  const save = () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setSaved(false);
    void applyVaultPolicy(toml)
      .then((policy) => {
        setIntegrity(policy.integrity);
        setSaved(true);
        loadSyncStatus();
      })
      .catch((failure: unknown) =>
        setError(policyError(failure, "Couldn't save the vault policy.")),
      )
      .finally(() => setBusy(false));
  };

  return (
    <div className="space-y-3">
      {integrity ? (
        <div
          role="alert"
          data-testid="vault-policy-integrity"
          className="flex items-start gap-2 rounded-md bg-status-warning-container p-2 text-[13px] text-status-warning-on"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0 flex-1">
            <p className="font-medium">{describeIntegrity(integrity)}</p>
            <p className="mt-0.5">
              Until a valid policy is saved, every request stays on ask.
            </p>
            <details className="mt-1 text-[12px] opacity-90">
              <summary className="w-fit cursor-pointer select-none">Details</summary>
              <p data-testid="error-detail" className="mt-1 whitespace-pre-wrap break-all font-mono">
                {integrity}
              </p>
            </details>
          </div>
        </div>
      ) : null}

      {syncStatus?.lastRefusal ? (
        <div
          role="alert"
          data-testid="vault-policy-refusal"
          className="flex items-start gap-2 rounded-md border border-destructive/40 bg-destructive/10 p-2.5 text-[13px] text-destructive"
        >
          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0 flex-1">
            <p className="font-medium">
              {syncStatus.lastRefusal.plainMessage ||
                "Refused an incoming policy update."}
            </p>
            <details className="mt-1 text-[12px] opacity-90">
              <summary className="w-fit cursor-pointer select-none">Details</summary>
              <p data-testid="error-detail" className="mt-1 whitespace-pre-wrap break-all font-mono">
                {`Signer: ${syncStatus.lastRefusal.signerDeviceId} (${syncStatus.lastRefusal.code})`}
              </p>
            </details>
          </div>
        </div>
      ) : null}

      {syncStatus?.lastMerge ? (
        <div
          role="status"
          data-testid="vault-policy-merge-notice"
          className="flex items-start gap-2 rounded-md bg-status-warning-container p-2.5 text-[13px] text-status-warning-on"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div className="min-w-0 flex-1 space-y-1">
            <p className="font-medium">
              Concurrent policy edits were merged with stricter rules winning
              {syncStatus.lastMerge.peerDeviceName
                ? ` from ${syncStatus.lastMerge.peerDeviceName}`
                : ""}
              .
            </p>
            {syncStatus.lastMerge.tightenedRules.length > 0 ? (
              <ul
                data-testid="vault-policy-tightened-rules"
                className="list-disc space-y-0.5 pl-4 font-mono text-[12px]"
              >
                {syncStatus.lastMerge.tightenedRules.map((rule) => (
                  <li key={rule} className="break-words">
                    {rule}
                  </li>
                ))}
              </ul>
            ) : null}
          </div>
        </div>
      ) : null}

      {syncStatus ? (
        <div
          data-testid="vault-policy-sync-status"
          className="flex flex-wrap items-center gap-2 rounded-md border border-border/60 bg-panel/40 px-2.5 py-2 text-[12px] text-muted-foreground"
        >
          <ShieldCheck className="size-3.5 shrink-0 text-foreground" aria-hidden />
          <span className="min-w-0 flex-1">
            {syncStatus.status === "synced" || syncStatus.status === "merged"
              ? "Synced across active vault devices. Local session/path rules and internal cloud rules stay on this machine."
              : syncStatus.status === "refused"
                ? "Last incoming policy update was refused because its signer was not an active device."
                : "Portable agent rules sync automatically across your active vault devices once saved."}
          </span>
        </div>
      ) : null}

      <label className="block space-y-1 text-[13px]">
        <span className="text-muted-foreground">Policy TOML</span>
        <textarea
          value={toml}
          onChange={(event) => setToml(event.target.value)}
          data-testid="vault-policy-editor"
          aria-label="Policy TOML"
          rows={10}
          spellCheck={false}
          className="w-full rounded-md border border-input bg-background p-2 font-mono text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        />
      </label>
      <div className="flex flex-wrap items-center justify-end gap-2">
        {saved ? (
          <span role="status" data-testid="vault-policy-saved" className="text-[13px] text-muted-foreground">
            Policy saved.
          </span>
        ) : null}
        <MicroButton
          type="button"
          onClick={save}
          disabled={busy}
          data-testid="vault-policy-save"
          className="px-3"
        >
          {busy ? "Saving..." : "Save policy"}
        </MicroButton>
      </div>
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function describeIntegrity(integrity: string): string {
  switch (integrity) {
    case "bad_signature":
      return "The stored policy failed its signature check.";
    case "malformed_envelope":
      return "The stored policy file is damaged.";
    case "invalid_policy":
      return "The stored policy is not valid.";
    case "rollback":
      return "The stored policy appears older than the last saved version.";
    default:
      return "The stored policy could not be verified.";
  }
}

function policyError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "INVALID_POLICY":
      return {
        text: "Couldn't save the policy because it has a syntax or rule error. Check the policy and try again.",
        detail: errorDetail(failure),
      };
    case "BROKER_UNAVAILABLE":
      return {
        text: "The vault service is not available right now.",
        detail: errorDetail(failure),
      };
    case "VAULT_UNAVAILABLE":
      return {
        text: "The vault needs the desktop app.",
        detail: errorDetail(failure),
      };
    default:
      return plainError(failure, lead);
  }
}
