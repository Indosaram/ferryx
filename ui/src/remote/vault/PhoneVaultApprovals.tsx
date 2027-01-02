import { useCallback, useMemo, useState } from "react";

import { VaultApprovalCard } from "../../components/VaultApprovalCard";
import { Button } from "../../components/ui/button";
import { ErrorNote } from "../../components/ui/ErrorNote";
import { errorDetail, type PlainError } from "../../lib/userFacingError";
import { describeVaultError } from "../../lib/vault";
import type { HostRequest } from "../headlessBrowserApi";
import { phoneVaultApprovals, readPhoneApprover, requestPhoneApprover } from "./phoneApproverApi";

/** Asks the connected computer to let this phone approve, and shows the code to compare there. */
export function PhoneApproverSetup({ request, hostLabel }: { request: HostRequest; hostLabel: string }) {
  const [code, setCode] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const ask = () => {
    setBusy(true);
    setError(null);
    void requestPhoneApprover(request, navigator.platform || "Phone")
      .then(
        (answer) => setCode(answer.code),
        (failure: unknown) => setError({ text: describeVaultError(failure), detail: errorDetail(failure) }),
      )
      .finally(() => setBusy(false));
  };

  return (
    <div data-testid="phone-approver-setup" className="mt-2 space-y-2 text-[13px]">
      {code ? (
        <p>
          On {hostLabel}, open Settings &gt; Vault &gt; Approvals and accept the phone that shows{" "}
          <span data-testid="phone-approver-code" className="font-mono font-medium">
            {code}
          </span>
          .
        </p>
      ) : (
        <>
          <p>To approve from this phone, {hostLabel} has to accept it once.</p>
          <Button type="button" size="sm" disabled={busy} onClick={ask} data-testid="phone-approver-ask" className="h-11">
            Set up this phone
          </Button>
        </>
      )}
      <ErrorNote error={error} />
    </div>
  );
}

/** The connected computer's vault requests, answered from this phone. */
export function PhoneVaultApprovals({ request, hostLabel }: { request: HostRequest; hostLabel: string }) {
  const [accepted, setAccepted] = useState(false);
  const onApprovers = useCallback((ids: string[]) => {
    const own = readPhoneApprover();
    setAccepted(own !== null && ids.includes(own.id));
  }, []);
  const source = useMemo(
    () => phoneVaultApprovals(request, hostLabel, onApprovers),
    [request, hostLabel, onApprovers],
  );
  return (
    <VaultApprovalCard
      source={source}
      approveBlocker={accepted ? undefined : <PhoneApproverSetup request={request} hostLabel={hostLabel} />}
    />
  );
}
