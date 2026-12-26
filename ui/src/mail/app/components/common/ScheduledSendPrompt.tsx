import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import type { SendLaterChange, SendLaterItem } from "../../types";
import "../../theme/app.css";
import { announceScheduleChanged, phoneMail, phoneScheduleNotice, SCHEDULE_CHANGED_EVENT, type PhoneMail } from "../../scheduled_confirm";
import { SCHEDULED_TAP_EVENT, takeScheduledTap } from "../../scheduled_link";
import { pinMailApi, pinMailTransport } from "../../../shellTransport";
import { MailToasterIdContext, useMailPaneVisible } from "../../pane_scope";
import { Toaster, useToast } from "../ui/Toast";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";
import { mailErrorMessage } from "../../mail_errors";
import { SchedulePicker } from "./SchedulePicker";
import { useHandoffToast } from "./ScheduleHandoffPanel";
import { handOffSchedule, ScheduleComputerContext, useHandoffAccounts, useScheduleComputer, type ScheduleComputer } from "../../schedule_handoff";

/** setTimeout's largest delay. */
const MAX_TIMER_MS = 2_147_483_647;

/**
 * The due prompt of a phone's `confirm` rows: shown in front at the due time, on a notification
 * tap and, for anything overdue, on the next open. It also keeps the OS notifications in step.
 */
export function ScheduledSendPrompt({ refreshKey }: { readonly refreshKey: number }) {
  const mail = phoneMail();
  return mail ? <PhonePrompt mail={mail} refreshKey={refreshKey} takesTaps /> : null;
}

/**
 * The same prompt while the phone app is open outside Mail. It reads this phone's store without
 * binding it for the rest of the app. A notification tap is left to Mail, which the tap opens.
 */
export function ShellScheduledSendPrompt({ mail, computer }: {
  readonly mail: PhoneMail;
  readonly computer: ScheduleComputer | null;
}) {
  return (
    <ScheduleComputerContext.Provider value={computer}>
      <MailToasterIdContext.Provider value="ferryx-mail-due">
        <PhonePrompt mail={mail} refreshKey={0} takesTaps={false} />
        <Toaster richColors />
      </MailToasterIdContext.Provider>
    </ScheduleComputerContext.Provider>
  );
}

function recipients(json: string): string {
  try {
    const parsed: unknown = JSON.parse(json);
    return Array.isArray(parsed) ? parsed.join(", ") : json;
  } catch {
    return json;
  }
}

