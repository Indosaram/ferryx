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
import { tr } from "../../../mail/app/i18n/language";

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
          setError(policyError(failure, tr("Couldn't load the vault policy.", "보관함 정책을 불러오지 못했습니다.")));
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
        setError(policyError(failure, tr("Couldn't save the vault policy.", "보관함 정책을 저장하지 못했습니다."))),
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
              {tr(
                "Until a valid policy is saved, every request stays on ask.",
                "올바른 정책을 저장할 때까지 모든 요청은 매번 확인합니다.",
              )}
            </p>
            <details className="mt-1 text-[12px] opacity-90">
              <summary className="w-fit cursor-pointer select-none">{tr("Details", "자세히")}</summary>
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
                tr("Refused an incoming policy update.", "들어온 정책 업데이트를 거부했습니다.")}
            </p>
            <details className="mt-1 text-[12px] opacity-90">
              <summary className="w-fit cursor-pointer select-none">{tr("Details", "자세히")}</summary>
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
      return tr("The stored policy failed its signature check.", "저장된 정책의 서명 확인에 실패했습니다.");
    case "malformed_envelope":
      return tr("The stored policy file is damaged.", "저장된 정책 파일이 손상되었습니다.");
    case "invalid_policy":
      return tr("The stored policy is not valid.", "저장된 정책이 올바르지 않습니다.");
    case "rollback":
      return tr(
        "The stored policy appears older than the last saved version.",
        "저장된 정책이 마지막으로 저장한 버전보다 이전 버전으로 보입니다.",
      );
    default:
      return tr("The stored policy could not be verified.", "저장된 정책을 확인할 수 없습니다.");
  }
}

function policyError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "INVALID_POLICY":
      return {
        text: tr(
          "Couldn't save the policy because it has a syntax or rule error. Check the policy and try again.",
          "구문 또는 규칙 오류 때문에 정책을 저장하지 못했습니다. 정책을 확인하고 다시 시도하세요.",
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
