import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Loader2 } from "lucide-react";

import { getSupervisorSnapshot, subscribeSupervisorSnapshot } from "../../lib/supervisor";
import { createSupervisorChatClient, desktopChatTransport, type SupervisorChatClient } from "../../lib/supervisorChat";
import { isSupervisorConnectionFailure, useReconnectRetry } from "../../lib/supervisorConnection";
import {
  actionFor,
  adoptAll,
  adoptSummary,
  getSetupStatus,
  readiness,
  runSetup,
  setupErrorText,
  setupFinished,
  type SetupProject,
  type SetupStatus,
} from "../../lib/supervisorSetup";
import { errorDetail, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { memoryImportLabel } from "../supervisor/SupervisorSetupBanner";
import { SetupChecklist } from "../supervisor/SetupChecklist";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { HarnessSetup, useHarnessSetup } from "./HarnessSetup";
import { WizardRowList, WizardStatus } from "./WizardPrimitives";

export type SupervisorStepProps = {
  /** Registered local projects; every one is mapped unless unchecked. */
  projects: readonly SetupProject[];
  /** Called once a harness is registered or setup reports the supervisor running on its own. */
  onReady: () => void;
  /** The chat client harness discovery and registration go through; the desktop's by default. */
  chat?: SupervisorChatClient;
};

type SetupLoad = "loading" | "reconnecting" | "unavailable";
type Notice = { tone: "error"; error: PlainError } | { tone: "info"; text: string };

/**
 * Optional setup step: pick the agent CLI (BYO harness) the supervisor runs turns with and see
 * whether its API key is set in this machine's shell; then, while the background service still
 * reports legacy setup steps, turn the bundled supervisor on, map projects, and (opt-in) learn
 * from the person's own recent session turns. It follows the live snapshot until the supervisor
 * is ready or blocked. Nothing here takes a key: keys stay in the shell of each machine.
 */
export function SupervisorStep({ projects, onReady, chat }: SupervisorStepProps): JSX.Element {
  const snapshot = useSyncExternalStore(subscribeSupervisorSnapshot, getSupervisorSnapshot, getSupervisorSnapshot);
  const client = useMemo(() => chat ?? createSupervisorChatClient(desktopChatTransport()), [chat]);
  const harnessSetup = useHarnessSetup(client);
  const harnessRegistered = (harnessSetup.harnesses ?? []).some((harness) => harness.enabled);
  const [fetched, setFetched] = useState<SetupStatus | null>(null);
  const [loadState, setLoadState] = useState<SetupLoad>("loading");
  const [importMemory, setImportMemory] = useState(false);
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => new Set(projects.map((project) => project.path)));
  const [running, setRunning] = useState(false);
  const [started, setStarted] = useState(false);
  const [adopting, setAdopting] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const mountedRef = useRef(true);
  const onReadyRef = useRef(onReady);
  onReadyRef.current = onReady;
  const reported = useRef(false);

  const readSetup = useCallback(async () => {
    const result = await getSetupStatus();
    if (!mountedRef.current) return;
    if (result.kind === "ok") {
      setFetched(result.status);
    } else if (isSupervisorConnectionFailure(result)) {
      setLoadState("reconnecting");
    } else {
      setLoadState("unavailable");
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    void readSetup();
    return () => {
      mountedRef.current = false;
    };
  }, [readSetup]);

  // The snapshot follows every change the background service announces; the first read covers older feeds.
  const status = snapshot.setup ?? fetched;
  useReconnectRetry(loadState === "reconnecting" && !status, readSetup);
  const state = readiness(status);
  const finished = setupFinished(status);

  useEffect(() => {
    if (!(finished || harnessRegistered) || reported.current) return;
    reported.current = true;
    onReadyRef.current();
  }, [finished, harnessRegistered]);

  const harness = <HarnessSetup setup={harnessSetup} />;

  const turnOn = async () => {
    setRunning(true);
    setNotice(null);
    const result = await runSetup({ importMemory, projects: projects.filter((project) => selected.has(project.path)) });
    setRunning(false);
    if (result.kind === "ok") {
      setNotice(null);
      setFetched(result.status);
      setStarted(true);
    } else {
      setNotice({ tone: "error", error: { text: setupErrorText(result), detail: errorDetail(result) } });
    }
  };

  const adopt = async () => {
    setAdopting(true);
    setNotice(null);
    const result = await adoptAll();
    setAdopting(false);
    setNotice(
      result.kind === "ok"
        ? { tone: "info", text: adoptSummary(result) }
        : { tone: "error", error: { text: setupErrorText(result), detail: errorDetail(result) } },
    );
  };

  if (!status) {
    return (
      <div className="space-y-4">
        {harness}
        <div data-testid="onboarding-supervisor-unknown" className="space-y-2">
          {loadState === "reconnecting" ? (
            <SupervisorReconnecting />
          ) : loadState === "unavailable" ? (
            <p className="text-[12px] text-muted-foreground">
              {tr(
                "This version of the background service does not report supervisor setup yet. You can set it up later from the Supervisor panel.",
                "이 버전의 백그라운드 서비스에서는 아직 수퍼바이저 설정을 지원하지 않습니다. 나중에 수퍼바이저 패널에서 설정할 수 있습니다.",
              )}
            </p>
          ) : (
            <p className="flex items-center gap-2 text-[12px] text-muted-foreground">
              <Loader2 aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" />
              {tr("Checking the supervisor...", "수퍼바이저를 확인하는 중…")}
            </p>
          )}
        </div>
      </div>
    );
  }

  const action = actionFor(status);
  // Earlier jobs waiting for adoption get their own row; the status box says the supervisor runs.
  const shown = finished ? actionFor({ ...status, nextAction: "none" }) : action;
  // A step that still needs the person keeps its button: a stalled setup is retried, never spun on.
  const canRun = action.primary === "run_setup";
  const showProgress = state === "working";
  const toggleProject = (path: string) =>
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });

  return (
    <div data-testid="onboarding-supervisor" data-kind={status.nextAction} data-readiness={state} className="space-y-4">
      <p className="text-[13px] leading-relaxed text-foreground">
        {tr(
          "The supervisor takes requests from you (here, on your phone, or in a connected messenger), runs them in your projects, and asks you when something needs a decision. It never types while you do.",
          "수퍼바이저는 여기나 휴대폰, 연결된 메신저에서 요청을 받아 프로젝트에서 실행하고 결정이 필요할 때 알려줍니다. 사용자가 입력하는 동안에는 절대 입력하지 않습니다.",
        )}
      </p>

      {harness}

      <div
        data-testid="onboarding-supervisor-status"
        role={state === "blocked" ? "alert" : "status"}
        className={
          state === "blocked"
            ? "rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2"
            : "rounded-md border border-border bg-background/40 px-3 py-2"
        }
      >
        <div className="flex min-w-0 items-center gap-2">
          {showProgress ? <Loader2 aria-hidden="true" className="size-3.5 shrink-0 animate-spin text-muted-foreground" /> : null}
          {finished ? (
            <WizardStatus tone="success" label={shown.label} />
          ) : state === "blocked" ? (
            <WizardStatus tone="warning" label={action.label} />
          ) : (
            <span data-testid="onboarding-supervisor-label" className="min-w-0 text-[12px] font-medium text-foreground">
              {action.label}
            </span>
          )}
        </div>
        <p data-testid="onboarding-supervisor-description" className="mt-1 break-words text-[12px] leading-relaxed text-muted-foreground">
          {shown.description}
        </p>
        <SetupChecklist
          status={status}
          harnesses={harnessSetup.harnesses}
          className="mt-2 border-t border-border/60 pt-1.5"
          earlierJobsAction={
            finished ? (
              <Button
                type="button"
                size="sm"
                variant="outline"
                data-testid="onboarding-supervisor-adopt"
                disabled={adopting}
                onClick={() => void adopt()}
                className="h-6 px-2 text-[11px]"
              >
                {tr(
                  `Adopt ${status.adoptable} earlier job${status.adoptable === 1 ? "" : "s"}`,
                  `이전 작업 ${status.adoptable}개 가져오기`,
                )}
              </Button>
            ) : null
          }
        />
      </div>

      {canRun ? (
        <>
          <label className="flex items-start gap-2 text-[12px] text-foreground">
            <input
              type="checkbox"
              data-testid="onboarding-supervisor-import-memory"
              checked={importMemory}
              onChange={(event) => setImportMemory(event.target.checked)}
              className="mt-0.5 size-3.5 shrink-0 accent-primary"
            />
            <span className="min-w-0">{memoryImportLabel()}</span>
          </label>

          {projects.length > 0 ? (
            <div>
              <div className="mb-1 text-[11px] font-medium text-muted-foreground">
                {tr("Projects it can work in", "작업할 수 있는 프로젝트")}
              </div>
              <WizardRowList className="max-h-40 overflow-y-auto">
                {projects.map((project) => (
                  <li key={project.path} className="py-1.5">
                    <label className="flex min-w-0 items-center gap-2 text-[12px]">
                      <input
                        type="checkbox"
                        data-testid="onboarding-supervisor-project"
                        checked={selected.has(project.path)}
                        onChange={() => toggleProject(project.path)}
                        className="size-3.5 shrink-0 accent-primary"
                      />
                      <span className="min-w-0 max-w-[60%] shrink-0 truncate font-medium text-foreground" title={project.name}>
                        {project.name}
                      </span>
                      <span className="min-w-0 truncate font-mono text-[11px] text-muted-foreground" title={project.path}>
                        {project.path}
                      </span>
                    </label>
                  </li>
                ))}
              </WizardRowList>
            </div>
          ) : (
            <p className="text-[12px] text-muted-foreground">
              {tr("No projects yet. Run setup again after adding a project.", "아직 프로젝트가 없습니다. 프로젝트를 추가한 뒤 설정을 다시 실행하세요.")}
            </p>
          )}

          <Button type="button" size="sm" data-testid="onboarding-supervisor-run" disabled={running} onClick={() => void turnOn()}>
            {running ? <Loader2 aria-hidden="true" className="animate-spin" /> : null}
            {started ? tr("Finish setup", "설정 완료") : tr("Set up supervisor", "수퍼바이저 설정")}
          </Button>
        </>
      ) : null}

      {notice ? (
        notice.tone === "error" ? (
          <ErrorNote error={notice.error} data-testid="onboarding-supervisor-notice" />
        ) : (
          <p data-testid="onboarding-supervisor-notice" className="text-[12px] text-muted-foreground">
            {notice.text}
          </p>
        )
      ) : null}
    </div>
  );
}
