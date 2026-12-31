// The supervisor setup banner both surfaces render when setup needs the person (needs setup or
// blocked; never while unknown, ready or working): what is missing and the one action that
// finishes it. Transport-free: the desktop passes IPC actions, the phone its HTTP actions, and a
// view-only device passes none and sees the text only.
import { AlertCircle, ChevronDown, Sparkles, X } from "lucide-react";
import { useEffect, useState } from "react";

import { cn } from "../../lib/cn";
import { errorDetail, type PlainError } from "../../lib/userFacingError";
import { SetupChecklist } from "./SetupChecklist";
import {
  actionFor,
  adoptSummary,
  dismissSetupKind,
  loadDismissedSetupKinds,
  readiness,
  SETUP_BANNER_DISMISSED_EVENT,
  setupErrorText,
  setupNeedsAttention,
  type SetupActions,
  type SetupNextAction,
  type SetupProject,
  type SetupStatus,
} from "../../lib/supervisorSetupModel";

import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";

export function memoryImportLabel(): string {
  return tr(
    "Learn from my recent Claude, Codex and Ferryx sessions (only what I typed)",
    "최근 Claude, Codex, Ferryx 세션에서 학습 (내가 입력한 내용만)",
  );
}

export type SupervisorSetupBannerProps = {
  readonly status: SetupStatus | null;
  readonly surface: "desktop" | "phone";
  /** Null: this device may not change setup (a view-only phone), so only the text shows. */
  readonly actions: SetupActions | null;
  /** Local projects mapped by "Turn on"; the phone does not know them and passes none. */
  readonly projects?: readonly SetupProject[];
  /** Which computer, when the surface shows more than one. */
  readonly hostLabel?: string;
  /** The run button's label; defaults to the next action's own wording. */
  readonly runLabel?: string;
  /** Offer "Not now", remembered per next action. */
  readonly dismissible?: boolean;
  readonly className?: string;
};

type Notice = { tone: "error"; error: PlainError } | { tone: "info"; text: string };

function useDismissedKinds(): readonly SetupNextAction[] {
  const [kinds, setKinds] = useState<readonly SetupNextAction[]>(() => loadDismissedSetupKinds());
  useEffect(() => {
    const reload = () => setKinds(loadDismissedSetupKinds());
    window.addEventListener(SETUP_BANNER_DISMISSED_EVENT, reload);
    return () => window.removeEventListener(SETUP_BANNER_DISMISSED_EVENT, reload);
  }, []);
  return kinds;
}

