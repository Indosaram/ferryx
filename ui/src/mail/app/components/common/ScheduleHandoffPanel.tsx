import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { mailErrorMessage } from "../../mail_errors";
import { SCHEDULE_CHANGED_EVENT, phoneMail, type PhoneMail } from "../../scheduled_confirm";
import {
  callMailOn,
  cancelOnComputer,
  copyHandoffToDraft,
  dropHandoff,
  handOffSchedule,
  refreshHandoff,
  rescheduleOnComputer,
  useHandoffAccounts,
  useScheduleComputer,
  type HandoffOutcome,
} from "../../schedule_handoff";
import type { SendLaterItem } from "../../types";
import { useConfirm } from "../ui/ConfirmDialog";
import { errorToastMessage, useToast } from "../ui/Toast";
import { SchedulePicker } from "./SchedulePicker";

const REFRESH_MS = 15_000;

/** A phone's scheduled mail that a computer can take over, or has. */
export function ScheduleHandoffPanel({ refreshKey }: { readonly refreshKey: number }) {
  const mail = phoneMail();
  return mail ? <Panel mail={mail} refreshKey={refreshKey} /> : null;
}

/** What to tell the user about an outcome; nothing when the row's own text says it. */
export function useHandoffToast(): (outcome: HandoffOutcome) => void {
  const { t } = useTranslation();
  const { toast } = useToast();
  return useCallback(
    (outcome: HandoffOutcome) => {
      if (outcome.kind === "refused") toast("error", errorToastMessage(outcome.reason, t("scheduleHandoff.refused")));
      else if (outcome.kind === "checking") toast("warning", t("scheduleHandoff.checking"));
      else if (outcome.kind === "owned" && outcome.state === "sent") toast("success", t("scheduleHandoff.sent"));
      else if (outcome.kind === "owned" && outcome.state === "sending") toast("warning", t("scheduleHandoff.sending"));
      else if (outcome.kind === "owned" && outcome.state === "uncertain") toast("warning", t("scheduleHandoff.uncertain"));
    },
    [t, toast],
  );
}

