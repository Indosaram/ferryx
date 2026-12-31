import { useEffect, useState, type ReactNode } from "react";
import { AlertTriangle, Monitor, ShieldQuestion } from "lucide-react";

import {
  decideVaultApproval,
  describeRequester,
  extractVaultError,
  fulfillVaultNeed,
  listVaultApprovals,
  listVaultMachines,
  listVaultSecrets,
  onVaultApprovals,
  type VaultApproval,
  type VaultApprovalSource,
  type VaultPurpose,
  type VaultExecPurpose,
  type VaultMachineNames,
  type VaultHttpPurpose,
  type VaultNeed,
} from "../lib/vault";
import { errorDetail, plainError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import {
  draftFromForm,
  formFromNeed,
  isVaultItemComplete,
  VaultItemFields,
  type VaultItemForm,
} from "./settings/vault/VaultItemFields";
import {
  decideRemoteApproval,
  listRemoteApprovals,
  onRemoteApprovalOffered,
  onRemoteApprovalResolved,
  type RemoteApprovalOffer,
} from "../lib/remoteApprovals";
import { Button } from "./ui/button";
import { ErrorNote } from "./ui/ErrorNote";

type VaultItemName = Awaited<ReturnType<VaultApprovalSource["items"]>>[number];

/** This machine's own broker, answered with its OS presence check. */
const localVaultApprovals: VaultApprovalSource = {
  list: listVaultApprovals,
  subscribe: onVaultApprovals,
  items: listVaultSecrets,
  machines: listVaultMachines,
  decide: decideVaultApproval,
  fulfill: fulfillVaultNeed,
};

/** TTL choices offered on the card, in seconds. */
export const VAULT_TTL_OPTIONS = [
  { seconds: 300, label: "5m" },
  { seconds: 900, label: "15m" },
  { seconds: 3600, label: "1h" },
  { seconds: 14400, label: "4h" },
  { seconds: 86400, label: "24h" },
] as const;

const DEFAULT_TTL = 900;

const SELECT_CLASS =
  "h-7 min-w-0 max-w-full pointer-coarse:h-11 pointer-coarse:text-[13px] rounded-md border border-input bg-background px-2 text-[11px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

/** How often the same agent may repeat an approved request before it asks again. */
export const VAULT_REPEAT_OPTIONS = [5, 20, 100] as const;

/**
 * Owner-facing card for one pending broker approval (local or offered from a paired headless
 * machine).
 *
 * It mirrors BrowserAgentApprovalCard: it sits in the app chrome above the tab bar so a native
 * browser pane cannot cover it, shows only the metadata the broker publishes, and grants nothing
 * itself — approving runs OS user presence on this machine before applying or signing the
 * attestation; rejecting needs no presence.
 */
export function VaultApprovalCard({
  source = localVaultApprovals,
  approveBlocker,
}: {
  source?: VaultApprovalSource;
  /** Shown instead of the approving controls while this client may only refuse. */
  approveBlocker?: ReactNode;
}) {
  const [pending, setPending] = useState<VaultApproval[]>([]);
  const [remotePending, setRemotePending] = useState<RemoteApprovalOffer[]>([]);
  const [ttlSecs, setTtlSecs] = useState<number>(DEFAULT_TTL);
  const [interpreterApproved, setInterpreterApproved] = useState(false);
  const [maxUses, setMaxUses] = useState(1);
  const [items, setItems] = useState<VaultItemName[]>([]);
  const [machines, setMachines] = useState<VaultMachineNames>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    let cancelled = false;
    // The event carries the authoritative list; the first read only seeds it until then.
    let heardEvent = false;
    const refresh = () =>
      source.list().then(
        (next) => {
          if (cancelled || heardEvent) return;
          setPending(next);
        },
        (failure: unknown) => {
          if (!cancelled) {
            setError(
              approvalError(failure, tr("Couldn't load pending approvals.", "대기 중인 승인 요청을 불러오지 못했습니다.")),
            );
          }
        },
      );
    // Subscribe before the first read so a request arriving in between is not missed.
    const unlisten = source.subscribe((next) => {
      if (cancelled) return;
      heardEvent = true;
      setPending(next);
    });
    void refresh();
    return () => {
      cancelled = true;
      void unlisten.then((stop) => stop());
    };
  }, [source]);

  useEffect(() => {
    let cancelled = false;
    const resolvedIds = new Set<string>();
    const unlistenOffered = onRemoteApprovalOffered((offer) => {
      if (cancelled || resolvedIds.has(offer.approvalId)) return;
      setRemotePending((list) => [
        ...list.filter((item) => item.approvalId !== offer.approvalId),
        offer,
      ]);
    });
    const unlistenResolved = onRemoteApprovalResolved((resolved) => {
      if (cancelled) return;
      resolvedIds.add(resolved.approvalId);
      setRemotePending((list) => list.filter((item) => item.approvalId !== resolved.approvalId));
    });
    void listRemoteApprovals().then(
      (offers) => {
        if (cancelled) return;
        const active = offers.filter((offer) => !resolvedIds.has(offer.approvalId));
        if (active.length === 0) return;
        setRemotePending((existing) => {
          const merged = new Map<string, RemoteApprovalOffer>();
          for (const item of existing) merged.set(item.approvalId, item);
          for (const item of active) merged.set(item.approvalId, item);
          return Array.from(merged.values());
        });
      },
      () => undefined,
    );
    return () => {
      cancelled = true;
      void unlistenOffered.then((stop) => stop());
      void unlistenResolved.then((stop) => stop());
    };
  }, []);

  const current = pending[0];
  const currentId = current?.id;
  const remoteCurrent = current ? undefined : remotePending[0];
  const activeKey = current ? `local:${current.id}` : remoteCurrent ? `remote:${remoteCurrent.approvalId}` : undefined;

  // A new request starts from the safe default, never from the previous request's answers. Reset
  // while rendering: an effect runs after the card is on screen, so it could show the previous
  // answers and undo the owner's first click.
  const [answeredKey, setAnsweredKey] = useState(activeKey);
  if (answeredKey !== activeKey) {
    setAnsweredKey(activeKey);
    setTtlSecs(DEFAULT_TTL);
    setInterpreterApproved(false);
    setMaxUses(1);
    setError(null);
  }

  useEffect(() => {
    if (!currentId) return;
    let cancelled = false;
    // Only names the item; the request is still decidable by id when the list cannot be read.
    void source.items().then(
      (next) => {
        if (!cancelled) setItems(next);
      },
      () => undefined,
    );
    void source.machines().then(
      (next) => {
        if (!cancelled) setMachines(next);
      },
      () => undefined,
    );
    return () => {
      cancelled = true;
    };
  }, [currentId, source]);

  if (!current && !remoteCurrent) return null;

  if (remoteCurrent) {
    const isInterpreter = remoteCurrent.interpreterRequested;
    const canApprove = !busy && (!isInterpreter || interpreterApproved);
    const decideRemote = (approve: boolean) => {
      if (busy) return;
      setBusy(true);
      setError(null);
      void decideRemoteApproval({
        offer: remoteCurrent,
        approve,
        ttlSecs: approve && remoteCurrent.kind === "vault" ? ttlSecs : undefined,
        interpreterApproved: approve && isInterpreter ? true : undefined,
      })
        .then(
          () => setRemotePending((list) => list.filter((item) => item.approvalId !== remoteCurrent.approvalId)),
          (failure: unknown) =>
            setError(
              approvalError(
                failure,
                approve
                  ? tr("Couldn't approve that request.", "요청을 승인하지 못했습니다.")
                  : tr("Couldn't reject that request.", "요청을 거절하지 못했습니다."),
              ),
            ),
        )
        .finally(() => setBusy(false));
    };

    return (
      <div
        role="alertdialog"
        aria-labelledby="vault-approval-title"
        aria-describedby="vault-approval-purpose"
        data-testid="vault-approval"
        data-remote-approval="true"
        // A card above the tab bar, not a modal: the Browser-mode tab chords keep working.
        data-maho-nonmodal=""
        className="fixed left-1/2 top-2 z-[60] w-[min(520px,calc(100vw-24px))] -translate-x-1/2 rounded-lg border border-border bg-popover p-3 text-popover-foreground shadow-lg"
      >
        <div className="flex items-start gap-2">
          <ShieldQuestion className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden />
          <div className="min-w-0 flex-1">
            <div className="mb-1 flex items-center gap-1.5">
              <span
                data-testid="vault-remote-machine"
                className="inline-flex items-center gap-1 rounded bg-muted px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground"
              >
                <Monitor className="size-3 shrink-0" aria-hidden />
                {remoteCurrent.targetMachineName}
              </span>
            </div>
            <p
              id="vault-approval-title"
              className="break-words text-[13px] font-medium"
              data-testid="vault-approval-title"
            >
              {`${remoteCurrent.agentLabel} requests ${remoteCurrent.itemTitle}`}
            </p>
            <p
              id="vault-approval-purpose"
              className="mt-1 text-[11px] text-muted-foreground"
              data-testid="vault-approval-purpose"
            >
              {remoteCurrent.useSummary}
            </p>
            <dl className="mt-2 space-y-1 text-[11px]">
              <Detail label="Machine" value={remoteCurrent.targetMachineName} />
              <Detail label="Agent" value={remoteCurrent.agentLabel} testId="vault-remote-agent" />
              <Detail
                label={remoteCurrent.kind === "browser" ? "Action" : "Item"}
                value={remoteCurrent.itemTitle}
                testId="vault-remote-item"
              />
              {remoteCurrent.origin ? (
                <Detail label="Origin" value={remoteCurrent.origin} testId="vault-remote-origin" />
              ) : null}
            </dl>
            {remoteCurrent.reason ? (
              <p className="mt-1 break-words text-[11px]" data-testid="vault-approval-reason">
                &ldquo;{remoteCurrent.reason}&rdquo;
              </p>
            ) : null}
            {remoteCurrent.programPath ? (
              <ExecDetails
                purpose={{
                  kind: "exec",
                  programPath: remoteCurrent.programPath,
                  interpreter: remoteCurrent.interpreterRequested,
                  programSha256: remoteCurrent.programSha256,
                  argv: remoteCurrent.argv,
                }}
              />
            ) : null}

            {isInterpreter ? (
              <div
                data-testid="vault-interpreter-warning"
                className="mt-2 rounded-md border border-destructive/40 bg-destructive/10 p-2 text-[11px] text-destructive"
              >
                <p className="flex items-start gap-1.5 font-medium">
                  <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
                  This program is an interpreter or shell, so the value it receives can be used beyond the one command.
                </p>
                <label className="mt-1.5 flex items-start gap-2 font-normal">
                  <input
                    type="checkbox"
                    checked={interpreterApproved}
                    onChange={(event) => setInterpreterApproved(event.target.checked)}
                    data-testid="vault-interpreter-confirm"
                    className="mt-0.5"
                  />
                  <span>Allow interpreter execution for this request</span>
                </label>
              </div>
            ) : null}

            {remotePending.length === 1 && remoteCurrent.kind === "vault" ? (
              <label className="mt-2 flex items-center gap-2 text-[11px]">
                <span>Access duration</span>
                <select
                  value={ttlSecs}
                  onChange={(event) => setTtlSecs(Number(event.target.value))}
                  data-testid="vault-ttl"
                  aria-label="Access duration"
                  className="h-7 rounded-md border border-input bg-background px-2 text-[11px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  {VAULT_TTL_OPTIONS.map((option) => (
                    <option key={option.seconds} value={option.seconds}>
                      {option.label}
                    </option>
                  ))}
                </select>
              </label>
            ) : remotePending.length > 1 ? (
              <p data-testid="vault-approval-queued" className="mt-2 text-[11px] text-muted-foreground">
                {remotePending.length - 1} more waiting
              </p>
            ) : null}

            {error ? (
              <ErrorNote error={error} data-testid="vault-approval-error" className="mt-1 text-[11px]" />
            ) : null}

            <div className="mt-3 flex flex-wrap justify-end gap-2">
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busy}
                onClick={() => decideRemote(false)}
                data-testid="vault-approval-reject"
                className="h-7 px-3 text-[11px] pointer-coarse:h-11 pointer-coarse:text-[13px]"
              >
                Reject now
              </Button>
              <Button
                type="button"
                size="sm"
                disabled={!canApprove}
                onClick={() => decideRemote(true)}
                data-testid="vault-approval-approve"
                className="h-7 px-3 text-[11px] pointer-coarse:h-11 pointer-coarse:text-[13px]"
              >
                {busy ? "Confirming..." : "Approve"}
              </Button>
            </div>
            <p className="mt-1 text-right text-[11px] text-muted-foreground">
              Approving confirms your presence on this machine and signs a 120s attestation. Rejecting needs no presence.
            </p>
          </div>
        </div>
      </div>
    );
  }

  if (!current) return null;

  const requester = describeRequester(current.principal, machines);
  const purpose = current.kind.kind === "lease" ? current.kind.purpose : null;
  const isInterpreter = purpose?.kind === "exec" && purpose.interpreter;
  const canApprove = !busy && (!isInterpreter || interpreterApproved);

  const settled = () => setPending((list) => list.filter((item) => item.id !== current.id));

  const decide = (approve: boolean) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void source
      .decide(current.id, {
      approve,
      ttlSecs: approve ? ttlSecs : undefined,
      interpreterApproved: approve && isInterpreter ? true : undefined,
      grant: approve && maxUses > 1 ? { ttlSecs, maxUses } : undefined,
    })
      .then(settled, (failure: unknown) =>
        setError(
          approvalError(
            failure,
            approve
              ? tr("Couldn't approve that request.", "요청을 승인하지 못했습니다.")
              : tr("Couldn't reject that request.", "요청을 거절하지 못했습니다."),
          ),
        ),
      )
      .finally(() => setBusy(false));
  };

  return (
    <div
      role="alertdialog"
      aria-labelledby="vault-approval-title"
      aria-describedby="vault-approval-purpose"
      data-testid="vault-approval"
      // A card above the tab bar, not a modal: the Browser-mode tab chords keep working.
      data-maho-nonmodal=""
      className="fixed left-1/2 top-[max(8px,env(safe-area-inset-top,0px))] z-[60] w-[min(520px,calc(100vw-24px))] max-h-[calc(100dvh-max(8px,env(safe-area-inset-top,0px))-max(8px,env(safe-area-inset-bottom,0px)))] -translate-x-1/2 overflow-y-auto rounded-lg border border-border bg-popover p-3 text-popover-foreground shadow-lg pointer-coarse:[&_:is(p,dl,label)]:text-[13px] pointer-coarse:[&_:is(button,select,input:not([type=checkbox]))]:min-h-11 pointer-coarse:[&_:is(button,select,input)]:text-[16px]"
    >
      <div className="flex items-start gap-2">
        <ShieldQuestion className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden />
        <div className="min-w-0 flex-1">
          <p id="vault-approval-title" className="break-words text-[13px] font-medium" data-testid="vault-approval-title">
            {describeRequest(current, items, requester)}
          </p>
          <p id="vault-approval-purpose" className="mt-1 text-[11px] text-muted-foreground" data-testid="vault-approval-purpose">
            {current.kind.kind === "need"
              ? "It is not in the vault yet. The agent never sees the value you enter."
              : current.kind.kind === "list_items"
                ? "Item names and sites are shown. Secret values are not."
                : describePurpose(purpose)}
          </p>
          {(current.kind.kind === "lease" || current.kind.kind === "need") && current.kind.reason ? (
            <p className="mt-1 break-words text-[11px]" data-testid="vault-approval-reason">
              &ldquo;{current.kind.reason}&rdquo;
            </p>
          ) : null}

          {requester === current.principal ? null : (
            <dl className="mt-2 text-[11px]">
              <Detail label="From" value={current.principal} testId="vault-approval-principal" />
            </dl>
          )}
          {purpose?.kind === "exec" ? <ExecDetails purpose={purpose} /> : null}
          {purpose?.kind === "http" ? <HttpDetails purpose={purpose} /> : null}

          {isInterpreter ? (
            <div
              data-testid="vault-interpreter-warning"
              className="mt-2 rounded-md border border-destructive/40 bg-destructive/10 p-2 text-[11px] text-destructive"
            >
              <p className="flex items-start gap-1.5 font-medium">
                <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
                This program is an interpreter or shell, so the value it receives can be used beyond the one command.
              </p>
              {approveBlocker ? null : (
                <label className="mt-1.5 flex items-start gap-2 font-normal">
                  <input
                    type="checkbox"
                    checked={interpreterApproved}
                    onChange={(event) => setInterpreterApproved(event.target.checked)}
                    data-testid="vault-interpreter-confirm"
                    className="mt-0.5"
                  />
                  <span>Allow interpreter execution for this request</span>
                </label>
              )}
            </div>
          ) : null}

          {current.kind.kind === "need" && !approveBlocker ? (
            <NeedForm source={source} key={current.id} approvalId={current.id} need={current.kind} items={items} onDone={settled} />
          ) : null}

          {purpose && !approveBlocker ? (
            <label className="mt-2 flex items-center gap-2 text-[11px]">
              <span>Allow</span>
              <select
                value={maxUses}
                onChange={(event) => setMaxUses(Number(event.target.value))}
                data-testid="vault-repeat"
                aria-label="Number of uses"
                className={SELECT_CLASS}
              >
                <option value={1}>This request</option>
                {VAULT_REPEAT_OPTIONS.map((count) => (
                  <option key={count} value={count}>
                    {`Up to ${count} times without asking`}
                  </option>
                ))}
              </select>
            </label>
          ) : null}

          {pending.length > 1 ? (
            <p data-testid="vault-approval-queued" className="mt-2 text-[11px] text-muted-foreground">
              {pending.length - 1} more waiting
            </p>
          ) : null}
          {current.kind.kind !== "need" && current.kind.kind !== "list_items" && !approveBlocker && (pending.length === 1 || maxUses > 1) ? (
            <label className="mt-2 flex items-center gap-2 text-[11px]">
              <span>Access duration</span>
              <select
                value={ttlSecs}
                onChange={(event) => setTtlSecs(Number(event.target.value))}
                data-testid="vault-ttl"
                aria-label="Access duration"
                className={SELECT_CLASS}
              >
                {VAULT_TTL_OPTIONS.map((option) => (
                  <option key={option.seconds} value={option.seconds}>
                    {option.label}
                  </option>
                ))}
              </select>
            </label>
          ) : null}

          {error ? (
            <ErrorNote error={error} data-testid="vault-approval-error" className="mt-1 text-[11px]" />
          ) : null}

          {approveBlocker}
          <div className="mt-3 flex flex-wrap justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={busy}
              onClick={() => decide(false)}
              data-testid="vault-approval-reject"
              className="h-7 px-3 text-[11px] pointer-coarse:h-11 pointer-coarse:text-[13px]"
            >
              Reject now
            </Button>
            {current.kind.kind === "need" || approveBlocker ? null : (
              <Button
                type="button"
                size="sm"
                disabled={!canApprove}
                onClick={() => decide(true)}
                data-testid="vault-approval-approve"
                className="h-7 px-3 text-[11px] pointer-coarse:h-11 pointer-coarse:text-[13px]"
              >
                {busy ? "Confirming..." : "Approve"}
              </Button>
            )}
          </div>
          <p className="mt-1 text-right text-[11px] text-muted-foreground">
            Your device confirms it is you. A request never approves itself.
          </p>
        </div>
      </div>
    </div>
  );
}

