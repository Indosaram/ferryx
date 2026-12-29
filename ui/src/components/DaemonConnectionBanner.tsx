import { AlertCircle, X } from "lucide-react";
import { useState } from "react";

import {
  canRestartPreviousTerminals,
  daemonUpdatePendingFrom,
  pendingUpdateMessage,
  rereadDaemonUpdatePending,
  restartConfirmMessage,
  restartPreviousTerminals,
  type DaemonUpdatePending,
} from "../lib/updaterDaemonPending";
import { Button } from "./ui/button";

export type ProjectConnectionError = {
  code: string;
  message: string;
  details?: Record<string, unknown>;
};

/**
 * Copy for every daemon-connection error code the desktop daemon client can report
 * (`IpcErrorCode::Daemon*` and `HostUnavailable` in crates/ferryx-foundation/src/ipc_error.rs).
 * `DAEMON_UPDATE_PENDING` carries its own actions below; its entry is the fallback text.
 */
export const DAEMON_CONNECTION_COPY: Readonly<Record<string, { readonly title: string; readonly body: string }>> = {
  HOST_UNAVAILABLE: {
    title: "Ferryx can't reach its background service",
    body: "Your saved tabs and panes are kept. Retry, or quit and reopen Ferryx if this keeps happening.",
  },
  DAEMON_BUSY: {
    title: "The background service is not answering",
    body: "It is still running, so nothing was started or replaced. Retry in a moment; your terminals are kept.",
  },
  DAEMON_ACCESS_DENIED: {
    title: "Ferryx isn't allowed to use its background service",
    body: "It may belong to another user account. Open Ferryx from the account that started it, or fix the permissions of its socket file, then retry.",
  },
  DAEMON_RETIRING: {
    title: "The background service is shutting down",
    body: "It is finishing its last terminals and accepts no new ones. Retry to start a fresh one.",
  },
  DAEMON_DETACH_UNAVAILABLE: {
    title: "Ferryx can't start its background service here",
    body: "Ferryx was launched in a way that would close terminals with the window. Start Ferryx from the Start menu or Explorer, then retry.",
  },
  DAEMON_ACCESS_DENIED: {
    title: "Ferryx isn't allowed to use its background service",
    body: "The service is running, but its socket belongs to another user or has the wrong permissions. Nothing was started or replaced; your terminals are kept.",
  },
  DAEMON_PROTOCOL_MISMATCH: {
    title: "The background service is from a different Ferryx version",
    body: "Running terminals are kept. Quit and reopen Ferryx to finish the update.",
  },
  DAEMON_UPGRADE_REQUIRED: {
    title: "The background service needs a restart",
    body: "This change takes effect after the background service restarts. Running terminals are kept until then.",
  },
  DAEMON_UPDATE_PENDING: {
    title: "Update installed",
    body: "The previous version keeps its terminals and stops by itself when the last one closes.",
  },
};

function UpdatePendingActions(props: {
  initial: DaemonUpdatePending;
  onRetry: () => void;
}): JSX.Element {
  const [pending, setPending] = useState(props.initial);
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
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
        setNotice("The number of running terminals changed. Nothing was closed; check the count and confirm again.");
      } else if (outcome.outcome === "refused") {
        setNotice(`The previous version refused to restart (${outcome.code}). Nothing was closed.`);
      } else {
        setPending({ ...pending, liveSessions: null });
      }
    } catch (error) {
      setNotice(error instanceof Error ? error.message : String((error as { message?: string })?.message ?? error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="mt-2 flex flex-col gap-2" data-testid="daemon-update-pending">
      <div className="text-[12px] text-muted-foreground" data-testid="daemon-update-pending-text">
        {pendingUpdateMessage(pending)}
      </div>
      {notice ? <div className="text-[12px] text-status-warning">{notice}</div> : null}
      {confirming && pending.liveSessions !== null ? (
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-[12px]" data-testid="daemon-restart-confirm-text">
            {restartConfirmMessage(pending.liveSessions)}
          </span>
          <Button type="button" size="sm" variant="destructive" className="h-7 text-[11px]"
            data-testid="daemon-restart-confirm" disabled={busy} onClick={() => void confirm()}>
            Restart {pending.liveSessions}
          </Button>
          <Button type="button" size="sm" variant="secondary" className="h-7 text-[11px]"
            data-testid="daemon-restart-cancel" disabled={busy} onClick={() => setConfirming(false)}>
            Cancel
          </Button>
        </div>
      ) : (
        <div>
          <Button type="button" size="sm" variant="secondary" className="h-7 text-[11px]"
            data-testid="daemon-restart-terminals" disabled={!enabled} onClick={() => setConfirming(true)}>
            Restart terminals now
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

  let title = "Couldn't open this project";
  let body = error.message;
  const updatePending = daemonUpdatePendingFrom(error);
  const copy = Object.prototype.hasOwnProperty.call(DAEMON_CONNECTION_COPY, error.code)
    ? DAEMON_CONNECTION_COPY[error.code]
    : undefined;
  if (copy) {
    title = copy.title;
    body = copy.body;
  }

  return (
    <div
      role="alert"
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
        <div className="text-[13px] font-medium text-foreground">{title}</div>
        <div className="mt-0.5 text-[12px] leading-relaxed text-muted-foreground">
          {body}
        </div>
        {updatePending ? (
          <UpdatePendingActions initial={updatePending} onRetry={onRetry} />
        ) : null}
        <div className="mt-1 font-mono text-[11px] text-muted-foreground">
          {error.code}
        </div>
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
