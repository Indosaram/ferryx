import { useCallback, useEffect, useMemo, useState } from "react";
import { ChevronDown, ChevronUp, Loader2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import type { AgentSendQueueItem, SendLaterChange, SendLaterItem } from "../../types";
import { announceScheduleChanged } from "../../scheduled_confirm";
import { tr } from "../../i18n/language";
import { mailErrorMessage } from "../../mail_errors";
import { useToast } from "../ui/Toast";
import { useConfirm } from "../ui/ConfirmDialog";

/**
 * Outgoing mail the user can still stop or must look at:
 * - agent sends inside their undo window (A2, contract C3) with a countdown and Cancel;
 * - scheduled sends that failed, could not be confirmed, or are stuck (B2) with Retry and Cancel;
 * - pending scheduled sends, collapsed behind a count.
 * Refreshed on scheduler events and on a slow timer; the countdown ticks locally.
 */
interface OutgoingQueuePanelProps {
  /** Rows this surface shows elsewhere (its own undo-send toast). */
  readonly hiddenScheduledIds?: ReadonlySet<string>;
  readonly accountLabel?: (accountId: string) => string | undefined;
  /** Bumped by the shell on every scheduler event (`send-later-*`, `agent-send-*`). */
  readonly refreshKey?: number;
}

const REFRESH_MS = 15_000;

function needsAttention(item: SendLaterItem): boolean {
  return item.status === "failed" || item.status === "uncertain" || (item.status === "sending" && item.stuck === true);
}

function recipients(raw: string | string[]): string {
  if (Array.isArray(raw)) return raw.join(", ");
  try {
    const parsed = JSON.parse(raw) as unknown;
    return Array.isArray(parsed) ? parsed.join(", ") : raw;
  } catch {
    return raw;
  }
}

export function OutgoingQueuePanel({ hiddenScheduledIds, accountLabel, refreshKey = 0 }: OutgoingQueuePanelProps) {
  const { t, i18n } = useTranslation();
  const { toast } = useToast();
  const confirm = useConfirm();
  const [agentQueue, setAgentQueue] = useState<AgentSendQueueItem[]>([]);
  const [scheduled, setScheduled] = useState<SendLaterItem[]>([]);
  const [busy, setBusy] = useState<ReadonlySet<string>>(new Set());
  const [showPending, setShowPending] = useState(false);
  const [now, setNow] = useState(() => Date.now());

  const refresh = useCallback(async () => {
    const [agents, rows] = await Promise.allSettled([
      (async () => api.listAgentSendQueue())(),
      (async () => api.listScheduledSends())(),
    ]);
    if (agents.status === "fulfilled" && Array.isArray(agents.value)) setAgentQueue(agents.value.filter((item) => item.status === "pending"));
    if (rows.status === "fulfilled" && Array.isArray(rows.value)) setScheduled(rows.value);
  }, []);

  useEffect(() => {
    const timer = setInterval(() => void refresh(), REFRESH_MS);
    return () => clearInterval(timer);
  }, [refresh]);

  useEffect(() => {
    void refresh();
  }, [refresh, refreshKey]);

  useEffect(() => {
    if (agentQueue.length === 0) return;
    const tick = setInterval(() => setNow(Date.now()), 1_000);
    return () => clearInterval(tick);
  }, [agentQueue.length]);

  const run = async (id: string, action: () => Promise<unknown>, failure: string) => {
    setBusy((prev) => new Set(prev).add(id));
    try {
      await action();
    } catch (error) {
      toast("error", mailErrorMessage(error, failure));
    } finally {
      setBusy((prev) => {
        const next = new Set(prev);
        next.delete(id);
        return next;
      });
      void refresh();
      // A cancelled or retried row changes what the phone must notify.
      announceScheduleChanged();
    }
  };

  const cancelAgent = (id: string) =>
    run(
      id,
      async () => {
        const answer = await api.cancelAgentSend(id);
        toast(answer?.cancelled === false ? "warning" : "success", answer?.cancelled === false ? t("outgoing.agentTooLate") : t("outgoing.agentCancelled"));
      },
      t("outgoing.cancelFailed"),
    );
  const cancelScheduled = (id: string) =>
    run(
      id,
      async () => {
        const answer = (await api.cancelScheduledSend(id)) as unknown as SendLaterChange | undefined;
        if (answer && answer.changed === false && answer.status === "sending") {
          toast("warning", t("outgoing.alreadySending"));
        } else {
          toast("success", t("outgoing.scheduledCancelled"));
        }
      },
      t("outgoing.cancelFailed"),
    );
  const retryScheduled = async (item: SendLaterItem) => {
    // An uncertain row may already have reached the recipient: retrying can send it twice.
    if (item.status === "uncertain") {
      const ok = await confirm({
        title: t("outgoing.sendAgainTitle"),
        message: t("outgoing.sendAgainWarning"),
        confirmLabel: t("outgoing.sendAgain"),
        danger: true,
      });
      if (!ok) return;
    }
    await run(item.id, () => api.retryScheduledSend(item.id), t("outgoing.retryFailed"));
  };

  const visible = useMemo(
    () => scheduled.filter((item) => !hiddenScheduledIds?.has(item.id)),
    [scheduled, hiddenScheduledIds],
  );
  const attention = visible.filter(needsAttention);
  const pending = visible.filter((item) => item.status === "pending" || (item.status === "sending" && !item.stuck));

  if (agentQueue.length === 0 && attention.length === 0 && pending.length === 0) return null;

  const timeFormat = new Intl.DateTimeFormat(i18n.language, { dateStyle: "medium", timeStyle: "short" });
  const formatTime = (iso: string) => {
    const date = new Date(iso);
    return Number.isNaN(date.getTime()) ? iso : timeFormat.format(date);
  };
  const button =
    "inline-flex shrink-0 items-center justify-center gap-1.5 rounded-lg border border-border px-2.5 py-1 text-xs font-medium transition-colors hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-60 pointer-coarse:min-h-11";

  return (
    <section aria-label={t("outgoing.title")} className="w-full border-b border-border bg-muted/30 text-sm" data-mail-outgoing-queue>
      {agentQueue.length > 0 && (
        // The live region announces a send when it appears; the per-second countdown is visual only,
        // in its own badge that the subject cannot push out of view.
        <ul aria-live="polite" className="divide-y divide-border">
          {agentQueue.map((item) => {
            const seconds = Math.max(0, Math.ceil((item.send_at_ms - now) / 1000));
            const sentence = t("outgoing.agentSendingTo", {
              subject: item.subject || t("outgoing.noSubject"),
              to: recipients(item.to),
            });
            return (
              <li key={item.id} className="flex min-h-11 items-center gap-3 px-4 py-2" data-agent-send-id={item.id}>
                <span className="min-w-0 flex-1 truncate" title={sentence}>{sentence}</span>
                <span aria-hidden="true" className="shrink-0 rounded-md bg-background px-1.5 py-0.5 text-xs font-medium tabular-nums text-muted-foreground">
                  {t("outgoing.secondsLeft", { count: seconds })}
                </span>
                <button type="button" className={button} disabled={busy.has(item.id)} onClick={() => void cancelAgent(item.id)}>
                  {busy.has(item.id) && <Loader2 size={12} className="animate-spin" />}
                  {t("outgoing.cancel")}
                </button>
              </li>
            );
          })}
        </ul>
      )}
      {attention.length > 0 && (
        <ul role="alert" className="divide-y divide-border bg-status-warning-container text-status-warning-on">
          {attention.map((item) => (
            <li key={item.id} className="flex min-h-11 items-center gap-3 px-4 py-2" data-scheduled-send-id={item.id}>
              <span className="min-w-0 flex-1">
                <span className="block truncate">
                  {t(item.status === "failed" ? "outgoing.scheduledFailed" : item.status === "uncertain" ? "outgoing.scheduledUncertain" : "outgoing.scheduledStuck", {
                    subject: item.subject || t("outgoing.noSubject"),
                    to: recipients(item.to_addresses),
                  })}
                </span>
                {item.last_error && (
                  <details className="mt-0.5 text-xs opacity-80">
                    <summary className="cursor-pointer select-none">{tr("Details", "자세히")}</summary>
                    <p className="mt-0.5 select-text break-words font-mono text-[11px]">{item.last_error}</p>
                  </details>
                )}
                {accountLabel?.(item.account_id) && <span className="block truncate text-xs opacity-80">{accountLabel(item.account_id)}</span>}
              </span>
              <button type="button" className={button} disabled={busy.has(item.id)} onClick={() => void retryScheduled(item)}>
                {busy.has(item.id) && <Loader2 size={12} className="animate-spin" />}
                {item.status === "uncertain" ? t("outgoing.sendAgain") : t("outgoing.retry")}
              </button>
              <button type="button" className={button} disabled={busy.has(item.id)} onClick={() => void cancelScheduled(item.id)}>
                {t("outgoing.cancel")}
              </button>
            </li>
          ))}
        </ul>
      )}
      {pending.length > 0 && (
        <div>
          <button
            type="button"
            aria-expanded={showPending}
            onClick={() => setShowPending((open) => !open)}
            className="flex min-h-9 w-full items-center gap-2 px-4 py-1.5 text-left text-xs text-muted-foreground hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {showPending ? <ChevronUp size={12} aria-hidden="true" /> : <ChevronDown size={12} aria-hidden="true" />}
            {t("outgoing.scheduledCount", { count: pending.length })}
          </button>
          {showPending && (
            <ul className="divide-y divide-border">
              {pending.map((item) => (
                <li key={item.id} className="flex min-h-11 items-center gap-3 px-4 py-2" data-scheduled-send-id={item.id}>
                  <span className="min-w-0 flex-1 truncate">
                    {t("outgoing.scheduledFor", {
                      subject: item.subject || t("outgoing.noSubject"),
                      time: formatTime(item.scheduled_at),
                    })}
                  </span>
                  {item.status === "pending" && (
                    <button type="button" className={button} disabled={busy.has(item.id)} onClick={() => void cancelScheduled(item.id)}>
                      {t("outgoing.cancel")}
                    </button>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </section>
  );
}