/** Registers the secret an agent asked for, or points the agent at an item that already exists. */
function NeedForm({
  source,
  approvalId,
  need,
  items,
  onDone,
}: {
  source: VaultApprovalSource;
  approvalId: string;
  need: VaultNeed;
  items: VaultItemName[];
  onDone: () => void;
}) {
  const [form, setForm] = useState<VaultItemForm>(() => formFromNeed(need));
  const [existingId, setExistingId] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const save = () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void source
      .fulfill(approvalId, existingId ? { itemId: existingId } : { item: draftFromForm(form) })
      .then(onDone, (failure: unknown) =>
        setError(
          approvalError(failure, tr("Couldn't save that item to the vault.", "항목을 보관함에 저장하지 못했습니다.")),
        ),
      )
      .finally(() => {
        setForm((current) => ({ ...current, secret: "" }));
        setBusy(false);
      });
  };

  return (
    <div data-testid="vault-need-form" className="mt-2 space-y-2">
      {items.length ? (
        <select
          value={existingId}
          onChange={(event) => setExistingId(event.target.value)}
          data-testid="vault-need-existing"
          aria-label="Item to use"
          className={SELECT_CLASS}
        >
          <option value="">Register a new item</option>
          {items.map((item) => (
            <option key={item.id} value={item.id}>
              {`Use ${item.title}`}
            </option>
          ))}
        </select>
      ) : null}
      {existingId ? null : <VaultItemFields form={form} onChange={setForm} />}
      {error ? <ErrorNote error={error} className="text-[11px]" /> : null}
      <div className="flex justify-end">
        <Button
          type="button"
          size="sm"
          disabled={busy || (!existingId && !isVaultItemComplete(form))}
          onClick={save}
          data-testid="vault-need-save"
          className="h-7 px-3 text-[11px] pointer-coarse:h-11 pointer-coarse:text-[13px]"
        >
          {busy ? "Confirming..." : existingId ? "Use this item" : "Save to vault"}
        </Button>
      </div>
    </div>
  );
}

