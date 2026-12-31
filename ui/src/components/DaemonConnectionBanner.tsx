import { AlertCircle, Loader2, X } from "lucide-react";
import { useState } from "react";

import { reconnectingText } from "../lib/supervisorConnection";
import {
  canRestartPreviousTerminals,
  daemonUpdatePendingFrom,
  pendingUpdateMessage,
  rereadDaemonUpdatePending,
  restartConfirmMessage,
  restartPreviousTerminals,
  type DaemonUpdatePending,
} from "../lib/updaterDaemonPending";
import { errorDetail, plainError, type PlainError } from "../lib/userFacingError";
import { Button } from "./ui/button";
import { ErrorNote } from "./ui/ErrorNote";

export type ProjectConnectionError = {
  code: string;
  message: string;
  details?: Record<string, unknown>;
};

/** The background service is away and is asked again by itself, so the notice is only a spinner. */
export const DAEMON_RECONNECTING_CODES: ReadonlySet<string> = new Set([
  "HOST_UNAVAILABLE",
  "DAEMON_BUSY",
  "DAEMON_RETIRING",
]);

/**
 * Copy for every daemon-connection error code the desktop daemon client can report
 * (`IpcErrorCode::Daemon*` and `HostUnavailable` in crates/ferryx-foundation/src/ipc_error.rs).
 * `DAEMON_RECONNECTING_CODES` render a compact reconnecting row;
 * `DAEMON_UPDATE_PENDING` carries its own actions below.
 */
export const DAEMON_CONNECTION_COPY: Readonly<Record<string, string>> = {
  HOST_UNAVAILABLE: "Ferryx can't reach its background service right now.",
  DAEMON_BUSY: "The background service is busy right now.",
  DAEMON_RETIRING: "The background service is restarting.",
  DAEMON_DETACH_UNAVAILABLE:
    "Start Ferryx from the Start menu or Explorer so its background service can keep your terminals open.",
  DAEMON_ACCESS_DENIED:
    "Ferryx doesn't have permission to use its background service—check that it belongs to your user account, then try again.",
  DAEMON_PROTOCOL_MISMATCH:
    "Quit and reopen Ferryx to finish updating the background service—your running terminals are kept.",
  DAEMON_UPGRADE_REQUIRED:
    "Restart the background service to apply this change—your running terminals are kept until then.",
  DAEMON_UPDATE_PENDING:
    "Update installed—the previous version keeps your terminals and stops once the last one closes.",
};

function UpdatePendingActions(props: {
  initial: DaemonUpdatePending;
  onRetry: () => void;
}): JSX.Element {
  const [pending, setPending] = useState(props.initial);
  const [deferred, setDeferred] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<PlainError | string | null>(null);
  const enabled = canRestartPreviousTerminals(pending) && !busy;

  const confirm = async (): Promise<void> => {
    setBusy(true);
    setNotice(null);
    try {
      const outcome = await restartPreviousTerminals(pending);
      setConfirming(false);
      if (outcome.outcome === "accepted") {
        props.onRetry();
      } else if (outcome.outcome === "countChanged") {
        setPending(await rereadDaemonUpdatePending());
        setNotice(
          "The number of running terminals changed. Nothing was closed; check the count and confirm again.",
        );
      } else if (outcome.outcome === "refused") {
        setNotice({
          text: "The previous version couldn't restart right now, so nothing was closed.",
          detail: outcome.code,
        });
      } else {
        setPending({ ...pending, liveSessions: null });
      }
    } catch (error) {
      setNotice(
        plainError(
          error,
          "Couldn't restart the previous terminals.",
        ),
      );
    } finally {
      setBusy(false);
    }
  };

  if (deferred) {
    return (
      <div className="mt-2" data-testid="daemon-update-pending">
        <div className="text-[12px] text-muted-foreground" data-testid="daemon-update-pending-deferred">
          Restart later—each pane keeps running on the previous version until its terminal closes, and it reopens on this version.
        </div>
      </div>
    );
  }

  return (
    <div className="mt-2 flex flex-col gap-2" data-testid="daemon-update-pending">
      <div className="text-[12px] text-muted-foreground" data-testid="daemon-update-pending-text">
        {pendingUpdateMessage(pending)}
      </div>
      {notice ? <ErrorNote error={notice} className="text-[12px] text-status-warning" /> : null}
      {confirming && pending.liveSessions !== null ? (
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-[12px]" data-testid="daemon-restart-confirm-text">
            {restartConfirmMessage(pending.liveSessions)}
          </span>
          <Button type="button" size="sm" variant="destructive" className="h-7 text-[11px]"
            data-testid="daemon-restart-confirm" disabled={busy} onClick={() => void confirm()}>
            {`Restart ${pending.liveSessions}`}
          </Button>
          <Button type="button" size="sm" variant="secondary" className="h-7 text-[11px]"
            data-testid="daemon-restart-cancel" disabled={busy} onClick={() => setConfirming(false)}>
            Cancel
          </Button>
        </div>
      ) : (
        <div className="flex flex-wrap items-center gap-2">
          <Button type="button" size="sm" variant="secondary" className="h-7 text-[11px]"
            data-testid="daemon-restart-terminals" disabled={!enabled} onClick={() => setConfirming(true)}>
            Restart now
          </Button>
          <Button type="button" size="sm" variant="ghost" className="h-7 text-[11px]"
            data-testid="daemon-restart-later" disabled={busy} onClick={() => setDeferred(true)}>
            Restart later
          </Button>
        </div>
      )}
    </div>
  );
}

