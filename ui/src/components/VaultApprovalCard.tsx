import { useEffect, useState } from "react";
import { AlertTriangle, ShieldQuestion } from "lucide-react";

import {
  decideVaultApproval,
  extractVaultError,
  listVaultApprovals,
  onVaultApprovals,
  type VaultApproval,
  type VaultPurpose,
  type VaultExecPurpose,
  type VaultHttpPurpose,
} from "../lib/vault";
import { Button } from "./ui/button";

/** TTL choices offered on the card, in seconds. */
export const VAULT_TTL_OPTIONS = [
  { seconds: 300, label: "5m" },
  { seconds: 900, label: "15m" },
  { seconds: 3600, label: "1h" },
  { seconds: 14400, label: "4h" },
  { seconds: 86400, label: "24h" },
] as const;

const DEFAULT_TTL = 900;

/**
 * Owner-facing card for one pending broker approval.
 *
 * It mirrors BrowserAgentApprovalCard: it sits in the app chrome above the tab bar so a native
 * browser pane cannot cover it, shows only the metadata the broker publishes, and grants nothing
 * itself — `decideVaultApproval` asks the broker, which runs OS user presence before applying it.
 */
export function VaultApprovalCard() {
  const [pending, setPending] = useState<VaultApproval[]>([]);
  const [ttlSecs, setTtlSecs] = useState<number>(DEFAULT_TTL);
  const [interpreterApproved, setInterpreterApproved] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    // The event carries the authoritative list; the first read only seeds it until then.
    let heardEvent = false;
    const refresh = () =>
      listVaultApprovals().then(
        (next) => {
          if (cancelled || heardEvent) return;
          setPending(next);
        },
        (failure: unknown) => {
          if (!cancelled) setError(describeFailure(failure));
        },
      );
    // Subscribe before the first read so a request arriving in between is not missed.
    const unlisten = onVaultApprovals((next) => {
      if (cancelled) return;
      heardEvent = true;
      setPending(next);
    });
    void refresh();
    return () => {
      cancelled = true;
      void unlisten.then((stop) => stop());
    };
  }, []);

  const current = pending[0];
  const currentId = current?.id;

  // A new request starts from the safe default, never from the previous request's answers.
  useEffect(() => {
    setTtlSecs(DEFAULT_TTL);
    setInterpreterApproved(false);
    setError(null);
  }, [currentId]);

  if (!current) return null;

  const purpose = current.kind.kind === "lease" ? current.kind.purpose : null;
  const isInterpreter = purpose?.kind === "exec" && purpose.interpreter;
  const canApprove = !busy && (!isInterpreter || interpreterApproved);

  const decide = (approve: boolean) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void decideVaultApproval(current.id, {
      approve,
      ttlSecs: approve ? ttlSecs : undefined,
      interpreterApproved: approve && isInterpreter ? true : undefined,
    })
      .then(
        () => setPending((list) => list.filter((item) => item.id !== current.id)),
        (failure: unknown) => setError(describeFailure(failure)),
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
      className="fixed left-1/2 top-2 z-[60] w-[min(520px,calc(100vw-24px))] -translate-x-1/2 rounded-lg border border-border bg-popover p-3 text-popover-foreground shadow-lg"
    >
      <div className="flex items-start gap-2">
        <ShieldQuestion className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden />
        <div className="min-w-0 flex-1">
          <p id="vault-approval-title" className="break-words text-[13px] font-medium" data-testid="vault-approval-title">
            {current.kind.kind === "register_agent"
              ? `${current.principal} asks to register as ${current.kind.name}`
              : `${current.principal} requests ${current.kind.itemId}`}
          </p>
          <p id="vault-approval-purpose" className="mt-1 text-[11px] text-muted-foreground" data-testid="vault-approval-purpose">
            {describePurpose(purpose)}
          </p>
          {current.kind.kind === "lease" && current.kind.reason ? (
            <p className="mt-1 break-words text-[11px]" data-testid="vault-approval-reason">
              &ldquo;{current.kind.reason}&rdquo;
            </p>
          ) : null}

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

          {pending.length === 1 ? (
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
          ) : (
            <p data-testid="vault-approval-queued" className="mt-2 text-[11px] text-muted-foreground">
              {pending.length - 1} more waiting
            </p>
          )}

          {error ? (
            <p role="alert" data-testid="vault-approval-error" className="mt-1 break-words text-[11px] text-destructive">
              {error}
            </p>
          ) : null}

          <div className="mt-3 flex flex-wrap justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={busy}
              onClick={() => decide(false)}
              data-testid="vault-approval-reject"
              className="h-7 px-3 text-[11px]"
            >
              Reject now
            </Button>
            <Button
              type="button"
              size="sm"
              disabled={!canApprove}
              onClick={() => decide(true)}
              data-testid="vault-approval-approve"
              className="h-7 px-3 text-[11px]"
            >
              {busy ? "Confirming..." : "Approve"}
            </Button>
          </div>
          <p className="mt-1 text-right text-[11px] text-muted-foreground">
            Your operating system confirms it is you. A request never approves itself.
          </p>
        </div>
      </div>
    </div>
  );
}

function ExecDetails({ purpose }: { purpose: VaultExecPurpose }) {
  return (
    <dl data-testid="vault-exec-details" className="mt-2 space-y-1 text-[11px]">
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
    <dl data-testid="vault-http-details" className="mt-2 space-y-1 text-[11px]">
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

/** Stable code plus the broker's own message; never a guess derived from the message text. */
function describeFailure(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
