import { useCallback, useEffect, useState, type ReactNode } from "react";

import {
  acceptVaultApprover,
  describeVaultError,
  dismissVaultApprover,
  listVaultApproverRequests,
  listVaultApprovers,
  onVaultApproverRequests,
  removeVaultApprover,
  type VaultApprover,
  type VaultApproverRequest,
} from "../../../lib/vault";
import { Button } from "../../ui/button";
import { AlertText, SubsectionHeading } from "../primitives";

/** Phones that may answer approvals, and those asking to. */
export function VaultApproversBlock() {
  const [approvers, setApprovers] = useState<VaultApprover[]>([]);
  const [requests, setRequests] = useState<VaultApproverRequest[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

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
      .catch((failure: unknown) => setError(describeVaultError(failure)))
      .finally(() => setLoading(false));
    return () => void unlisten.then((stop) => stop());
  }, [refresh]);

  const act = (work: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    void work()
      .then(refresh)
      .catch((failure: unknown) => setError(describeVaultError(failure)))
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
            onClick={() => act(() => dismissVaultApprover(request.id))}
          >
            Dismiss
          </Button>
          <Button
            type="button"
            size="sm"
            disabled={busy}
            onClick={() => act(() => acceptVaultApprover(request.id))}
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
            onClick={() => act(() => removeVaultApprover(approver.id))}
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
      {error ? <AlertText>{error}</AlertText> : null}
    </div>
  );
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
