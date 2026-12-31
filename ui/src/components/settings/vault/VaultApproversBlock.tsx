import { useCallback, useEffect, useState, type ReactNode } from "react";

import {
  acceptVaultApprover,
  dismissVaultApprover,
  extractVaultError,
  listVaultApproverRequests,
  listVaultApprovers,
  onVaultApproverRequests,
  removeVaultApprover,
  type VaultApprover,
  type VaultApproverRequest,
} from "../../../lib/vault";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";
import { Button } from "../../ui/button";
import { ErrorNote } from "../../ui/ErrorNote";
import { SubsectionHeading } from "../primitives";

/** Phones that may answer approvals, and those asking to. */
export function VaultApproversBlock() {
  const [approvers, setApprovers] = useState<VaultApprover[]>([]);
  const [requests, setRequests] = useState<VaultApproverRequest[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const refresh = useCallback(
    () =>
      Promise.all([listVaultApprovers(), listVaultApproverRequests()]).then(([nextApprovers, nextRequests]) => {
        setApprovers(nextApprovers);
        setRequests(nextRequests);
      }),
    [],
  );

  useEffect(() => {
    const unlisten = onVaultApproverRequests(setRequests);
    refresh()
      .catch((failure: unknown) =>
        setError(approverError(failure, tr("Couldn't load phones that can approve.", "승인할 수 있는 휴대폰 목록을 불러오지 못했습니다."))),
      )
      .finally(() => setLoading(false));
    return () => void unlisten.then((stop) => stop());
  }, [refresh]);

  const act = (work: () => Promise<void>, lead: string) => {
    setBusy(true);
    setError(null);
    void work()
      .then(refresh)
      .catch((failure: unknown) => setError(approverError(failure, lead)))
      .finally(() => setBusy(false));
  };

  return (
    <div className="space-y-2" data-testid="vault-approvers-block">
      <SubsectionHeading>Phones that can approve</SubsectionHeading>
      {requests.map((request) => (
        <Row key={request.id} label={request.label} note={`Asks to approve. Its screen must show ${request.code}`}>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={busy}
            onClick={() =>
              act(
                () => dismissVaultApprover(request.id),
                tr("Couldn't dismiss that phone request.", "휴대폰 승인 요청을 닫지 못했습니다."),
              )
            }
          >
            Dismiss
          </Button>
          <Button
            type="button"
            size="sm"
            disabled={busy}
            onClick={() =>
              act(
                () => acceptVaultApprover(request.id),
                tr("Couldn't accept that phone.", "휴대폰을 승인하지 못했습니다."),
              )
            }
            data-testid="vault-approver-accept"
          >
            Accept
          </Button>
        </Row>
      ))}
      {approvers.map((approver) => (
        <Row key={approver.id} label={approver.label}>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={busy}
            onClick={() =>
              act(
                () => removeVaultApprover(approver.id),
                tr("Couldn't remove that phone.", "휴대폰을 제거하지 못했습니다."),
              )
            }
            data-testid="vault-approver-remove"
          >
            Remove
          </Button>
        </Row>
      ))}
      {loading ? (
        <p className="text-[13px] text-muted-foreground">Loading phones...</p>
      ) : !requests.length && !approvers.length ? (
        <p className="text-[13px] text-muted-foreground">
          None yet. Set one up from the Ferryx mobile app when a request is waiting.
        </p>
      ) : null}
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function approverError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "APPROVER_NOT_FOUND":
      return {
        text: tr("This phone is not accepted on the computer yet.", "이 휴대폰은 아직 컴퓨터에서 승인되지 않았습니다."),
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

function Row({ label, note, children }: { label: string; note?: string; children: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center gap-2 rounded-md border border-border px-3 py-2 text-[13px]">
      <div className="min-w-0 flex-1">
        <p className="truncate font-medium">{label}</p>
        {note ? <p className="text-muted-foreground">{note}</p> : null}
      </div>
      {children}
    </div>
  );
}