function ExecDetails({ purpose }: { purpose: VaultExecPurpose }) {
  return (
    <dl data-testid="vault-exec-details" className="mt-1 space-y-1 text-[11px]">
      <Detail label="Program" value={purpose.programPath} />
      {purpose.programSha256 ? <Detail label="SHA-256" value={purpose.programSha256.slice(0, 12)} testId="vault-exec-sha" /> : null}
      {purpose.argv?.length ? (
        <Detail label="Command" value={purpose.argv.join(" ")} testId="vault-exec-argv" />
      ) : null}
    </dl>
  );
}

function HttpDetails({ purpose }: { purpose: VaultHttpPurpose }) {
  return (
    <dl data-testid="vault-http-details" className="mt-1 space-y-1 text-[11px]">
      <Detail label="Hosts" value={purpose.hostAllow.join(", ") || "none"} />
      <Detail label="Header" value={purpose.headerName} />
    </dl>
  );
}

function Detail({ label, value, testId }: { label: string; value: string; testId?: string }) {
  return (
    <div className="flex gap-2">
      <dt className="w-16 shrink-0 text-muted-foreground">{label}</dt>
      <dd className="min-w-0 break-all font-mono" data-testid={testId}>
        {value}
      </dd>
    </div>
  );
}

function describeRequest(approval: VaultApproval, items: VaultItemName[], requester: string): string {
  const { kind } = approval;
  switch (kind.kind) {
    case "register_agent":
      return `${requester} asks to register as ${kind.name}`;
    case "need":
      return `${requester} needs ${kind.title}`;
    case "list_items":
      return `${requester} asks to list the vault items`;
    case "lease":
      return `${requester} requests ${items.find((item) => item.id === kind.itemId)?.title ?? kind.itemId}`;
  }
}

