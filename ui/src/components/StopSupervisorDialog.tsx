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
  return (
    <Dialog open={question !== null} onOpenChange={(open) => (open ? undefined : question?.answer(false))}>
      <DialogContent
        className="max-w-md"
        // Focus starts on Cancel: Enter right after the question opens must not stop anything. It is
        // moved here, not by `autoFocus`: an autoFocused child takes focus before the dialog records
        // the control that had it, so closing gave focus back to the gone Cancel button (the body).
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          cancel.current?.focus();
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
