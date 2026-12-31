import { useEffect, useState } from "react";
import { ShieldCheck } from "lucide-react";

import { ErrorNote } from "../../ui/ErrorNote";
import { MicroButton } from "../primitives";
import { errorDetail, plainError, userFacingError, type PlainError } from "../../../lib/userFacingError";
import {
  extractVaultError,
  getVaultAudit,
  verifyVaultAudit,
  type VaultAuditEntry,
  type VaultAuditVerification,
} from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";

type VerifyState =
  | { status: "idle" }
  | { status: "ok"; verification: VaultAuditVerification }
  | { status: "failed"; text: string; detail: string | null; seq?: number };

/** Read-only audit trail with an explicit chain verification. */
export function VaultAuditSection() {
  const [entries, setEntries] = useState<VaultAuditEntry[]>([]);
  const [state, setState] = useState<VerifyState>({ status: "idle" });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    let cancelled = false;
    void getVaultAudit(50).then(
      (next) => {
        if (!cancelled) setEntries(next);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(auditError(failure, tr("Couldn't load the audit log.", "감사 기록을 불러오지 못했습니다.")));
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const verify = () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void verifyVaultAudit()
      .then(
        (verification) => setState({ status: "ok", verification }),
        (failure: unknown) => {
          // A failed walk is either a tampered chain or an unreachable broker; both mean the
          // ledger cannot be trusted right now, so neither is reported as intact.
          const { code, details } = extractVaultError(failure);
          const info = details && typeof details === "object" ? (details as Record<string, unknown>) : {};
          const seq = typeof info.seq === "number" ? info.seq : typeof info.errorSeq === "number" ? info.errorSeq : undefined;
          const reason = typeof info.reason === "string" ? info.reason : undefined;
          const baseDetail = errorDetail(failure);
          const detailParts = [
            baseDetail,
            reason && (!baseDetail || !baseDetail.includes(reason)) ? reason : null,
          ].filter(Boolean);
          const text = verifyFailureText(code, failure);
          setState({ status: "failed", text, detail: detailParts.join("\n") || null, seq });
        },
      )
      .finally(() => setBusy(false));
  };

  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between gap-2">
        <p className="text-[13px] text-muted-foreground" data-testid="vault-audit-count">
          {entries.length === 0 ? "No audit events yet." : `${entries.length} recorded events, newest first.`}
        </p>
        <MicroButton
          type="button"
          variant="outline"
          onClick={verify}
          disabled={busy}
          data-testid="vault-audit-verify"
          className="px-3"
        >
          <ShieldCheck className="size-3" /> {busy ? "Verifying..." : "Verify chain"}
        </MicroButton>
      </div>

      {state.status === "ok" ? (
        <p
          role="status"
          data-testid="vault-audit-verified"
          className="flex items-center gap-1.5 rounded-md bg-status-success-container p-2 text-[13px] text-status-success-on"
        >
          <ShieldCheck className="size-3.5" aria-hidden />
          Chain intact across {state.verification.entries} events.
        </p>
      ) : null}

      {state.status === "failed" ? (
        <div
          role="alert"
          data-testid="vault-audit-unverified"
          className="rounded-md bg-status-warning-container p-2 text-[13px] text-status-warning-on"
        >
          <p className="font-medium">{state.text}</p>
          {state.seq !== undefined ? (
            <p data-testid="vault-audit-seq" className="mt-0.5">
              {tr(`Broke at event ${state.seq}.`, `${state.seq}번 이벤트에서 체인이 끊겼습니다.`)}
            </p>
          ) : null}
          <p className="mt-0.5">
            {tr(
              "Treat the audit log as untrusted and rotate affected secrets.",
              "감사 기록을 신뢰할 수 없으므로 관련 비밀 값을 교체하세요.",
            )}
          </p>
          {state.detail ? (
            <details className="mt-1 text-[12px] opacity-90">
              <summary className="w-fit cursor-pointer select-none">{tr("Details", "자세히")}</summary>
              <p data-testid="error-detail" className="mt-1 whitespace-pre-wrap break-all font-mono">
                {state.detail}
              </p>
            </details>
          ) : null}
        </div>
      ) : null}

      {entries.length > 0 ? (
        <ol data-testid="vault-audit-list" className="divide-y divide-border/40 border-t border-border">
          {entries.map((entry) => (
            <li key={entry.seq} data-testid="vault-audit-row" className="flex items-baseline gap-2 py-1.5 text-[13px]">
              <span className="w-8 shrink-0 tabular-nums text-muted-foreground">#{entry.seq}</span>
              <span className="min-w-0 flex-1 truncate font-mono">{entry.event}</span>
              <span className="min-w-0 max-w-[45%] truncate text-muted-foreground">
                {entry.principal ?? entry.deviceId ?? ""}
              </span>
            </li>
          ))}
        </ol>
      ) : null}

      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function verifyFailureText(code: string, failure: unknown): string {
  switch (code) {
    case "AUDIT_TAMPER":
      return tr(
        "The audit chain could not be verified because a record does not match.",
        "기록이 일치하지 않아 감사 체인을 확인하지 못했습니다.",
      );
    case "BROKER_UNAVAILABLE":
      return tr(
        "The audit chain could not be verified because the vault service is not available right now.",
        "지금은 보관함 서비스를 사용할 수 없어 감사 체인을 확인하지 못했습니다.",
      );
    case "VAULT_UNAVAILABLE":
      return tr(
        "The audit chain could not be verified because the vault needs the desktop app.",
        "보관함에는 데스크톱 앱이 필요해 감사 체인을 확인하지 못했습니다.",
      );
    default:
      return userFacingError(failure, {
        lead: tr("The audit chain could not be verified.", "감사 체인을 확인하지 못했습니다."),
      });
  }
}

function auditError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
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
