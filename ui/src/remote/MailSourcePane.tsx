import { LoaderCircle } from "lucide-react";
import { useMemo, useState } from "react";
import { cn } from "../lib/cn";
import { MailSourceProvider } from "../mail/MailSourceProvider";
import { ScheduleComputerContext } from "../mail/app/schedule_handoff";
import type { MailTransport } from "../mail/shellTransport";
import { AlertComputerContext } from "../mail/alertComputer";
import type { MailAlertWatcher } from "../mail/mailAlerts";
import { RemoteMailSurface, remoteMailLabels, type RemoteMailSurfaceProps } from "./RemoteMailSurface";
import type { LocalMail } from "./useLocalMail";

export type MailSourceKind = "local" | "paired";

export interface PairedMailSource {
  /** Stable for one computer, so its view and drafts stay its own. */
  readonly key: string;
  readonly label: string;
  readonly transport: MailTransport;
  /** It advertises `mailScheduleHandoffV1`: this phone's scheduled mail can move there. */
  readonly takesSchedules?: boolean;
  /** It can watch this phone's accounts for alerts. */
  readonly alertWatcher?: MailAlertWatcher;
}

export interface MailSourcePaneProps extends Omit<RemoteMailSurfaceProps, "reconnecting"> {
  readonly local: LocalMail;
  readonly paired: PairedMailSource | null;
  readonly selected: MailSourceKind;
  readonly onSelect: (source: MailSourceKind) => void;
  /** Applies to the paired computer only; this phone's mail needs no connection. */
  readonly pairedReconnecting?: boolean;
}

/** Mail with its source named: this phone's own store, or one paired computer's. */
export function MailSourcePane({ local, paired, selected, onSelect, pairedReconnecting = false, ...surface }: MailSourcePaneProps) {
  const labels = remoteMailLabels();
  const source: MailSourceKind = !local.transport ? "paired" : !paired ? "local" : selected;
  // `paired` is a new object every render; the handoff views reload when this value changes.
  const { key, label, transport, takesSchedules, alertWatcher } = paired ?? {};
  const scheduleComputer = useMemo(
    () => (takesSchedules && key && label && transport ? { key, label, transport } : null),
    [key, label, transport, takesSchedules],
  );
  const alertComputer = useMemo(
    () => (key && label && alertWatcher ? { key, label, watcher: alertWatcher } : null),
    [key, label, alertWatcher],
  );
  const choices: readonly { readonly kind: MailSourceKind; readonly label: string }[] = [
    { kind: "local", label: labels.thisPhone },
    ...(paired ? [{ kind: "paired" as const, label: paired.label }] : []),
  ];
  return (
    <div data-testid="mail-source-pane" data-source={source} className="flex min-h-0 min-w-0 flex-1 flex-col">
      {/* The web client has only the computer's mail, so there is nothing to tell apart there. */}
      {local.transport ? (
        <div role="group" aria-label={labels.source} className="flex min-w-0 shrink-0 flex-wrap gap-1 border-b border-chat-border/45 px-2 py-1">
          {choices.map((choice) => (
            <button
              key={choice.kind}
              type="button"
              data-testid={`mail-source-${choice.kind}`}
              aria-pressed={source === choice.kind}
              onClick={() => onSelect(choice.kind)}
              className={cn(
                "min-h-11 min-w-0 flex-1 rounded-lg px-3 py-1 text-sm font-medium break-words focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                source === choice.kind ? "bg-chat-surface-raised text-chat-foreground" : "text-chat-foreground-tertiary",
              )}
            >
              {choice.label}
            </button>
          ))}
        </div>
      ) : null}
      {source === "paired" ? (
        paired ? (
          <div className="flex min-h-0 min-w-0 flex-1">
            <MailSourceProvider key={paired.key} source={paired.key} transport={paired.transport}>
              <RemoteMailSurface {...surface} reconnecting={pairedReconnecting} />
            </MailSourceProvider>
          </div>
        ) : null
      ) : local.state === "checking" ? (
        <div role="status" className="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center text-sm text-chat-foreground-secondary">
          <LoaderCircle aria-hidden="true" className="size-5 animate-spin motion-reduce:animate-none" />
          {labels.checking}
        </div>
      ) : local.state === "reset" ? (
        <MailResetScreen onReset={local.reset} />
      ) : (
        <div className="flex min-h-0 min-w-0 flex-1">
          <ScheduleComputerContext.Provider value={scheduleComputer}>
            <AlertComputerContext.Provider value={alertComputer}>
              <MailSourceProvider key="local" source="local" transport={local.transport!}>
                <RemoteMailSurface {...surface} />
              </MailSourceProvider>
            </AlertComputerContext.Provider>
          </ScheduleComputerContext.Provider>
        </div>
      )}
    </div>
  );
}

/** The store cannot be read any more: nothing is deleted until the second, explicit tap. */
function MailResetScreen({ onReset }: { readonly onReset: () => Promise<void> }) {
  const labels = remoteMailLabels();
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const run = async () => {
    setBusy(true);
    setFailed(false);
    try {
      await onReset();
    } catch (error) {
      console.warn("[mail] reset failed", error);
      setFailed(true);
      setBusy(false);
    }
  };
  const button = "min-h-11 w-full rounded-lg px-4 py-2 text-sm font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";
  return (
    <div data-testid="mail-reset" className="min-h-0 flex-1 overflow-y-auto p-6 text-chat-foreground">
      <div className="mx-auto flex max-w-sm flex-col gap-3">
        <h2 className="text-lg font-semibold">{labels.resetTitle}</h2>
        <p className="text-sm leading-relaxed text-chat-foreground-secondary">{labels.resetBody}</p>
        {failed ? <p role="alert" className="text-sm text-chat-danger">{labels.resetFailed}</p> : null}
        {confirming ? (
          <>
            <button type="button" data-testid="mail-reset-confirm" disabled={busy} onClick={() => void run()} className={cn(button, "bg-chat-danger text-chat-screen")}>
              {labels.resetConfirm}
            </button>
            <button type="button" disabled={busy} onClick={() => setConfirming(false)} className={cn(button, "bg-chat-surface-raised")}>
              {labels.cancel}
            </button>
          </>
        ) : (
          <button type="button" data-testid="mail-reset-start" onClick={() => setConfirming(true)} className={cn(button, "bg-chat-surface-raised")}>
            {labels.reset}
          </button>
        )}
      </div>
    </div>
  );
}