export function DaemonConnectionBanner(props: {
  error: ProjectConnectionError;
  onRetry: () => void;
  variant?: "banner" | "toast";
  onDismiss?: () => void;
}): JSX.Element {
  const { error, onRetry, variant = "banner", onDismiss } = props;

  if (DAEMON_RECONNECTING_CODES.has(error.code)) {
    return (
      <div
        role="status"
        data-testid="daemon-connection-banner"
        data-native-terminal-yield={variant === "toast" ? "off" : undefined}
        className={
          variant === "toast"
            ? "flex w-fit items-center gap-2 rounded-xl border border-border bg-popover px-3 py-2 text-[12px] text-popover-foreground shadow-2xl"
            : "flex items-center gap-2 border-b border-border bg-card px-4 py-2 text-[12px] text-muted-foreground"
        }
      >
        <Loader2
          aria-hidden="true"
          className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none"
        />
        <span>{reconnectingText()}</span>
      </div>
    );
  }

  const updatePending = daemonUpdatePendingFrom(error);
  const copy = Object.prototype.hasOwnProperty.call(DAEMON_CONNECTION_COPY, error.code)
    ? DAEMON_CONNECTION_COPY[error.code]
    : undefined;
  const plain: PlainError = copy
    ? { text: copy, detail: errorDetail(error) }
    : plainError(error, "Couldn't open this project.");

  return (
    <div
      data-testid="daemon-connection-banner"
      data-native-terminal-yield={variant === "toast" ? "off" : undefined}
      className={
        variant === "toast"
          ? "flex w-[min(26rem,calc(100vw-2rem))] items-start gap-3 rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-2xl"
          : "flex items-start gap-3 border-b border-border bg-card px-4 py-3"
      }
    >
      <AlertCircle
        aria-hidden="true"
        className="mt-0.5 size-4 shrink-0 text-status-warning"
      />

      <div className="min-w-0 flex-1">
        <ErrorNote
          error={plain}
          className="text-[13px] leading-snug text-foreground"
        />
        {updatePending ? (
          <UpdatePendingActions initial={updatePending} onRetry={onRetry} />
        ) : null}
      </div>

      <div className="flex shrink-0 items-center gap-1">
        <Button
          type="button"
          variant="secondary"
          size="sm"
          className="h-7 shrink-0 text-[11px]"
          data-testid="daemon-connection-retry"
          onClick={onRetry}
        >
          Retry
        </Button>
        {onDismiss ? (
          <button
            type="button"
            aria-label="Dismiss notification"
            onClick={onDismiss}
            className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <X className="size-3.5" />
          </button>
        ) : null}
      </div>
    </div>
  );
}
