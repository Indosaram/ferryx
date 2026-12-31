import { useCallback, useEffect, useState } from "react";

import { ErrorNote } from "../../ui/ErrorNote";
import { Input } from "../../ui/input";
import { MicroButton, SubsectionHeading } from "../primitives";
import { VaultApproversBlock } from "./VaultApproversBlock";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import {
  createVaultGrant,
  describeRequester,
  extractVaultError,
  listVaultGrants,
  listVaultMachines,
  listVaultSecrets,
  revokeVaultGrant,
  type VaultGrant,
  type VaultMachineNames,
  type VaultPurpose,
  type VaultSecretSummary,
} from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";

const DURATIONS = [
  { seconds: 3600, label: "1 hour" },
  { seconds: 28_800, label: "8 hours" },
  { seconds: 86_400, label: "24 hours" },
] as const;

const SELECT_CLASS =
  "h-8 w-full rounded-md border border-input bg-background px-2 text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

/** Approvals that cover later uses: approve ahead of a task, see what is left, take it back. */
export function VaultGrantsSection() {
  const [grants, setGrants] = useState<VaultGrant[] | null>(null);
  const [items, setItems] = useState<VaultSecretSummary[]>([]);
  const [machines, setMachines] = useState<VaultMachineNames>({});
  const [itemId, setItemId] = useState("");
  const [principal, setPrincipal] = useState("");
  const [ttlSecs, setTtlSecs] = useState<number>(DURATIONS[0].seconds);
  const [maxUses, setMaxUses] = useState("20");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const load = useCallback(
    () =>
      listVaultGrants().then(setGrants, (failure: unknown) =>
        setError(grantError(failure, tr("Couldn't load active approvals.", "활성 승인 목록을 불러오지 못했습니다."))),
      ),
    [],
  );

  useEffect(() => {
    void load();
    // Only names the requester; without it the row still says "a paired machine".
    void listVaultMachines().then(setMachines, () => undefined);
    void listVaultSecrets().then(setItems, (failure: unknown) =>
      setError(grantError(failure, tr("Couldn't load vault items.", "보관함 항목을 불러오지 못했습니다."))),
    );
  }, [load]);

  const uses = Number(maxUses);
  const complete = itemId && principal.trim() && Number.isInteger(uses) && uses > 0;

  const create = () => {
    if (busy || !complete) return;
    setBusy(true);
    setError(null);
    void createVaultGrant({ itemId, principal: principal.trim(), limits: { ttlSecs, maxUses: uses } })
      .then(load, (failure: unknown) =>
        setError(grantError(failure, tr("Couldn't save that approval.", "승인을 저장하지 못했습니다."))),
      )
      .finally(() => setBusy(false));
  };

  const revoke = (id: string) => {
    setError(null);
    void revokeVaultGrant(id).then(load, (failure: unknown) =>
      setError(grantError(failure, tr("Couldn't revoke that approval.", "승인을 취소하지 못했습니다."))),
    );
  };

  return (
    <div className="space-y-5">
      <div className="space-y-2">
        <SubsectionHeading>Active approvals</SubsectionHeading>
        <div className="divide-y divide-border/40 border-t border-border">
          {grants === null && !error ? (
            <p data-testid="vault-grants-loading" className="py-3 text-center text-[13px] text-muted-foreground">
              Loading approvals...
            </p>
          ) : null}
          {grants?.length === 0 ? (
            <p data-testid="vault-grants-empty" className="py-3 text-center text-[13px] text-muted-foreground">
              No standing approvals. Agents ask each time.
            </p>
          ) : null}
          {grants?.map((grant) => (
            <div key={grant.id} data-testid="vault-grant-row" className="flex flex-wrap items-center gap-2 py-2 text-[13px]">
              <div className="min-w-0 flex-1">
                <div className="truncate font-medium">
                  {items.find((item) => item.id === grant.itemId)?.title ?? grant.itemId}
                </div>
                <div className="break-words text-muted-foreground">
                  {describeRequester(grant.principal, machines)} · {describeUse(grant.purpose)}
                </div>
                <div className="break-all font-mono text-[12px] text-muted-foreground">{grant.principal}</div>
                <div className="text-muted-foreground">
                  {grant.usesLeft} uses left · until {new Date(grant.expiresAt * 1000).toLocaleString("en-US")}
                </div>
              </div>
              <MicroButton
                type="button"
                variant="outline"
                onClick={() => revoke(grant.id)}
                data-testid="vault-grant-revoke"
              >
                Revoke
              </MicroButton>
            </div>
          ))}
        </div>
      </div>

      <VaultApproversBlock />

      <div className="space-y-2">
        <SubsectionHeading>Approve ahead of time</SubsectionHeading>
        <p className="text-[13px] text-muted-foreground">
          Lets an agent send one item to the hosts set on that item without asking each time.
        </p>
        <div className="grid gap-2 sm:grid-cols-2">
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Item</span>
            <select
              value={itemId}
              onChange={(event) => setItemId(event.target.value)}
              data-testid="vault-grant-item"
              className={SELECT_CLASS}
            >
              <option value="">Choose an item</option>
              {items.map((item) => (
                <option key={item.id} value={item.id}>
                  {item.title}
                </option>
              ))}
            </select>
          </label>
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Agent</span>
            <Input
              value={principal}
              onChange={(event) => setPrincipal(event.target.value)}
              data-testid="vault-grant-principal"
              placeholder="ferryx-supervisor:*"
              spellCheck={false}
              className="h-8 font-mono text-[13px]"
            />
          </label>
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">For</span>
            <select
              value={ttlSecs}
              onChange={(event) => setTtlSecs(Number(event.target.value))}
              data-testid="vault-grant-ttl"
              className={SELECT_CLASS}
            >
              {DURATIONS.map((option) => (
                <option key={option.seconds} value={option.seconds}>
                  {option.label}
                </option>
              ))}
            </select>
          </label>
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Uses</span>
            <Input
              type="number"
              min={1}
              value={maxUses}
              onChange={(event) => setMaxUses(event.target.value)}
              data-testid="vault-grant-uses"
              className="h-8 text-[13px]"
            />
          </label>
        </div>
        <div className="flex justify-end">
          <MicroButton type="button" onClick={create} disabled={busy || !complete} data-testid="vault-grant-create">
            {busy ? "Confirming..." : "Approve"}
          </MicroButton>
        </div>
      </div>

      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function grantError(failure: unknown, lead: string): PlainError {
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

function describeUse(purpose: VaultPurpose): string {
  switch (purpose.kind) {
    case "exec":
      return `runs ${purpose.programPath}`;
    case "http":
      return `sends to ${purpose.hostAllow.join(", ")}`;
    case "browser_fill":
      return `fills ${purpose.origin}`;
    case "ssh_askpass":
      return `SSH to ${purpose.host}`;
  }
}