function describePurpose(purpose: VaultPurpose | null): string {
  if (!purpose) return "Register a new agent identity with this vault.";
  switch (purpose.kind) {
    case "exec":
      return "Run one pinned program with a single named environment variable.";
    case "http":
      return `Send the secret only in the ${purpose.headerName} header to an allowed host.`;
    case "browser_fill":
      return `Fill one saved login on ${purpose.origin}.`;
    case "ssh_askpass":
      return `Answer one SSH password prompt for ${purpose.host}.`;
  }
}

function approvalError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "USER_CANCELLED":
    case "PRESENCE_DENIED":
    case "APPROVAL_PRESENCE_DENIED":
      return {
        text: tr("Approval was cancelled.", "승인이 취소되었습니다."),
        detail: errorDetail(failure),
      };
    case "APPROVAL_NOT_FOUND":
      return {
        text: tr("This request is no longer waiting.", "이 요청은 더 이상 대기 중이 아닙니다."),
        detail: errorDetail(failure),
      };
    case "APPROVER_NOT_FOUND":
      return {
        text: tr("This phone is not accepted on the computer yet.", "이 휴대폰은 아직 컴퓨터에서 승인되지 않았습니다."),
        detail: errorDetail(failure),
      };
    case "SECRET_NOT_FOUND":
      return {
        text: tr(
          "This phone's signing key is missing. Set up this phone again.",
          "이 휴대폰의 서명 키가 없습니다. 이 휴대폰을 다시 설정하세요.",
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
