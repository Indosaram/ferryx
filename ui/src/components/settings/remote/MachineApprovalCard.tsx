import { useEffect, useRef, useState } from "react";
import { AlertCircle, CheckCircle2, Monitor, ShieldAlert, XCircle } from "lucide-react";
import {
  ACCOUNT_MACHINE_CLAIMED,
  MACHINE_REQUEST_DECIDED,
  MACHINE_REQUEST_EXPIRED,
  MACHINE_REQUEST_FOREIGN_ACCOUNT,
  PLAN_LIMIT_REACHED,
  type MachineRequestView,
} from "../../../remote/accountSession";
import { Button } from "../../ui/button";

const APPROVAL_ERROR_MESSAGES: Record<string, string> = {
  [MACHINE_REQUEST_FOREIGN_ACCOUNT]: "This request is addressed to a different Ferryx account. Sign in with the email the machine asked for.",
  [MACHINE_REQUEST_DECIDED]: "This request was already approved or denied.",
  [MACHINE_REQUEST_EXPIRED]: "This request expired. Run ferryx-cli up on the machine again to get a new code.",
  [ACCOUNT_MACHINE_CLAIMED]: "This machine already belongs to another Ferryx account.",
  [PLAN_LIMIT_REACHED]: "Your plan's machine limit is reached. Remove a machine or upgrade, then approve again.",
  UNAUTHORIZED: "Your account session expired. Sign in again.",
  RATE_LIMITED: "Too many attempts. Wait a minute and try again.",
};

/** Maps a structured account error to an approval message by its code; never by message text.
 *  Unknown codes get a generic sentence: raw server strings and bare codes never reach the screen. */
export function machineApprovalErrorMessage(err: unknown): string {
  if (err && typeof err === "object" && "code" in err && typeof (err as { code: unknown }).code === "string") {
    const typed = err as { code: string };
    const known = APPROVAL_ERROR_MESSAGES[typed.code];
    if (known) return known;
    return "The request could not be completed. Check the code and try again.";
  }
  return "The request could not be completed. Check the code and try again.";
}

/** Error codes after which neither decision can succeed, so both buttons stay disabled. */
const FINAL_ERROR_CODES = new Set<string>([
  MACHINE_REQUEST_FOREIGN_ACCOUNT,
  MACHINE_REQUEST_DECIDED,
  MACHINE_REQUEST_EXPIRED,
  ACCOUNT_MACHINE_CLAIMED,
]);

function errorCode(err: unknown): string | null {
  return err && typeof err === "object" && "code" in err && typeof (err as { code: unknown }).code === "string"
    ? (err as { code: string }).code
    : null;
}

function formatUnixSeconds(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return "unknown";
  return new Date(seconds * 1000).toLocaleString();
}

/** Remaining lifetime as `Nm SSs`, for the live countdown beside the absolute deadline. */
function formatRemaining(remainingMs: number): string {
  const totalSeconds = Math.max(0, Math.ceil(remainingMs / 1000));
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
}

export type MachineApprovalOutcome = "approved" | "denied";

export interface MachineApprovalCardProps {
  request: MachineRequestView;
  onApprove: () => Promise<unknown>;
  onDeny: () => Promise<unknown>;
  /** Called once after a decision succeeds. */
  onDecided?: (outcome: MachineApprovalOutcome) => void;
  /**
   * Focus Deny on mount (default). Cards that appear on their own from background polling pass
   * false so they never steal focus; Deny stays the primary action either way.
   */
  autoFocus?: boolean;
  /** Injected clock for tests (milliseconds). */
  now?: () => number;
  /**
   * Presentation density: "embedded" fits compact desktop Settings panels; "stage" fits the
   * standalone /approve full-viewport screen with touch-first proportions.
   */
  variant?: "embedded" | "stage";
}

/**
 * Owner-side approval of a machine that asked to join the account. Deny is the default
 * (focused, primary) action: approving is the deliberate, secondary choice.
 */
