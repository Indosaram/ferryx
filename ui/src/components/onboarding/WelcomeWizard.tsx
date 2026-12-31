import { useEffect, useRef, useState } from "react";
import { Check, X } from "lucide-react";

import type { ResolvedAgent } from "../../lib/agentsSettings";
import { cn } from "../../lib/cn";
import type { OnboardingStepId } from "../../lib/onboarding";
import type { SetupProject } from "../../lib/supervisorSetupModel";
import type { RegisteredProject } from "../../lib/tauri";
import type { CliLauncherStatus, Worktree } from "../../lib/types";
import type { WorktreeAgentLaunch } from "../ProjectDialogs";
import { Button } from "../ui/button";
import { IconButton } from "../ui/IconButton";
import { AccountStep } from "./AccountStep";
import { AgentsCliStep } from "./AgentsCliStep";
import { CliStep } from "./CliStep";
import { FeaturesStep } from "./FeaturesStep";
import { FirstProjectStep } from "./FirstProjectStep";
import { IntroStep } from "./IntroStep";
import { PhoneStep } from "./PhoneStep";
import { SupervisorStep } from "./SupervisorStep";
import { TryWorktreeStep } from "./TryWorktreeStep";

export type WelcomeWizardProps = {
  steps: readonly OnboardingStepId[];
  doneSteps?: readonly OnboardingStepId[];
  agents: ReadonlyArray<ResolvedAgent>;
  isMac: boolean;
  onAddProject: () => void;
  onStepCompleted: (step: OnboardingStepId) => void;
  onFinish: () => void;
  onSkip: () => void;
  onRemindLater: () => void;
  loadCliStatus?: () => Promise<CliLauncherStatus>;
  installCli?: () => Promise<CliLauncherStatus>;
  initialStepIndex?: number;
  /** The local project the "try" step creates its first worktree in, when there is one. */
  tryProject?: RegisteredProject | null;
  /** Registered local projects the supervisor step maps. */
  supervisorProjects?: readonly SetupProject[];
  defaultAgentId?: string | null;
  onTryWorktreeCreated?: (worktree: Worktree, launch?: WorktreeAgentLaunch) => void | Promise<void>;
  /** Whether advanced entry points (Supervisor, Browser) are enabled for this install. */
  advancedFeatures?: boolean;
  /** Notifies the host shell immediately when the CLI launcher is installed during onboarding. */
  onCliInstalled?: (status: CliLauncherStatus) => void;
};

const STEP_TITLES: Record<OnboardingStepId, string> = {
  account: "Sign in",
  intro: "Welcome",
  features: "Features",
  agents: "Agents",
  cli: "Command line",
  project: "First project",
  supervisor: "Supervisor",
  try: "First worktree",
  phone: "Phone",
};

const STEP_HEADINGS: Record<OnboardingStepId, string> = {
  account: "Sign in to Ferryx",
  intro: "Set up Ferryx",
  features: "What Ferryx does",
  agents: "Choose your default agent",
  cli: "Install the command-line tool",
  project: "Open your first project",
  supervisor: "Let the supervisor run your work",
  try: "Try your first worktree",
  phone: "Connect your phone",
};

function clampStepIndex(index: number, total: number): number {
  if (total <= 0) return 0;
  if (!Number.isFinite(index) || index <= 0) return 0;
  if (index >= total) return total - 1;
  return Math.floor(index);
}

