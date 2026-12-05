import { useEffect, useState } from "react";
import { ShieldCheck } from "lucide-react";

import { Button } from "../../ui/button";
import {
  extractVaultError,
  getVaultAudit,
  verifyVaultAudit,
  type VaultAuditEntry,
  type VaultAuditVerification,
} from "../../../lib/vault";

type VerifyState =
  | { status: "idle" }
  | { status: "ok"; verification: VaultAuditVerification }
  | { status: "failed"; code: string; message: string; seq?: number; reason?: string };

/** Read-only audit trail with an explicit chain verification. */
export function VaultAuditSection() {
  const [entries, setEntries] = useState<VaultAuditEntry[]>([]);
  const [state, setState] = useState<VerifyState>({ status: "idle" });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    void getVaultAudit(50).then(
      (next) => {
        if (!cancelled) setEntries(next);
      },
      (failure: unknown) => {
        if (!cancelled) setError(describe(failure));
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
          const { code, message, details } = extractVaultError(failure);
          const info = details && typeof details === "object" ? (details as Record<string, unknown>) : {};
          const seq = typeof info.seq === "number" ? info.seq : typeof info.errorSeq === "number" ? info.errorSeq : undefined;
          const reason = typeof info.reason === "string" ? info.reason : undefined;
          setState({ status: "failed", code, message, seq, reason });
        },
      )
      .finally(() => setBusy(false));
  };

  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between gap-2">
        <p className="text-[11px] text-muted-foreground" data-testid="vault-audit-count">
          {entries.length === 0 ? "No audit events yet." : `${entries.length} recorded events, newest first.`}
        </p>
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={verify}
          disabled={busy}
          data-testid="vault-audit-verify"
          className="h-7 px-3 text-[11px]"
        >
          <ShieldCheck className="size-3" /> {busy ? "Verifying..." : "Verify chain"}
        </Button>
      </div>

      {state.status === "ok" ? (
        <p
          role="status"
          data-testid="vault-audit-verified"
          className="flex items-center gap-1.5 rounded-md bg-status-success-container p-2 text-[11px] text-status-success-on"
        >
          <ShieldCheck className="size-3.5" aria-hidden />
          Chain intact across {state.verification.entries} events.
        </p>
      ) : null}

      {state.status === "failed" ? (
        <div
          role="alert"
          data-testid="vault-audit-unverified"
          className="rounded-md bg-status-warning-container p-2 text-[11px] text-status-warning-on"
        >
          <p className="font-medium">The audit chain could not be verified ({state.code}).</p>
          <p className="mt-0.5 break-words">{state.message}</p>
          {state.seq !== undefined ? (
            <p data-testid="vault-audit-seq" className="mt-0.5">Broke at event {state.seq}.</p>
          ) : null}
          {state.reason ? (
            <p data-testid="vault-audit-reason" className="mt-0.5 break-words">Reason: {state.reason}</p>
          ) : null}
          <p className="mt-0.5">Treat the ledger as untrusted and rotate affected credentials.</p>
        </div>
      ) : null}

      {entries.length > 0 ? (
        <ol data-testid="vault-audit-list" className="divide-y divide-border/40 border-t border-border">
          {entries.map((entry) => (
            <li key={entry.seq} data-testid="vault-audit-row" className="flex items-baseline gap-2 py-1.5 text-[11px]">
              <span className="w-8 shrink-0 tabular-nums text-muted-foreground">#{entry.seq}</span>
              <span className="min-w-0 flex-1 truncate font-mono">{entry.event}</span>
              <span className="min-w-0 max-w-[45%] truncate text-muted-foreground">
                {entry.principal ?? entry.deviceId ?? ""}
              </span>
            </li>
          ))}
        </ol>
      ) : null}

      {error ? (
        <p role="alert" className="text-[11px] text-destructive">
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
