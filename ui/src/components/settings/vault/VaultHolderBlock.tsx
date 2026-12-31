import { useEffect, useState } from "react";

import { ErrorNote } from "../../ui/ErrorNote";
import { SubsectionHeading } from "../primitives";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import { extractVaultError, getVaultHolder, setVaultHolder, type VaultHolderStatus } from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";

/** Chooses which machine's vault the agents on this machine use. */
export function VaultHolderBlock() {
  const [status, setStatus] = useState<VaultHolderStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    let cancelled = false;
    void getVaultHolder().then(
      (next) => {
        if (!cancelled) setStatus(next);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(
            holderError(
              failure,
              tr("Couldn't load which computer's vault is used.", "사용 중인 보관함 컴퓨터 정보를 불러오지 못했습니다."),
            ),
          );
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const choose = (hostId: string | null) => {
    setBusy(true);
    setError(null);
    void setVaultHolder(hostId)
      .then(setStatus, (failure: unknown) =>
        setError(
          holderError(
            failure,
            tr("Couldn't change which computer's vault is used.", "사용할 보관함 컴퓨터를 변경하지 못했습니다."),
          ),
        ),
      )
      .finally(() => setBusy(false));
  };

  const unknown = status?.hostId && !status.hosts.some((host) => host.hostId === status.hostId);

  return (
    <div className="space-y-2" data-testid="vault-holder-block">
      <SubsectionHeading>Vault used by agents on this machine</SubsectionHeading>
      {status ? (
        <select
          value={status.hostId ?? ""}
          disabled={busy}
          onChange={(event) => choose(event.target.value || null)}
          data-testid="vault-holder-select"
          aria-label="Vault used by agents on this machine"
          className="h-8 w-full rounded-md border border-input bg-background px-2 text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <option value="">This machine</option>
          {unknown ? <option value={status.hostId ?? ""}>{status.hostId} (not paired)</option> : null}
          {status.hosts.map((host) => (
            <option key={host.hostId} value={host.hostId}>
              {host.displayLabel}
              {host.online ? "" : " (offline)"}
            </option>
          ))}
        </select>
      ) : !error ? (
        <p className="text-[13px] text-muted-foreground">Loading...</p>
      ) : null}
      <p className="text-[13px] text-muted-foreground">
        {status?.hostId
          ? "Requests are approved and carried out on that machine. This machine keeps no copy of its items."
          : "Pick a paired machine to approve requests there, for example when this one has no screen."}
      </p>
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function holderError(failure: unknown, lead: string): PlainError {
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
