import { useRef, useSyncExternalStore } from "react";

import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";
import { stopSupervisorQuestion } from "../lib/supervisorSession";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "./ui/dialog";

const COPY: Readonly<Record<MailLanguage, { title: string; cancel: string; stop: string }>> = {
  en: { title: "Stop supervisor", cancel: "Cancel", stop: "Stop supervisor" },
  ko: { title: "수퍼바이저 중지", cancel: "취소", stop: "수퍼바이저 중지" },
};

/**
 * The app's own dialog for `confirmStopSupervisor`; mounted once by the desktop and the phone app.
 * The shared dialog moves focus in, keeps it there, closes on Escape and gives focus back to the
 * control that had it when the question opened.
 */
export function StopSupervisorDialog({ language = resolveMailLanguage() }: { language?: MailLanguage }) {
  const question = useSyncExternalStore(stopSupervisorQuestion.subscribe, stopSupervisorQuestion.current);
  const copy = COPY[language];
  const cancel = useRef<HTMLButtonElement>(null);
  const opener = useRef<HTMLElement | null>(null);
  return (
    <Dialog open={question !== null} onOpenChange={(open) => (open ? undefined : question?.answer(false))}>
      <DialogContent
        className="max-w-md"
        // Focus starts on Cancel: Enter right after the question opens must not stop anything. The
        // dialog has no Trigger, and Radix gives focus back only to a Trigger on close, so the control
        // that had focus when the question opened is kept here and focused again on close.
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          opener.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
          cancel.current?.focus();
        }}
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          if (opener.current?.isConnected) opener.current.focus();
          opener.current = null;
        }}
      >
        <DialogTitle>{copy.title}</DialogTitle>
        <DialogDescription>{question?.message ?? ""}</DialogDescription>
        <div className="flex justify-end gap-2">
          <button ref={cancel} type="button" onClick={() => question?.answer(false)} className="rounded-md px-3 py-2 text-xs text-muted-foreground hover:bg-accent hover:text-foreground">
            {copy.cancel}
          </button>
          <button type="button" onClick={() => question?.answer(true)} className="rounded-md bg-destructive px-3 py-2 text-xs font-semibold text-destructive-foreground">
            {copy.stop}
          </button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
