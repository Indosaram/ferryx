import { useEffect, useRef, useState } from "react";
import { Check, X } from "lucide-react";

import type { ResolvedAgent } from "../../lib/agentsSettings";
import { cn } from "../../lib/cn";
import type { OnboardingStepId } from "../../lib/onboarding";
import type { SetupProject } from "../../lib/supervisorSetupModel";
import type { RegisteredProject } from "../../lib/tauri";
import type { CliLauncherStatus, Worktree } from "../../lib/types";
import { localized, tr } from "../../mail/app/i18n/language";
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

const STEP_TITLES: Record<OnboardingStepId, string> = localized({
  en: {
    account: "Sign in",
    intro: "Welcome",
    features: "Features",
    agents: "Agents",
    cli: "Command line",
    project: "First project",
    supervisor: "Supervisor",
    try: "First worktree",
    phone: "Phone",
  },
  ko: {
    account: "로그인",
    intro: "시작",
    features: "기능",
    agents: "에이전트",
    cli: "명령줄",
    project: "첫 프로젝트",
    supervisor: "수퍼바이저",
    try: "첫 워크트리",
    phone: "휴대폰",
  },
});

const STEP_HEADINGS: Record<OnboardingStepId, string> = localized({
  en: {
    account: "Sign in to Ferryx",
    intro: "Set up Ferryx",
    features: "What Ferryx does",
    agents: "Choose your default agent",
    cli: "Install the command-line tool",
    project: "Open your first project",
    supervisor: "Let the supervisor run your work",
    try: "Try your first worktree",
    phone: "Connect your phone",
  },
  ko: {
    account: "Ferryx에 로그인",
    intro: "Ferryx 설정",
    features: "Ferryx의 주요 기능",
    agents: "기본 에이전트 선택",
    cli: "명령줄 도구 설치",
    project: "첫 프로젝트 열기",
    supervisor: "수퍼바이저가 작업을 처리하도록 설정",
    try: "첫 워크트리 사용해 보기",
    phone: "휴대폰 연결",
  },
});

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
  const [accountLinked, setAccountLinked] = useState(() =>
    doneSteps.includes("account"),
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
  const finishingWithoutAccount = currentStep === "account" && !accountLinked;
  // Optional steps record themselves when their action succeeds (a paired phone, a created
  // worktree); leaving one before that is a skip and is not recorded as completed.
  const skippingOptional =
    (currentStep === "phone" && !phonePaired) ||
    (currentStep === "supervisor" && !supervisorReady) ||
    currentStep === "try";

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
    if (!skippingOptional) recordCompleted(currentStep);
    setStepIndex((prev) => Math.min(steps.length - 1, prev + 1));
  };

  const handleBack = () => {
    setStepIndex((prev) => Math.max(0, prev - 1));
  };

  const handleFinish = () => {
    // Skipping sign-in must not record the account step as completed.
    if (!finishingWithoutAccount && !skippingOptional) {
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
        return tr(
          "Optional. Sign in with your email and this computer is linked to your account, so you can open its worktrees from your phone.",
          "선택 사항입니다. 이메일로 로그인하면 이 컴퓨터가 계정에 연결되어 휴대폰에서 워크트리를 열 수 있습니다.",
        );
      case "intro":
        return tr(
          "A short tour and setup. Signing in comes last and is optional.",
          "간단한 안내와 초기 설정입니다. 로그인은 마지막 단계이며 선택 사항입니다.",
        );
      case "features":
        return tr("The parts you'll use every day.", "매일 사용하게 될 핵심 기능입니다.");
      case "agents":
        return tr(
          "New agent tabs start with this one. You can switch per tab, or change it later in Settings > Agents.",
          "새 에이전트 탭은 선택한 에이전트로 시작됩니다. 탭마다 바꾸거나 나중에 설정 > 에이전트에서 변경할 수 있습니다.",
        );
      case "cli":
        return tr(
          "Optional. Use ferryx from any terminal. You can also install it later in Settings > General.",
          "선택 사항입니다. 어느 터미널에서나 ferryx를 사용할 수 있습니다. 나중에 설정 > 일반에서도 설치할 수 있습니다.",
        );
      case "project":
        return tr(
          "Start with a folder on this computer. You can also connect SSH or paired machines from the dialog.",
          "이 컴퓨터의 폴더로 시작하세요. 대화상자에서 SSH나 페어링된 컴퓨터도 연결할 수 있습니다.",
        );
      case "supervisor":
        return tr(
          "Optional. Turn it on once and it picks up requests, runs them in your projects, and checks in when it needs you.",
          "선택 사항입니다. 한 번 켜 두면 요청을 받아 프로젝트에서 실행하고 확인이 필요할 때 알려줍니다.",
        );
      case "try":
        return tr(
          "Optional. A worktree is an isolated checkout of your project with its own branch and agent tab.",
          "선택 사항입니다. 워크트리는 별도의 브랜치와 에이전트 탭을 가진 독립된 프로젝트 작업 공간입니다.",
        );
      case "phone":
        return tr(
          "Optional. Pair your phone to follow and answer agents away from your desk.",
          "선택 사항입니다. 휴대폰을 페어링하면 자리를 비운 동안에도 에이전트를 확인하고 응답할 수 있습니다.",
        );
    }
  };

  const renderStepContent = () => {
    switch (currentStep) {
      case "account":
        return (
          <AccountStep
            onLinked={() => {
              setAccountLinked(true);
              recordCompleted("account");
            }}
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
        aria-label={tr("Welcome to Ferryx", "Ferryx 시작하기")}
        className="flex w-full max-w-3xl max-h-[min(40rem,90vh)] overflow-hidden rounded-lg border border-border bg-card shadow-lg sm:grid sm:grid-cols-[13rem_1fr] sm:grid-rows-[minmax(0,1fr)]"
      >
        <div className="hidden sm:flex min-h-0 flex-col border-r border-border bg-background/40 p-4">
          <div className="flex items-center gap-1.5 mb-4">
            <span className="text-[13px] font-semibold text-foreground">
              Ferryx
            </span>
            <span className="text-[11px] text-muted-foreground">{tr("Setup", "설정")}</span>
          </div>

          <ol aria-label={tr("Setup steps", "설정 단계")} className="space-y-1">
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
            {tr("You can reopen this from Settings > Permissions.", "설정 > 권한에서 언제든 다시 열 수 있습니다.")}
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
                  {tr(`Step ${currentStepIndex + 1} of ${steps.length}`, `${steps.length}단계 중 ${currentStepIndex + 1}단계`)}
                </span>
              </div>

              <h2
                id="welcome-step-heading"
                ref={headingRef}
                tabIndex={-1}
                className="mt-1 text-[17px] font-semibold tracking-tight text-foreground outline-none"
              >
                {STEP_HEADINGS[currentStep]}
              </h2>
              <p className="mt-1 max-w-[52ch] text-[13px] leading-relaxed text-muted-foreground">
                {getLedeText(currentStep)}
              </p>
            </div>

            <IconButton
              label={tr("Remind me later", "나중에 알림")}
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
              {tr("Skip setup", "설정 건너뛰기")}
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
                  {tr("Back", "이전")}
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
                  {finishingWithoutAccount
                    ? tr("Finish without signing in", "로그인하지 않고 완료")
                    : skippingOptional
                      ? tr("Skip", "건너뛰기")
                      : tr("Done", "완료")}
                </Button>
              ) : (
                <Button
                  size="sm"
                  data-testid="onboarding-next"
                  disabled={tryBusy}
                  onClick={handleNext}
                  className="min-w-24"
                >
                  {skippingOptional ? tr("Skip", "건너뛰기") : tr("Continue", "계속")}
                </Button>
              )}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