export function SupervisorSetupBanner({
  status,
  surface,
  actions,
  projects = [],
  hostLabel,
  runLabel,
  dismissible = false,
  className,
}: SupervisorSetupBannerProps) {
  const touch = surface === "phone";
  const dismissed = useDismissedKinds();
  const [importMemory, setImportMemory] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [expanded, setExpanded] = useState(false);
  const kind = status?.nextAction ?? null;
  // A notice belongs to the step it answered; a new step starts clean.
  useEffect(() => setNotice(null), [kind]);

  if (!status || !setupNeedsAttention(status)) return null;
  if (dismissible && dismissed.includes(status.nextAction)) return null;

  const action = actionFor(status);
  const blocked = readiness(status) === "blocked";

  const run = async () => {
    if (!actions || busy) return;
    setBusy(true);
    setNotice(null);
    if (action.primary === "adopt") {
      const result = await actions.adopt();
      setNotice(
        result.kind === "ok"
          ? { tone: "info", text: adoptSummary(result) }
          : { tone: "error", error: { text: setupErrorText(result), detail: errorDetail(result) } },
      );
    } else {
      const result = await actions.run({ importMemory, projects: [...projects] });
      setNotice(
        result.kind === "error"
          ? { tone: "error", error: { text: setupErrorText(result), detail: errorDetail(result) } }
          : null,
      );
    }
    setBusy(false);
  };

  const primaryLabel =
    action.primary === "adopt"
      ? tr(
          `Adopt ${status.adoptable} earlier job${status.adoptable === 1 ? "" : "s"}`,
          `이전 작업 ${status.adoptable}개 가져오기`,
        )
      : (runLabel ?? tr("Finish setup", "설정 완료"));
  const Icon = blocked ? AlertCircle : Sparkles;

  return (
    <section
      data-testid="supervisor-setup-banner"
      data-kind={status.nextAction}
      data-readiness={readiness(status)}
      aria-label={tr("Supervisor setup", "수퍼바이저 설정")}
      role={blocked ? "alert" : "status"}
      className={cn(
        "flex min-w-0 flex-col gap-2 rounded-md border px-3 py-2.5 leading-snug",
        blocked ? "border-destructive/40 bg-destructive/10" : "border-border bg-card",
        touch ? "rounded-xl text-[14px]" : "text-[12px]",
        className,
      )}
    >
      <div className="flex min-w-0 items-start gap-2">
        <Icon aria-hidden="true" className={cn("mt-0.5 shrink-0", touch ? "size-4" : "size-3.5", blocked ? "text-destructive" : "text-muted-foreground")} />
        <div className="min-w-0 flex-1">
          <p data-testid="supervisor-setup-label" className="font-medium text-foreground">
            {action.label}
            {hostLabel ? (
              <span className="font-normal text-muted-foreground">
                {tr(` on ${hostLabel}`, ` (${hostLabel})`)}
              </span>
            ) : null}
          </p>
          <p data-testid="supervisor-setup-description" className="mt-0.5 break-words text-muted-foreground">
            {action.description}
          </p>
          <button
            type="button"
            data-testid="supervisor-setup-toggle-steps"
            aria-expanded={expanded}
            onClick={() => setExpanded((open) => !open)}
            className={cn(
              "mt-1 inline-flex items-center gap-1 rounded text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              touch ? "min-h-11" : null,
            )}
          >
            <ChevronDown aria-hidden="true" className={cn("size-3.5 transition-transform", expanded ? "rotate-180" : null)} />
            {expanded ? tr("Hide setup steps", "설정 단계 숨기기") : tr("Show setup steps", "설정 단계 보기")}
          </button>
          {expanded ? <SetupChecklist status={status} touch={touch} className="mt-1" /> : null}
        </div>
        {dismissible ? (
          <button
            type="button"
            data-testid="supervisor-setup-dismiss"
            aria-label={tr("Not now", "나중에")}
            title={tr("Not now", "나중에")}
            onClick={() => dismissSetupKind(status.nextAction)}
            className={cn(
              "flex shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              touch ? "size-11 -my-2 -mr-2" : "size-5",
            )}
          >
            <X aria-hidden="true" className={touch ? "size-4" : "size-3.5"} />
          </button>
        ) : null}
      </div>

      {actions && action.primary ? (
        <div className={cn("flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2", touch ? "pl-6" : "pl-[22px]")}>
          {action.primary === "run_setup" ? (
            <label className={cn("flex min-w-0 flex-1 basis-56 items-start gap-2 text-muted-foreground", touch && "min-h-11 items-center")}>
              <input
                type="checkbox"
                data-testid="supervisor-setup-import-memory"
                checked={importMemory}
                onChange={(event) => setImportMemory(event.target.checked)}
                className={cn("mt-0.5 shrink-0 accent-primary", touch ? "size-5" : "size-3.5")}
              />
              <span className="min-w-0">{memoryImportLabel()}</span>
            </label>
          ) : null}
          <button
            type="button"
            data-testid="supervisor-setup-primary"
            aria-busy={busy || undefined}
            disabled={busy}
            onClick={() => void run()}
            className={cn(
              "ml-auto shrink-0 rounded-md bg-primary px-3 font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
              touch ? "h-11 text-[14px]" : "h-7 text-[12px]",
            )}
          >
            {primaryLabel}
          </button>
        </div>
      ) : null}

      {!actions && action.primary ? (
        <p data-testid="supervisor-setup-view-only" className={cn("text-muted-foreground", touch ? "pl-6" : "pl-[22px]")}>
          {tr("Finish it on that computer, or from a device that can type.", "그 컴퓨터나 입력할 수 있는 기기에서 마무리하세요.")}
        </p>
      ) : null}

      {notice ? (
        notice.tone === "error" ? (
          <ErrorNote
            error={notice.error}
            data-testid="supervisor-setup-notice"
            className={cn(touch ? "pl-6 text-[14px]" : "pl-[22px]")}
          />
        ) : (
          <p
            data-testid="supervisor-setup-notice"
            data-tone={notice.tone}
            className={cn("break-words text-muted-foreground", touch ? "pl-6" : "pl-[22px]")}
          >
            {notice.text}
          </p>
        )
      ) : null}
    </section>
  );
}