function Panel({ mail, refreshKey }: { readonly mail: PhoneMail; readonly refreshKey: number }) {
  const { t, i18n } = useTranslation();
  const { toast } = useToast();
  const report = useHandoffToast();
  const confirm = useConfirm();
  const computer = useScheduleComputer();
  // This phone's store, whatever is bound later.
  const [local] = useState(() => mail);
  const eligible = useHandoffAccounts(local, computer);
  const [rows, setRows] = useState<SendLaterItem[]>([]);
  const [busy, setBusy] = useState(false);
  const [picking, setPicking] = useState<SendLaterItem | null>(null);
  const queue = useRef<Promise<void>>(Promise.resolve());

  // One step after another, so a background refresh never overlaps a user's action.
  const enqueue = useCallback((work: () => Promise<void>) => {
    queue.current = queue.current.then(work).catch((error: unknown) => console.warn("[mail] handoff refresh failed", error));
    return queue.current;
  }, []);

  const list = useCallback(async () => {
    const all = await callMailOn<SendLaterItem[]>(local, "ListScheduledSends", [""]);
    setRows(all);
    return all;
  }, [local]);

  const reload = useCallback(
    () =>
      enqueue(async () => {
        const all = await list();
        if (!computer) return;
        let changed = false;
        for (const row of all) {
          if (row.handoff_host !== computer.key || (row.status !== "handing_off" && row.status !== "handed_off")) continue;
          // A settled failure or unknown result waits for the user.
          if (row.last_error) continue;
          try {
            await refreshHandoff(local, computer, row);
            changed = true;
          } catch (error) {
            console.warn("[mail] the computer did not answer", error);
          }
        }
        if (changed) await list();
      }),
    [computer, enqueue, list, local],
  );

  useEffect(() => {
    void reload();
  }, [reload, refreshKey]);

  useEffect(() => {
    const timer = setInterval(() => void reload(), REFRESH_MS);
    // Only the list: a refresh announces its own changes.
    const changed = () => void enqueue(async () => void (await list()));
    window.addEventListener(SCHEDULE_CHANGED_EVENT, changed);
    return () => {
      clearInterval(timer);
      window.removeEventListener(SCHEDULE_CHANGED_EVENT, changed);
    };
  }, [enqueue, list, reload]);

  const act = (work: () => Promise<void>) => {
    setBusy(true);
    void enqueue(async () => {
      try {
        await work();
      } catch (error) {
        toast("error", mailErrorMessage(error, t("scheduleHandoff.failed")));
      }
      await list();
    }).finally(() => setBusy(false));
  };

  const copy = async (row: SendLaterItem) => {
    const ok = await confirm({
      title: t("scheduleHandoff.copy"),
      message: t("scheduleHandoff.copyWarning"),
      confirmLabel: t("scheduleHandoff.copy"),
      danger: true,
    });
    if (!ok) return;
    act(async () => {
      const result = await copyHandoffToDraft(local, computer, row);
      if (result === "copied") toast("success", t("scheduleHandoff.copied"));
      else report({ kind: "owned", state: result });
    });
  };

  const offers = computer
    ? rows.filter((row) => row.mode === "confirm" && row.status === "pending" && eligible.has(row.account_id))
    : [];
  const handed = rows.filter((row) => row.status === "handing_off" || row.status === "handed_off");
  if (offers.length === 0 && handed.length === 0) return null;

  const timeFormat = new Intl.DateTimeFormat(i18n.language, { dateStyle: "medium", timeStyle: "short" });
  const button =
    "inline-flex min-h-11 items-center justify-center rounded-lg border border-border px-2.5 py-1 text-xs font-medium hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-60";

  return (
    <section aria-label={t("scheduleHandoff.title")} className="max-h-[40vh] w-full overflow-y-auto border-b border-border bg-muted/30 text-sm">
      <ul className="divide-y divide-border">
        {offers.map((row) => (
          <li key={row.id} data-handoff-offer={row.id} className="flex flex-wrap items-center gap-2 px-4 py-2">
            <span className="min-w-0 flex-1 break-words">{row.subject || t("scheduleConfirm.noSubject")}</span>
            <button type="button" className={button} disabled={busy} onClick={() => act(async () => report(await handOffSchedule(local, computer!, row.id)))}>
              {t("scheduleHandoff.offer", { computer: computer!.label })}
            </button>
          </li>
        ))}
        {handed.map((row) => {
          const owner = computer && computer.key === row.handoff_host ? computer : null;
          const unsure = row.last_error === "uncertain";
          const status =
            row.status === "handing_off"
              ? "scheduleHandoff.checking"
              : unsure
                ? "scheduleHandoff.uncertain"
                : row.last_error === "failed"
                  ? "scheduleHandoff.computerFailed"
                  : "scheduleHandoff.waiting";
          return (
            <li key={row.id} data-handoff-row={row.id} className="flex flex-wrap items-center gap-2 px-4 py-2">
              <span className="min-w-0 flex-1 basis-full break-words">
                <span className="block font-medium">{row.subject || t("scheduleConfirm.noSubject")}</span>
                <span role="status" className="block text-xs text-muted-foreground">
                  {t(status, { computer: row.handoff_label ?? "", time: timeFormat.format(new Date(row.scheduled_at)) })}
                </span>
              </span>
              {owner && !unsure ? (
                <>
                  <button type="button" className={button} disabled={busy} onClick={() => act(async () => report(await cancelOnComputer(local, owner, row, "released")))}>
                    {t("scheduleHandoff.takeBack")}
                  </button>
                  {row.status === "handed_off" && !row.last_error ? (
                    <button type="button" className={button} disabled={busy} onClick={() => setPicking(row)}>
                      {t("scheduleConfirm.changeTime")}
                    </button>
                  ) : null}
                  <button type="button" className={button} disabled={busy} onClick={() => act(async () => report(await cancelOnComputer(local, owner, row, "dropped")))}>
                    {t("scheduleConfirm.cancel")}
                  </button>
                </>
              ) : null}
              {unsure ? (
                <button type="button" className={button} disabled={busy} onClick={() => act(() => dropHandoff(local, row))}>
                  {t("scheduleHandoff.remove")}
                </button>
              ) : null}
              <button type="button" className={button} disabled={busy} onClick={() => void copy(row)}>
                {t("scheduleHandoff.copy")}
              </button>
            </li>
          );
        })}
      </ul>
      {picking && computer ? (
        <SchedulePicker
          isOpen
          onClose={() => setPicking(null)}
          onSchedule={(at) => {
            const row = picking;
            setPicking(null);
            act(async () => {
              if (!(await rescheduleOnComputer(local, computer, row, at))) toast("warning", t("app.undoTooLate"));
            });
          }}
        />
      ) : null}
    </section>
  );
}