export function MachineApprovalCard({
  request,
  onApprove,
  onDeny,
  onDecided,
  autoFocus = true,
  now = Date.now,
  variant = "embedded",
}: MachineApprovalCardProps) {
  const [busy, setBusy] = useState<MachineApprovalOutcome | null>(null);
  const [outcome, setOutcome] = useState<MachineApprovalOutcome | null>(null);
  const [error, setError] = useState<{ code: string | null; message: string } | null>(null);
  const [nowMs, setNowMs] = useState(() => now());
  // The clock is only read inside the ticker, so keep it in a ref: a caller passing an inline
  // closure must not re-subscribe the interval on every render.
  const nowRef = useRef(now);
  nowRef.current = now;
  const denyRef = useRef<HTMLButtonElement>(null);
  const mountedRef = useRef(true);

  const expired = request.expiresAt * 1000 <= nowMs;

  useEffect(() => {
    mountedRef.current = true;
    if (autoFocus) denyRef.current?.focus();
    return () => {
      mountedRef.current = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Requests outlive the card, so a static read of the clock would keep showing a live deadline
  // forever. Tick once a second and stop the moment the request expires (or on unmount).
  useEffect(() => {
    if (request.expiresAt * 1000 <= nowRef.current()) return;
    const timer = setInterval(() => {
      const current = nowRef.current();
      setNowMs(current);
      if (request.expiresAt * 1000 <= current) clearInterval(timer);
    }, 1000);
    return () => clearInterval(timer);
  }, [request.expiresAt]);

  const finalError = error?.code ? FINAL_ERROR_CODES.has(error.code) : false;
  const locked = busy !== null || outcome !== null || finalError;

  const decide = async (kind: MachineApprovalOutcome) => {
    if (locked) return;
    setBusy(kind);
    setError(null);
    try {
      await (kind === "approved" ? onApprove() : onDeny());
      if (!mountedRef.current) return;
      setOutcome(kind);
      onDecided?.(kind);
    } catch (err) {
      if (mountedRef.current) setError({ code: errorCode(err), message: machineApprovalErrorMessage(err) });
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  };

  const name = request.displayName || request.machineId;
  const remainingSeconds = Math.max(0, Math.ceil((request.expiresAt * 1000 - nowMs) / 1000));
  const expiryText = expired
    ? "Expired"
    : `${formatUnixSeconds(request.expiresAt)} (in ${formatRemaining(request.expiresAt * 1000 - nowMs)})`;

  if (variant === "stage") {
    return (
      <section
        aria-label={`Approve machine ${name}`}
        data-testid="machine-approval-card"
        className="w-full space-y-4 text-left"
      >
        <div className="overflow-hidden rounded-xl border border-border/85 bg-card/65">
          <div className="flex items-center gap-2.5 border-b border-border/60 px-4 py-3">
            <Monitor className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
            <div className="min-w-0 flex-1">
              <p className="truncate text-sm font-semibold leading-snug text-foreground">{name}</p>
            </div>
          </div>

          <dl className="grid grid-cols-2 gap-x-4 gap-y-3 px-4 py-3.5">
            <div className="min-w-0">
              <dt className="text-xs text-muted-foreground">OS</dt>
              <dd data-testid="approval-platform" className="mt-0.5 break-words text-sm font-medium leading-snug text-foreground">
                {request.platform || "unknown"}
              </dd>
            </div>
            <div className="min-w-0">
              <dt className="text-xs text-muted-foreground">App version</dt>
              <dd data-testid="approval-version" className="mt-0.5 break-words text-sm font-medium leading-snug text-foreground tabular-nums">
                {request.appVersion || "unknown"}
              </dd>
            </div>
            <div className="min-w-0">
              <dt className="text-xs text-muted-foreground">IP address</dt>
              <dd data-testid="approval-ip" className="mt-0.5 break-all font-mono text-sm font-medium leading-snug text-foreground">
                {request.requesterIp || "unknown"}
              </dd>
            </div>
            <div className="min-w-0">
              <dt className="text-xs text-muted-foreground">Expires</dt>
              <dd
                data-testid="approval-expiry"
                data-expired={expired ? "true" : "false"}
                data-remaining-seconds={remainingSeconds}
                className="mt-0.5 text-sm font-medium leading-snug text-foreground tabular-nums"
              >
                {expiryText}
              </dd>
            </div>
          </dl>
        </div>

        <p className="text-center text-xs leading-relaxed text-muted-foreground [text-wrap:balance]">
          Approve only if you just started this computer yourself and the details match.
        </p>

        {error ? (
          <div
            role="alert"
            data-code={error.code ?? undefined}
            className="flex items-start gap-2 rounded-[11px] bg-destructive/10 px-3.5 py-2.5 text-sm leading-relaxed text-destructive"
          >
            <AlertCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <span className="break-words">{error.message}</span>
          </div>
        ) : null}

        {outcome ? (
          <p role="status" className="flex items-center justify-center gap-2 text-sm leading-relaxed text-foreground">
            {outcome === "approved" ? (
              <>
                <CheckCircle2 className="size-4 shrink-0 text-status-success" aria-hidden="true" />
                Approved. The machine finishes enrolling on its own.
              </>
            ) : (
              <>
                <XCircle className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                Denied. The machine was not added.
              </>
            )}
          </p>
        ) : (
          <div className="grid grid-cols-2 gap-2.5">
            <button
              ref={denyRef}
              type="button"
              className="approve-primary-btn w-full"
              disabled={locked}
              onClick={() => void decide("denied")}
            >
              <span className="inline-grid place-items-center">
                <span className="invisible col-start-1 row-start-1" aria-hidden="true">Denying…</span>
                <span className="col-start-1 row-start-1">{busy === "denied" ? "Denying…" : "Deny"}</span>
              </span>
            </button>
            <button
              type="button"
              className="approve-ghost-btn w-full"
              disabled={locked || expired}
              onClick={() => void decide("approved")}
            >
              <span className="inline-grid place-items-center">
                <span className="invisible col-start-1 row-start-1" aria-hidden="true">Approving…</span>
                <span className="col-start-1 row-start-1">{busy === "approved" ? "Approving…" : "Approve"}</span>
              </span>
            </button>
          </div>
        )}
      </section>
    );
  }

  return (
    <section
      aria-label={`Approve machine ${name}`}
      data-testid="machine-approval-card"
      className="overflow-hidden rounded-xl border border-border bg-card shadow-elevation-1"
    >
      <div className="flex items-start gap-2.5 px-4 pt-4 pb-3">
        <Monitor className="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
        <div className="min-w-0 flex-1">
          <p className="truncate text-sm font-semibold leading-tight text-foreground">{name}</p>
          <p className="mt-0.5 text-xs leading-relaxed text-muted-foreground">
            wants to join your Ferryx account
          </p>
        </div>
      </div>

      <dl className="grid grid-cols-2 gap-x-4 gap-y-2.5 border-y border-border/60 bg-muted/20 px-4 py-3 text-xs">
        <div className="min-w-0">
          <dt className="text-[12px] font-medium text-muted-foreground">OS</dt>
          <dd data-testid="approval-platform" className="mt-0.5 break-words text-foreground">{request.platform || "unknown"}</dd>
        </div>
        <div className="min-w-0">
          <dt className="text-[12px] font-medium text-muted-foreground">App version</dt>
          <dd data-testid="approval-version" className="mt-0.5 break-words text-foreground tabular-nums">{request.appVersion || "unknown"}</dd>
        </div>
        <div className="min-w-0">
          <dt className="text-[12px] font-medium text-muted-foreground">IP address</dt>
          <dd data-testid="approval-ip" className="mt-0.5 break-all font-mono text-foreground">{request.requesterIp || "unknown"}</dd>
        </div>
        <div className="min-w-0">
          <dt className="text-[12px] font-medium text-muted-foreground">Expires</dt>
          <dd
            data-testid="approval-expiry"
            data-expired={expired ? "true" : "false"}
            data-remaining-seconds={remainingSeconds}
            className="mt-0.5 text-foreground tabular-nums"
          >
            {expiryText}
          </dd>
        </div>
      </dl>

      <div className="space-y-3 px-4 py-3">
        <p className="flex items-start gap-2 text-xs leading-relaxed text-muted-foreground">
          <ShieldAlert className="mt-0.5 size-3.5 shrink-0 text-status-warning" aria-hidden="true" />
          Approve only if you just started this machine yourself and the details match.
        </p>

        {error ? (
          <div
            role="alert"
            data-code={error.code ?? undefined}
            className="flex items-start gap-2 rounded-lg bg-destructive/10 p-2.5 text-xs leading-relaxed text-destructive"
          >
            <AlertCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <span className="break-words">{error.message}</span>
          </div>
        ) : null}

        {outcome ? (
          <p role="status" className="flex items-start gap-2 text-xs leading-relaxed text-foreground">
            {outcome === "approved" ? (
              <>
                <CheckCircle2 className="mt-0.5 size-4 shrink-0 text-status-success" aria-hidden="true" />
                Approved. The machine finishes enrolling on its own.
              </>
            ) : (
              <>
                <XCircle className="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                Denied. The machine was not added.
              </>
            )}
          </p>
        ) : null}
      </div>

      {outcome ? null : (
        <div className="flex items-center justify-end gap-2 border-t border-border/60 bg-muted/15 px-4 py-3">
          <Button
            ref={denyRef}
            type="button"
            size="sm"
            className="h-11 min-w-[5.25rem] text-xs sm:h-8"
            disabled={locked}
            onClick={() => void decide("denied")}
          >
            <span className="inline-grid place-items-center">
              <span className="invisible col-start-1 row-start-1" aria-hidden="true">Denying…</span>
              <span className="col-start-1 row-start-1">{busy === "denied" ? "Denying…" : "Deny"}</span>
            </span>
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-11 min-w-[5.75rem] text-xs sm:h-8"
            disabled={locked || expired}
            onClick={() => void decide("approved")}
          >
            <span className="inline-grid place-items-center">
              <span className="invisible col-start-1 row-start-1" aria-hidden="true">Approving…</span>
              <span className="col-start-1 row-start-1">{busy === "approved" ? "Approving…" : "Approve"}</span>
            </span>
          </Button>
        </div>
      )}
    </section>
  );
}