function PhonePrompt({ mail, refreshKey, takesTaps }: {
  readonly mail: PhoneMail;
  readonly refreshKey: number;
  readonly takesTaps: boolean;
}) {
  const { t } = useTranslation();
  const { toast } = useToast();
  // This store's rows only: a load that finishes after a source switch must not read another
  // store and withdraw this phone's notifications.
  const [source] = useState(() => pinMailApi(api, pinMailTransport(mail)));
  const [local] = useState(() => mail);
  // A hidden mail pane stays mounted; the shell's prompt is the one in front then.
  const visible = useMailPaneVisible();
  const computer = useScheduleComputer();
  const eligible = useHandoffAccounts(local, computer);
  const reportHandoff = useHandoffToast();
  const [items, setItems] = useState<SendLaterItem[]>([]);
  const [now, setNow] = useState(() => Date.now());
  const [dismissed, setDismissed] = useState<ReadonlySet<string>>(() => new Set());
  const [tapped, setTapped] = useState<string | null>(null);
  const [picking, setPicking] = useState(false);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const warnedRef = useRef(false);
  const loading = useRef<Promise<void>>(Promise.resolve());

  // One load after another, so an older list never overwrites a newer set of notifications.
  const reload = useCallback(() => {
    loading.current = loading.current.then(async () => {
      try {
        const rows = await source.listScheduledSends();
        const waiting = rows.filter((row) => row.mode === "confirm" && row.status === "pending");
        setItems(waiting);
        setNow(Date.now());
        const { permission } = await mail.syncScheduleNotifications(
          waiting.map((row) => ({
            id: row.id,
            dueAtMs: new Date(row.scheduled_at).getTime(),
            title: t("scheduleConfirm.title"),
            body: row.subject || t("scheduleConfirm.noSubject"),
          })),
        );
        if (!permission && !warnedRef.current) {
          warnedRef.current = true;
          toast("warning", t("scheduleConfirm.permissionDenied"));
        }
      } catch (error) {
        console.warn("[mail] scheduled notices were not updated", error);
      }
    });
  }, [mail, source, t, toast]);

  useEffect(() => {
    void mail
      .setOutboxNotice(t("scheduleConfirm.outboxTitle"), t("scheduleConfirm.outboxBody"))
      .catch((error: unknown) => console.warn("[mail] unsent notice text was not set", error));
  }, [mail, t]);

  useEffect(() => {
    reload();
  }, [reload, refreshKey]);

  useEffect(() => {
    const changed = () => {
      // A new schedule is worth warning about again.
      warnedRef.current = false;
      reload();
    };
    const shown = () => {
      if (document.visibilityState !== "visible") return;
      // "Later" lasts until the next open.
      setDismissed(new Set());
      reload();
    };
    const tap = () => {
      if (!takesTaps) return;
      const id = takeScheduledTap();
      if (!id) return;
      setTapped(id);
      setDismissed(new Set());
      reload();
    };
    window.addEventListener(SCHEDULE_CHANGED_EVENT, changed);
    window.addEventListener(SCHEDULED_TAP_EVENT, tap);
    document.addEventListener("visibilitychange", shown);
    // A tap that started the app arrived before this mounted.
    tap();
    return () => {
      window.removeEventListener(SCHEDULE_CHANGED_EVENT, changed);
      window.removeEventListener(SCHEDULED_TAP_EVENT, tap);
      document.removeEventListener("visibilitychange", shown);
    };
  }, [reload, takesTaps]);

  useEffect(() => {
    const upcoming = items.map((item) => new Date(item.scheduled_at).getTime()).filter((at) => at > now);
    if (upcoming.length === 0) return;
    const timer = setTimeout(() => setNow(Date.now()), Math.min(Math.min(...upcoming) - Date.now(), MAX_TIMER_MS));
    return () => clearTimeout(timer);
  }, [items, now]);

  const due = items.filter(
    (item) => !dismissed.has(item.id) && (item.id === tapped || new Date(item.scheduled_at).getTime() <= now),
  );
  const current = due.find((item) => item.id === tapped) ?? due[0];
  if (!current || !visible) return null;

  const later = () => {
    setTapped(null);
    setDismissed((previous) => new Set(previous).add(current.id));
  };

  const act = async (work: () => Promise<void>) => {
    // A ref, not state: a second tap can arrive before the next render.
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    try {
      await work();
    } catch (error) {
      toast("error", mailErrorMessage(error, t("compose.failedToSend")));
    } finally {
      busyRef.current = false;
      setBusy(false);
      setTapped(null);
      announceScheduleChanged();
    }
  };

  const sendNow = () =>
    act(async () => {
      const answer = await source.sendScheduledNow(current.id);
      // Not claimed and no longer waiting: it was sent or cancelled somewhere else meanwhile.
      if (!answer.changed && answer.status !== "sending") toast("warning", t("app.undoTooLate"));
      // Back in the queue: the attempt failed before anything left. Sent and uncertain are
      // reported by the scheduler's own events.
      if (answer.changed && answer.status === "pending") {
        later();
        toast("warning", t("scheduleConfirm.notSent"));
      }
    });

  const cancel = () =>
    act(async () => {
      // `cancelled` is false when the row was already sent or claimed.
      const answer = (await source.cancelScheduledSend(current.id)) as unknown as SendLaterChange | undefined;
      if (answer?.cancelled === false) toast("warning", t("app.undoTooLate"));
    });

  const reschedule = (scheduledAt: string) => {
    setPicking(false);
    void act(async () => {
      const answer = await source.rescheduleScheduledSend(current.id, scheduledAt);
      if (!answer.changed) toast("warning", t("app.undoTooLate"));
    });
  };

  const button =
    "mail-pressable flex min-h-11 w-full items-center justify-center rounded-lg px-3 text-sm font-medium disabled:opacity-50";

  if (picking) {
    return (
      <SchedulePicker isOpen notice={phoneScheduleNotice(t)} onSchedule={reschedule} onClose={() => setPicking(false)} />
    );
  }

  return (
    <Dialog open onOpenChange={(open) => { if (!open && !busy) later(); }}>
      <DialogContent className="flex max-h-[85vh] w-96 max-w-[calc(100%-2rem)] flex-col gap-3 overflow-y-auto break-words rounded-2xl border border-border bg-background p-4">
        <DialogTitle className="text-sm font-semibold text-foreground">{t("scheduleConfirm.title")}</DialogTitle>
        <DialogDescription className="text-xs text-muted-foreground">
          {t("scheduleConfirm.to", { to: recipients(current.to_addresses) })}
        </DialogDescription>
        <p className="text-sm font-medium text-foreground">{current.subject || t("scheduleConfirm.noSubject")}</p>
        <div className="min-h-24 shrink-0 max-h-[40vh] overflow-y-auto whitespace-pre-wrap break-words text-sm text-muted-foreground">
          {current.body_text}
        </div>
        {current.last_error ? (
          <p role="alert" className="text-xs text-status-warning-on">{t("scheduleConfirm.notSent")}</p>
        ) : null}
        <button type="button" disabled={busy} onClick={() => void sendNow()} className={`${button} bg-primary text-primary-foreground`}>
          {t("scheduleConfirm.sendNow")}
        </button>
        {computer && eligible.has(current.account_id) ? (
          <button
            type="button"
            disabled={busy}
            onClick={() => void act(async () => reportHandoff(await handOffSchedule(local, computer, current.id)))}
            className={`${button} border border-border text-foreground`}
          >
            {t("scheduleHandoff.offer", { computer: computer.label })}
          </button>
        ) : null}
        <button type="button" disabled={busy} onClick={() => setPicking(true)} className={`${button} border border-border text-foreground`}>
          {t("scheduleConfirm.changeTime")}
        </button>
        <button type="button" disabled={busy} onClick={() => void cancel()} className={`${button} text-muted-foreground`}>
          {t("scheduleConfirm.cancel")}
        </button>
      </DialogContent>
    </Dialog>
  );
}
