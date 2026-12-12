import { useState, useEffect } from "react";
import { getMailItem, MAIL_ONBOARDING_COMPLETED_STORAGE_KEY } from "@/lib/storageKeys";
import { X, ChevronRight, ChevronLeft, Inbox, Search, PenLine, Settings, Sparkles, BrainCircuit } from "lucide-react";
import { Dialog, DialogContent, DialogTitle, DialogDescription } from "../ui/dialog";
import { useTranslation } from "react-i18next";

// `title` and `description` are i18n keys.
interface TourStep {
  title: string;
  description: string;
  icon: React.ReactNode;
}

const TOUR_STEPS: TourStep[] = [
  {
    title: "tour.steps.welcome.title",
    description: "tour.steps.welcome.description",
    icon: <Inbox size={24} className="text-primary" />,
  },
  {
    title: "tour.steps.smartInbox.title",
    description: "tour.steps.smartInbox.description",
    icon: <BrainCircuit size={24} className="text-status-working-on" />,
  },
  {
    title: "tour.steps.aiAssistant.title",
    description: "tour.steps.aiAssistant.description",
    icon: <Sparkles size={24} className="text-status-warning-on" />,
  },
  {
    title: "tour.steps.search.title",
    description: "tour.steps.search.description",
    icon: <Search size={24} className="text-status-success-on" />,
  },
  {
    title: "tour.steps.compose.title",
    description: "tour.steps.compose.description",
    icon: <PenLine size={24} className="text-primary" />,
  },
  {
    title: "tour.steps.customize.title",
    description: "tour.steps.customize.description",
    icon: <Settings size={24} className="text-muted-foreground" />,
  },
];

const STORAGE_KEY = MAIL_ONBOARDING_COMPLETED_STORAGE_KEY;

interface OnboardingTourProps {
  forceShow?: boolean;
  onComplete?: () => void;
}

export function OnboardingTour({ forceShow, onComplete }: OnboardingTourProps) {
  const { t } = useTranslation();
  const [step, setStep] = useState(0);
  const [visible, setVisible] = useState(false);

  useEffect(() => {
    if (forceShow) {
      setVisible(true);
      setStep(0);
      return;
    }
    const completed = getMailItem(STORAGE_KEY);
    if (!completed) {
      setVisible(true);
    }
  }, [forceShow]);

  function complete() {
    localStorage.setItem(STORAGE_KEY, "true");
    setVisible(false);
    onComplete?.();
  }

  function next() {
    if (step < TOUR_STEPS.length - 1) {
      setStep(step + 1);
    } else {
      complete();
    }
  }

  function prev() {
    if (step > 0) setStep(step - 1);
  }

  const currentStep = TOUR_STEPS[step];
  const isLast = step === TOUR_STEPS.length - 1;

  return (
    <Dialog open={visible} onOpenChange={(open) => !open && complete()}>
      <DialogContent hideDefaultClose className="w-[calc(100%-2rem)] max-w-md rounded-2xl border border-border bg-background p-6 shadow-2xl sm:rounded-2xl">
        <DialogTitle className="sr-only">{t(currentStep.title)}</DialogTitle>
        <DialogDescription className="sr-only">{t("tour.stepOf", { current: step + 1, total: TOUR_STEPS.length })}</DialogDescription>
        <div className="mb-6 flex items-start justify-between">
          <div className="flex h-12 w-12 items-center justify-center rounded-xl bg-card">
            {currentStep.icon}
          </div>
          <button
            type="button"
            onClick={complete}
            className="mail-pressable flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:h-11 pointer-coarse:w-11"
            aria-label={t("tour.skip")}
            title={t("tour.skip")}
          >
            <X size={18} />
          </button>
        </div>

        <h3 className="mb-2 text-lg font-semibold text-foreground">{t(currentStep.title)}</h3>
        <p className="mb-8 text-sm leading-relaxed text-muted-foreground">{t(currentStep.description)}</p>

        <div className="flex items-center justify-between">
          <div className="flex gap-1.5">
            {TOUR_STEPS.map((_, i) => (
              <div
                key={i}
                className={`h-1.5 rounded-full transition-[width,background-color] duration-200 ${
                  i === step ? "w-6 bg-primary" : "w-1.5 bg-muted"
                }`}
              />
            ))}
          </div>

          <div className="flex items-center gap-2">
            {step > 0 && (
              <button
                type="button"
                onClick={prev}
                className="mail-pressable flex h-9 items-center gap-1 rounded-lg px-3 text-sm text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11"
              >
                <ChevronLeft size={14} /> {t("common.back")}
              </button>
            )}
            <button
              type="button"
              onClick={next}
              className="mail-pressable flex h-9 items-center gap-1 rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground shadow-sm hover:bg-primary/90 pointer-coarse:h-11"
            >
              {isLast ? t("tour.getStarted") : t("tour.next")} {!isLast && <ChevronRight size={14} />}
            </button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