export function WelcomeWizard(props: WelcomeWizardProps): JSX.Element | null {
  const {
    steps,
    doneSteps = [],
    agents,
    isMac,
    onAddProject,
    onStepCompleted,
    onFinish,
    onSkip,
    onRemindLater,
    loadCliStatus,
    installCli,
    initialStepIndex = 0,
    tryProject = null,
    supervisorProjects = [],
    defaultAgentId = null,
    onTryWorktreeCreated,
    advancedFeatures,
    onCliInstalled,
  } = props;

  const [stepIndex, setStepIndex] = useState(() =>
    clampStepIndex(initialStepIndex, steps.length),
  );
  const [phonePaired, setPhonePaired] = useState(() =>
    doneSteps.includes("phone"),
  );
  const [supervisorReady, setSupervisorReady] = useState(() =>
    doneSteps.includes("supervisor"),
  );
  const [completedInSession, setCompletedInSession] = useState<ReadonlySet<OnboardingStepId>>(
    () => new Set(doneSteps),
  );
  // True while the try step creates its worktree; the footer waits for it.
  const [tryBusy, setTryBusy] = useState(false);

  const panelRef = useRef<HTMLDivElement>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);

  const currentStepIndex = clampStepIndex(stepIndex, steps.length);
  const currentStep = steps[currentStepIndex];
  const isFirst = currentStepIndex === 0;
  const isLast = currentStepIndex === steps.length - 1;
  const doneCount = steps.filter(
    (stepId) => doneSteps.includes(stepId) || completedInSession.has(stepId),
  ).length;
  // Optional steps record themselves when their action succeeds (a paired phone, a created
  // worktree); leaving one before that is a skip and is not recorded as completed. The account
  // step works the same way (AccountStep's onLinked records it), but it keeps its "Continue"
  // affordance when unlinked: the lede invites signing in and every step after it is optional.
  const skippingOptional =
    (currentStep === "phone" && !phonePaired) ||
    (currentStep === "supervisor" && !supervisorReady) ||
    currentStep === "try";
  const recordsOnNext = !skippingOptional && currentStep !== "account";

  useEffect(() => {
    headingRef.current?.focus({ preventScroll: true });
  }, [currentStepIndex]);

  useEffect(() => {
    const onWindowKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onRemindLater();
      }
    };
    window.addEventListener("keydown", onWindowKeyDown);
    return () => window.removeEventListener("keydown", onWindowKeyDown);
  }, [onRemindLater]);

  if (steps.length === 0 || !currentStep) {
    return null;
  }

  const recordCompleted = (step: OnboardingStepId) => {
    setCompletedInSession((prev) => {
      if (prev.has(step)) return prev;
      const next = new Set(prev);
      next.add(step);
      return next;
    });
    onStepCompleted(step);
  };

  const handleNext = () => {
    if (recordsOnNext) recordCompleted(currentStep);
    setStepIndex((prev) => Math.min(steps.length - 1, prev + 1));
  };

  const handleBack = () => {
    setStepIndex((prev) => Math.max(0, prev - 1));
  };

  const handleFinish = () => {
    // Optional steps the user leaves early record nothing (a skip), so finishing
    // only marks the step when its action already succeeded.
    if (recordsOnNext) {
      recordCompleted(currentStep);
    }
    onFinish();
  };

  const handleKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      onRemindLater();
      return;
    }

    if (event.key === "Tab") {
      const panel = panelRef.current;
      if (!panel) return;

      const focusable = panel.querySelectorAll<HTMLElement>(
        'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
      );
      if (focusable.length === 0) return;

      const first = focusable[0];
      const last = focusable[focusable.length - 1];

      if (event.shiftKey) {
        if (document.activeElement === first || !panel.contains(document.activeElement)) {
          event.preventDefault();
          last.focus();
        }
      } else {
        if (document.activeElement === last || !panel.contains(document.activeElement)) {
          event.preventDefault();
          first.focus();
        }
      }
    }
  };

  const getLedeText = (step: OnboardingStepId): string => {
    switch (step) {
      case "account":
        return "Sign in with your email and this computer is linked to your account, so you can open its worktrees from your phone. Optional: every step after this one can be skipped.";
      case "intro":
        return "A short setup. Sign in first, then the few steps that make this computer yours.";
      case "features":
        return "The parts you'll use every day. You are done with setup; this is a tour.";
      case "agents":
        return "New agent tabs start with this one. You can switch per tab, or change it later in Settings > Agents.";
      case "cli":
        return "Optional. Use ferryx from any terminal. You can also install it later in Settings > General.";
      case "project":
        return "Start with a folder on this computer. You can also connect SSH or paired machines from the dialog.";
      case "supervisor":
        return "Optional. Turn it on once and it picks up requests, runs them in your projects, and checks in when it needs you.";
      case "try":
        return "Optional. A worktree is an isolated checkout of your project with its own branch and agent tab.";
      case "phone":
        return "Optional. Pair your phone to follow and answer agents away from your desk.";
    }
  };

  const renderStepContent = () => {
    switch (currentStep) {
      case "account":
        return (
          <AccountStep
            onLinked={() => recordCompleted("account")}
          />
        );
      case "intro":
        return <IntroStep steps={steps} />;
      case "features":
        return <FeaturesStep isMac={isMac} />;
      case "agents":
        return <AgentsCliStep agents={agents} />;
      case "cli":
        return (
          <CliStep
            loadCliStatus={loadCliStatus}
            installCli={installCli}
            advancedFeatures={advancedFeatures}
            onInstalled={onCliInstalled}
          />
        );
      case "try":
        return (
          <TryWorktreeStep
            project={onTryWorktreeCreated ? tryProject : null}
            agents={agents}
            defaultAgentId={defaultAgentId}
            onCreated={(worktree, launch) => onTryWorktreeCreated?.(worktree, launch)}
            onBusyChange={setTryBusy}
            onFinish={() => {
              recordCompleted("try");
              if (currentStepIndex < steps.length - 1) {
                setStepIndex((prev) => Math.min(steps.length - 1, prev + 1));
              } else {
                onFinish();
              }
            }}
          />
        );
      case "project":
        return (
          <FirstProjectStep
            onAddProject={() => {
              onAddProject();
            }}
          />
        );
      case "phone":
        return (
          <PhoneStep
            paired={phonePaired}
            onPaired={() => {
              setPhonePaired(true);
              recordCompleted("phone");
            }}
          />
        );
      case "supervisor":
        return (
          <SupervisorStep
            projects={supervisorProjects}
            onReady={() => {
              setSupervisorReady(true);
              recordCompleted("supervisor");
            }}
          />
        );
      default:
        return null;
    }
  };

  return (
    <div
      onKeyDown={handleKeyDown}
      className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-sm p-4"
    >
      <div
        ref={panelRef}
        role="dialog"
        aria-modal="true"
        aria-label="Welcome to Ferryx"
        className="flex w-full max-w-3xl max-h-[min(40rem,90vh)] overflow-hidden rounded-lg border border-border bg-card shadow-lg sm:grid sm:grid-cols-[13rem_1fr] sm:grid-rows-[minmax(0,1fr)]"
      >
        <div className="hidden sm:flex min-h-0 flex-col border-r border-border bg-background/40 p-4">
          <div className="flex items-center gap-1.5 mb-4">
            <span className="text-[13px] font-semibold text-foreground">
              Ferryx
            </span>
            <span className="text-[11px] text-muted-foreground">Setup</span>
          </div>

          <ol aria-label="Setup steps" className="space-y-1">
            {steps.map((stepId, index) => {
              const isCurrent = index === currentStepIndex;
              const isDone =
                !isCurrent &&
                (doneSteps.includes(stepId) || completedInSession.has(stepId));
              return (
                <li
                  key={stepId}
                  data-testid={`onboarding-rail-${stepId}`}
                  aria-current={isCurrent ? "step" : undefined}
                  className={cn(
                    "h-8 rounded-md px-2 flex items-center gap-2 text-[12px]",
                    isCurrent
                      ? "bg-accent text-foreground"
                      : "text-muted-foreground",
                  )}
                >
                  <span className="size-4 flex items-center justify-center shrink-0">
                    {isDone ? (
                      <Check
                        className="size-3.5 text-status-success"
                        aria-hidden="true"
                      />
                    ) : (
                      <span
                        className={cn(
                          "text-[11px]",
                          isCurrent
                            ? "font-medium text-foreground"
                            : "text-muted-foreground",
                        )}
                      >
                        {index + 1}
                      </span>
                    )}
                  </span>
                  <span className="truncate">{STEP_TITLES[stepId] ?? stepId}</span>
                </li>
              );
            })}
          </ol>

          <p className="mt-auto pt-4 text-[11px] text-muted-foreground">
            {"You can reopen this from Settings > Permissions."}
          </p>
        </div>

        <div className="flex min-h-0 min-w-0 flex-col">
          <div className="flex items-start justify-between gap-4 px-4 pt-5 sm:px-6">
            <div className="min-w-0 flex-1">
              <div className="flex items-center justify-between gap-2 sm:justify-start">
                <span className="sm:hidden text-[12px] font-medium text-muted-foreground">
                  {STEP_TITLES[currentStep]}
                </span>
                <span
                  data-testid="onboarding-step-indicator"
                  className="text-[11px] font-medium text-muted-foreground"
                >
                  {`Step ${currentStepIndex + 1} of ${steps.length}`}
                </span>
              </div>

              <div
                data-testid="onboarding-progress"
                data-done={doneCount}
                data-total={steps.length}
                aria-hidden="true"
                className="mt-2 h-1 w-full overflow-hidden rounded-full bg-border"
              >
                <div
                  className="h-full rounded-full bg-foreground transition-[width] duration-300"
                  style={{ width: `${(doneCount / steps.length) * 100}%` }}
                />
              </div>
              <h2
                id="welcome-step-heading"
                ref={headingRef}
                tabIndex={-1}
                className="mt-1.5 text-[17px] font-semibold tracking-tight text-foreground outline-none"
              >
                {STEP_HEADINGS[currentStep]}
              </h2>
              <p className="mt-1 max-w-[52ch] text-[13px] leading-relaxed text-muted-foreground">
                {getLedeText(currentStep)}
              </p>
            </div>

            <IconButton
              label="Remind me later"
              data-testid="onboarding-remind-later"
              onClick={onRemindLater}
              size="sm"
            >
              <X className="size-4" />
            </IconButton>
          </div>

          <div
            key={currentStep}
            className="min-h-0 flex-1 overflow-y-auto px-4 py-4 animate-enter motion-reduce:animate-none sm:px-6"
          >
            {renderStepContent()}
          </div>

          <div className="flex items-center justify-between gap-3 border-t border-border px-4 py-3 sm:px-6">
            <Button
              variant="ghost"
              size="sm"
              data-testid="onboarding-skip"
              disabled={tryBusy}
              onClick={onSkip}
              className="text-muted-foreground hover:text-foreground"
            >
              Skip setup
            </Button>

            <div className="flex items-center gap-2">
              {!isFirst ? (
                <Button
                  variant="ghost"
                  size="sm"
                  data-testid="onboarding-back"
                  disabled={tryBusy}
                  onClick={handleBack}
                >
                  Back
                </Button>
              ) : null}

              {isLast ? (
                <Button
                  size="sm"
                  data-testid="onboarding-finish"
                  disabled={tryBusy}
                  onClick={handleFinish}
                  className="min-w-24"
                >
                  {skippingOptional ? "Skip" : "Done"}
                </Button>
              ) : (
                <Button
                  size="sm"
                  data-testid="onboarding-next"
                  disabled={tryBusy}
                  onClick={handleNext}
                  className="min-w-24"
                >
                  {skippingOptional ? "Skip" : "Continue"}
                </Button>
              )}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
