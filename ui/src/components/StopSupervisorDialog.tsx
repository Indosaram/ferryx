import { useEffect, useSyncExternalStore } from "react";

import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";
import { stopSupervisorQuestion } from "../lib/supervisorSession";

const COPY: Readonly<Record<MailLanguage, { title: string; cancel: string; stop: string }>> = {
  en: { title: "Stop supervisor", cancel: "Cancel", stop: "Stop supervisor" },
  ko: { title: "수퍼바이저 중지", cancel: "취소", stop: "수퍼바이저 중지" },
};

/** The app's own dialog for `confirmStopSupervisor`; mounted once by the desktop and the phone app. */
export function StopSupervisorDialog({ language = resolveMailLanguage() }: { language?: MailLanguage }) {
  const question = useSyncExternalStore(stopSupervisorQuestion.subscribe, stopSupervisorQuestion.current);
  useEffect(() => {
    if (!question) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      question.answer(false);
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [question]);
  if (!question) return null;
  const copy = COPY[language];
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm" onMouseDown={() => question.answer(false)}>
      <div
        role="dialog"
        aria-modal="true"
        aria-label={copy.title}
        className="w-full max-w-md animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-elevation-4"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <header className="border-b border-border px-4 py-3 text-sm font-semibold text-foreground">{copy.title}</header>
        <div className="selectable space-y-4 p-4 text-xs">
          <p className="text-muted-foreground">{question.message}</p>
          <div className="flex justify-end gap-2">
            <button type="button" onClick={() => question.answer(false)} className="rounded-md px-3 py-2 text-muted-foreground hover:bg-accent hover:text-foreground">
              {copy.cancel}
            </button>
            <button type="button" onClick={() => question.answer(true)} className="rounded-md bg-destructive px-3 py-2 font-semibold text-destructive-foreground">
              {copy.stop}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
