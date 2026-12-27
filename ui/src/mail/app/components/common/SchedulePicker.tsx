import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Clock, X } from "lucide-react";
import { useToast } from "../ui/Toast";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";

interface SchedulePickerProps {
  isOpen: boolean;
  onClose: () => void;
  onSchedule: (scheduledAt: string) => void;
  /** Stated before the choice, e.g. that a phone asks instead of sending. */
  notice?: string;
}

const QUICK_OPTIONS = [
  { labelKey: "compose.scheduleIn1Hour", hours: 1 },
  { labelKey: "compose.scheduleIn2Hours", hours: 2 },
  { labelKey: "compose.scheduleIn4Hours", hours: 4 },
  { labelKey: "compose.scheduleTomorrowMorning", nextDayHour: 9 },
  { labelKey: "compose.scheduleTomorrowAfternoon", nextDayHour: 14 },
  { labelKey: "compose.scheduleMondayMorning", days: "monday" as const },
] as const;

function computeScheduleDate(option: (typeof QUICK_OPTIONS)[number]): string {
  const now = new Date();
  if ("hours" in option && typeof option.hours === "number") {
    now.setHours(now.getHours() + option.hours);
  } else if ("nextDayHour" in option) {
    now.setDate(now.getDate() + 1);
    now.setHours(option.nextDayHour, 0, 0, 0);
  } else if (option.days === "monday") {
    const dayOfWeek = now.getDay();
    const daysUntilMonday = (1 - dayOfWeek + 7) % 7 || 7;
    now.setDate(now.getDate() + daysUntilMonday);
    now.setHours(9, 0, 0, 0);
  }
  return now.toISOString();
}

export function SchedulePicker({ isOpen, onClose, onSchedule, notice }: SchedulePickerProps) {
  const [customDate, setCustomDate] = useState("");
  const [customTime, setCustomTime] = useState("09:00");
  const { t } = useTranslation();
  const { toast } = useToast();

  const handleClose = () => {
    setCustomDate("");
    onClose();
  };

  const handleCustomSchedule = () => {
    if (!customDate) return;
    const dt = new Date(`${customDate}T${customTime}`);
    if (dt.getTime() <= Date.now()) {
      toast("error", t("compose.schedulePastTime"));
      return;
    }
    onSchedule(dt.toISOString());
  };

  return (
    <Dialog open={isOpen} onOpenChange={(open) => { if (!open) handleClose(); }}>
      <DialogContent hideDefaultClose className="max-h-[85vh] w-80 max-w-[calc(100%-2rem)] gap-0 overflow-y-auto rounded-2xl border border-border bg-background p-4 shadow-xl sm:rounded-2xl">
        <DialogDescription className="sr-only">{t("compose.scheduleSendDescription")}</DialogDescription>
        <div className="mb-3 flex items-center justify-between">
          <div className="flex items-center gap-2">
            <Clock size={16} className="text-status-warning-on" />
            <DialogTitle className="text-sm font-semibold text-foreground">{t("compose.scheduleSendTitle")}</DialogTitle>
          </div>
          <button
            type="button"
            onClick={handleClose}
            aria-label={t("common.close")}
            title={t("common.close")}
            className="mail-pressable flex h-8 w-8 items-center justify-center rounded-full text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:h-11 pointer-coarse:w-11"
          >
            <X size={14} />
          </button>
        </div>

        {notice ? <p className="mb-2 text-xs text-muted-foreground">{notice}</p> : null}

        <div className="space-y-1">
          {QUICK_OPTIONS.map((option) => (
            <button
              key={option.labelKey}
              type="button"
              onClick={() => onSchedule(computeScheduleDate(option))}
              className="flex min-h-10 pointer-coarse:min-h-11 w-full items-center rounded-lg px-3 text-left text-sm text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
            >
              {t(option.labelKey)}
            </button>
          ))}
        </div>

        <div className="mt-3 border-t border-border pt-3">
          <p className="mb-2 text-xs text-muted-foreground">{t("compose.scheduleCustomLabel")}</p>
          <div className="flex gap-2">
            <input
              type="date"
              value={customDate}
              onChange={(e) => setCustomDate(e.target.value)}
              className="min-w-0 flex-1 rounded-lg border border-border bg-card px-2 py-1.5 text-xs text-foreground focus:border-ring focus:outline-none"
            />
            <input
              type="time"
              value={customTime}
              onChange={(e) => setCustomTime(e.target.value)}
              className="w-32 shrink-0 rounded-lg border border-border bg-card px-2 py-1.5 text-xs text-foreground focus:border-ring focus:outline-none"
            />
          </div>
          <button
            type="button"
            onClick={handleCustomSchedule}
            disabled={!customDate}
            className="mail-pressable mt-2 flex h-9 w-full items-center justify-center rounded-lg bg-primary px-3 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50 pointer-coarse:h-11"
          >
            {t("compose.scheduleSendButton")}
          </button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
